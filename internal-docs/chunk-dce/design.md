# Dead Code Elimination of Chunks — Design & Principles

## Summary

By default (`minify: 'dce-only'`), Rolldown runs oxc's minifier in its tree-shake mode on the text of every finished chunk. This finds dead code that Rolldown's own tree shaking can't see, because that works on whole statements of modules: branches that a constant of another module decides, calls of functions that turned out to be empty, variables whose last use is gone. The pass parses the chunk, optimizes it and prints it again. For one large chunk this was the longest step of the build that ran on one thread. So large chunks are cut into segments that are processed in parallel. [implementation.md](./implementation.md) describes how.

On 4 cores, this takes 30% off the build time of three.js, 44% off ten copies of it, 40% off all exports of 21 packages, and 20% off a React app with 15,000 modules. Apps that are split into small chunks take as long as before, and the peak memory is the same.

## Design principles / Goals

1. **The serial pass is the reference.** That is `EcmaCompiler::dce_or_minify` on the whole chunk. The code and the mappings of nearly all real chunks are the same byte for byte. In rare cases, a little dead code is left or a little more is removed, see [Accepted differences](#accepted-differences). Both outputs behave the same as long as the assumptions of the minifier hold, for example that no code reads a binding before it is initialized.
2. **When in doubt, use the serial pass.** `dce_in_segments` returns `None` for everything that it doesn't know how to handle or that wouldn't be faster, and it checks its own result. It also returns `None` for syntax errors, so that only the serial pass reports them.
3. **The output only depends on the text of the chunk.** The number of threads and their timing don't change it, or content hashes would differ from machine to machine. The other chunks don't change it either, not even through the decision which pass a chunk gets, because the hash of an unchanged chunk has to stay the same (see `../chunk-hash/implementation.md`). So all limits are fixed sizes or shares of the chunk itself.
4. **Oxc decides what is dead.** A segment is a normal program for the minifier. What the minifier has to know about the other segments is added to the program as JavaScript that it understands: calls that use a binding, or a declaration with the same meaning. Two files follow rules of the minifier, because no segment can apply them alone. [`facts.rs`](../../crates/rolldown_ecmascript/src/segmented_dce/facts.rs) analyzes declarations for other segments. It has to be right, but not complete. [`live.rs`](../../crates/rolldown_ecmascript/src/segmented_dce/live.rs) finds the code that is dead in the whole chunk. The minifier still has to remove that code, and if it doesn't, the serial pass does the chunk.
5. **Small chunks stay on one thread.** With many chunks, one thread per chunk already uses all cores. Several threads for one chunk only help when that chunk would keep the others waiting. Below about 256 KB, the work of connecting the segments also takes as long as it saves.

### Rejected alternatives

- **Eliminate dead code per module, before the modules are joined.** `renderChunk` hooks work on the text of a chunk and can change it, so the pass has to start from that text. A module on its own also doesn't show which of its bindings the others use, so the hard part would be the same.
- **Skip the pass when a chunk has no dead code.** Finding that out takes the same work. The pass also prints the chunk again, which gives all code the same format.
- **Several threads inside of the minifier.** An AST has one arena, which only one thread can use at a time. Symbols and reference counts are shared by the whole program as well.
- **One segment per thread.** Then the cuts would depend on the machine (principle 3). Many small segments also spread the work more evenly, and fewer bytes have to be processed again when something changes.
- **Segment the chunks that are large compared with the others.** This chooses the chunks that keep others waiting more precisely, but adding a chunk could change the hash of another one (principle 3).
- **Rayon's parallel iterators.** A thread that waits for its segments would start with another whole chunk. With 15 chunks of 5 MB and 4 threads, the memory for the pass grew from 0.6 GB to 1.5 GB. `rolldown_utils::share_work` only helps with the segments of the same chunk and needs 0.5 GB.

### Accepted differences

- **Statements next to a cut stay apart.** The minifier joins neighboring `var` declarations when it removes something between them. It also moves the value of a variable that is used once into the next statement. When both only become neighbors because the code between them is dead, a cut prevents that. The largest case that we know is an object of 32 KB that is only used in an unused spread (`@vitest/ui`, bundled with all of its exports).
- **`var` constants that functions read.** The minifier uses the value if it sees that the functions can only run after the declaration. It doesn't see that for functions that other segments use, so a branch can stay (`lodash-es`).
- **Constants behind another variable.** The value of `const a = b` isn't passed on to other segments, even if `b` is a constant.
- **The number of passes.** The minifier processes a program again when something has changed. A function that turns out to be empty in the last pass keeps the calls in front of it, and in a segment that can be an earlier pass than in the whole chunk. The other way round, a segment that is processed again starts with everything that is known by then and can remove more.
- **Variables that nothing reads.** If the declaration is in a block or in the head of a loop, assignments in other segments stay.
- **Comments and mappings.** Legal comments of removed code can be in another order or have other line breaks. A comment next to a cut can stay or disappear with another statement. The mapping of a comment line, or of a block whose braces changed, can point to a place nearby.

## Unresolved Questions

- Full minification (`minify: true`) still runs on one thread per chunk. Its renaming and inlining look at the whole chunk much more than dead code elimination does.
- Chunks that have to keep errors from early reads (`MinifyMode::PreserveTdz`, see [inline-const](../inline-const/design.md)) use the serial pass. For them the pass only parses and prints the code, so segments would be simple.
- The chunk is parsed again after it was printed from ASTs. When no hook changes the text, the segments could take the statements from there.

## Related

- [implementation.md](./implementation.md) — the machinery that realizes this
- `../chunk-hash/implementation.md` - when chunks are rendered, hashed and minified
- `../inline-const/design.md` - constants of other modules, which make branches dead
- `../ast-construction/implementation.md` - why an AST can move to another thread
