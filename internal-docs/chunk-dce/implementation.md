# Dead Code Elimination of Chunks — Implementation

> The rationale and principles behind this live in [design.md](./design.md).

## Summary

`ChunkMinifier::minify` (`crates/rolldown/src/stages/generate_stage/minify_chunks.rs`) minifies one chunk after its `renderChunk` hooks. In dead code elimination mode it calls `dce_in_segments` for chunks of at least `LARGE_CHUNK_SIZE` (512 KB). It uses `EcmaCompiler::dce_or_minify`, the serial pass, for all others and whenever `dce_in_segments` returns `None`. The segmented pass is in `crates/rolldown_ecmascript/src/segmented_dce/`.

| File         | Content                                                                        |
| ------------ | ------------------------------------------------------------------------------ |
| `mod.rs`     | The entry point, parsing with repair of cuts, and the rounds                   |
| `cuts.rs`    | Where the text is cut                                                          |
| `segment.rs` | The program of a segment with its markers, and chains of variables across cuts |
| `link.rs`    | The bindings that connect the segments                                         |
| `uses.rs`    | How a segment uses the bindings of the others                                  |
| `facts.rs`   | What the minifier knows about a binding from its declaration                   |
| `run.rs`     | Adds uses and facts to a segment, runs the minifier, checks and prints         |
| `live.rs`    | What is left of the segments, and what of that is dead in the whole chunk      |
| `output.rs`  | Joins code and mappings                                                        |

All steps that work on segments run in parallel with `rolldown_utils::share_work`: the thread that has the chunk takes one segment after the other, and idle threads of the Rayon pool help. Unlike with Rayon's own iterators, it never starts with another chunk in between.

## Segments

`Cuts::find` divides the text into parts of about `SEGMENT_SIZE` (64 KB) by looking at lines only. It cuts at the comment with the path of a module (`// src/a.js` after an empty line), else at a line that starts with a declaration, and only after `;` or `}`. This is fast, but the line can be in a template literal or in a comment. The parser finds such cuts: `Segment::parse` returns `Reject::BadCut` when the text of a segment isn't a program or when its last statement would need automatic semicolon insertion. `parse_segments` then joins the segment with the next ones and parses again. Only segments whose range changed are parsed another time, and in total at most twice the text of the chunk.

The first segment is special. It has the text before the first cut and also the tail: the final `export` statements and everything after them. The minifier merges imports with exports, so both have to be in one program. The parts between them are printed separately and put back in order.

`find_split_chain` looks at each cut for a variable that is declared right before it and used once, after it. The minifier moves the value of such a variable into the statement that uses it, and from there maybe into the next one. The cut is moved after that chain, so that the whole chain is in one segment. Rolldown prints `var a_default = ...` directly before the module that uses it, so this is common.

These chunks are never segmented:

- scripts (IIFE and UMD), because their top level is visible to other scripts
- chunks where one segment would have more than half of the text, for example one large function
- chunks with an `import` or `export` in the middle
- chunks where two segments declare the same name (`var a; var a;`), or where the code after the exports declares a binding that another segment uses
- chunks with a binding called `NaN`, or with the name of a marker

## The program of a segment

```js
__rolldown_dce_keep__(); //          uses in earlier segments
/* declarations of bindings of earlier segments */
__rolldown_dce_keep__();
/* the text of the segment */
__rolldown_dce_barrier__();
/* declarations of bindings of later segments */
__rolldown_dce_keep__(); //          uses in later segments
export {};
```

The markers are calls of unknown functions. The minifier can't remove them and moves nothing across them. In the first segment the calls at the start are missing, and the tail follows after the last call instead of the `export` statement. `Linker::link` in `run.rs` fills the program in after parsing:

- **Uses of the segment's own bindings.** The minifier must see how the other segments use a binding. Reads become arguments (`keep(a, a)`), reads in functions go into an arrow function (`keep(() => [a])`), because a function can run at any time, and assignments become `[a] = 0`, which the minifier never simplifies. The number of reads matters for the minifier, but only up to a few (`MAX_READS`). Exports of the tail become specifiers of the `export` statement.
- **Bindings of other segments.** They get a symbol, so that they aren't globals for the minifier. When there is a fact about a binding, a declaration with the same meaning is added: `function f() {}` for a function without side effects that returns nothing, `function f() { return 0; }` for one that returns something, or a variable with its constant. Bindings that are assigned somewhere have no facts. A binding that is only assigned and never read in the whole chunk is declared without a value, then the minifier removes the assignments. It only does that for variables without destructuring.

`PureCalls` marks calls of functions with `@__NO_SIDE_EFFECTS__` in other segments, because the minifier does that only within one program.

A direct `eval` can use every binding. If a segment has one, the others get an `eval()` in their last call, which makes the minifier keep all top-level bindings. No facts are used then.

## Rounds

`Chunk::link` collects the bindings that are used across segments (`Links`), their uses and constants, and then the other facts, which can depend on the constants. After that, `Chunk::run` repeats two steps:

1. The minifier processes the segments. `UseGraph` describes what is left of a segment: all code that can only disappear as a whole is a node with the uses in it. That is a function declaration, another declaration without side effects, or an assignment.
2. `Liveness` puts the graphs together and finds what is dead in the whole chunk: declarations that nothing uses, functions that only use each other, and assignments to variables that nothing reads. `Links` only counts the uses in the rest, and gets the facts of the declarations that are left.

A segment is processed again if some of its code is dead, or if there is news about a binding that it uses. It is parsed again for that, since the minifier changed its program. Of the segments of applications, about 5% are processed again, and of libraries that are bundled with all of their exports about 30%. Nearly always one or two extra rounds are enough. If more than about twice as many segments as the chunk has would be processed again, the serial pass does the chunk.

## Checks

`run` returns `None` when the markers aren't exactly where they were or have another number of arguments. After the last round, `Chunk::is_consistent` compares what the minifier was told about other segments with their final code: a binding that a segment uses must still be declared, and no segment may read or assign it without the others knowing. All of these would be bugs in this code or an unexpected change in oxc, and the serial pass then takes over instead of printing broken code.

## Mappings

Every segment is printed with its own mappings, which are relative to the text of its program. `join_maps` moves them to the position in the chunk. Oxc's code generator repeats the last mapping on lines that have none, and `MapJoiner::cover_lines` does the same at the start of a segment. The output of a segment can end with a block comment and without a line break. Then the first line of the next one starts in the middle of a line. The names are numbered in the order of their first use, like in the map of a whole chunk. The result is chained with the map of the chunk like the one of the serial pass.

Some comments have a fixed place in the output. Comments that make coverage tools ignore a file are printed at the start, so they are moved to the first segment. Legal comments of removed code move to the next statement or, if there is none, to the end of the chunk (`SegmentOutput::tail`). Comments at the end of a segment belong to the barrier, so the barrier is printed with them and then cut off. At the end of the chunk they belong to the last statement.

## Testing

`tests.rs` compares code and mappings with the serial pass. A segment size of 1 cuts before every top-level declaration, so small sources are enough to test how segments depend on each other. To run the integration tests with segments, set `LARGE_CHUNK_SIZE` to 0, `SEGMENT_SIZE` to 1 and the maximum size to `usize::MAX`. A few snapshots then change in the ways that [design.md](./design.md#accepted-differences) lists.

When oxc is upgraded, new rules that look at the references or the value of a top-level binding matter here. A rule that uses more than what is described above needs a new kind of use or fact, and a new kind of dead code needs a node in `live.rs`.

## Related

- [design.md](./design.md) — the principles and trade-offs behind this
- `../chunk-hash/implementation.md` - the order of chunk rendering
- `../sourcemap-chain/implementation.md` - how the maps of the steps are combined
