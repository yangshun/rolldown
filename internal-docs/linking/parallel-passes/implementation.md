# Link passes that run in parallel

## Summary

The link stage starts after all modules are scanned, and nothing else of the build runs at the same time. So a pass that goes through all modules on one thread leaves the other cores idle, for longer the more modules a project has. Most of that work only concerns one module at a time. This doc describes how three passes do that part in parallel, and what has to stay serial. All files are in `crates/rolldown/src/stages/link_stage/`.

On 4 cores, a build of 65,000 modules takes 7% less time with the parallel part of [import matching](#matching-imports-with-exports), and another 2% less with those of [namespace statements](#namespace-statements) and [dependencies](#dependencies). Smaller builds gain less, because they spend less of their time in the link stage.

## Rules

1. **A module only writes to its own data.** The passes zip `par_iter()` over the modules with `par_iter_mut()` over `metas`, `stmt_infos` or the symbol tables, which have one entry per module. From other modules, they only read data that doesn't change during the parallel part. `reference_needed_symbols` follows the [same rule](../reference-needed-symbols/implementation.md#implementation-constraints).
2. **What depends on an order stays serial.** Examples are diagnostics and data that several modules add to. So the output is the same on every machine, no matter how many threads it has.

## Matching imports with exports

`match_imports_with_exports` (`bind_imports_and_exports.rs`) follows every import through re-exports to its declaration. Nearly all imports only need the `resolved_exports` of other modules for that, which are complete before this pass. The serial part only changes them where an ambiguous `export *` is part of a cycle, and imports of ambiguous exports aren't resolved in parallel.

`match_direct_imports` resolves these imports first, for all modules in parallel. For the others, `match_direct_import` returns `None`, and the serial pass resolves them with `match_import_with_export`. These are missing and ambiguous exports, names that have to be read from a namespace object at run time, star imports of CommonJS modules, cycles (it gives up after `MAX_REEXPORTS` steps), records that lazy barrel skipped, and externals in formats without `import`.

An import that leads to a declaration is also linked in the parallel part. That is safe because nothing is linked before this pass, the binding of an import belongs to its own module, and the target never links further. So no thread can see or replace a link of another one. Preserved JSX is the exception: `SymbolRefDb::link` then also copies flags to the target, which another module can own, so the serial pass links these imports.

The serial pass still visits all imports in the same order. It takes the results, records dependencies and re-export chains, merges the bindings of externals, and reports the diagnostics.

`match_direct_import` repeats rules of `match_import_with_export`. When a rule changes there, change it in both, or return `None` for the imports that it affects.

## Namespace statements

`create_exports_for_ecma_modules` creates the statement for the namespace object of each module, the facade statements for missing exports, and the references from entries to their exports. All of these belong to the metadata and statements of the module itself. Two steps stay serial:

- `collect_dynamic_import_usages` runs before the parallel part. Several modules can `import()` the same target, so their uses of it have to be merged. It first looks for modules that have an `import()` at all. Without one, it also skips the walk that finds the reachable modules.
- The symbols for `inlined_dynamic_namespace` are created after the parallel part, which reads the symbol tables.

## Dependencies

`patch_module_dependencies` derives the dependencies of each module from the statements that tree shaking kept. A module reads the metadata of its dependencies for that, for example `is_included` and `depended_runtime_helper`. So there are two parallel steps: the first one collects the changes of each module in a `DependencyPatch`, and the second one writes them.

## Related

- [reference-needed-symbols](../reference-needed-symbols/implementation.md) — the pass between namespace statements and dependencies, with the order of all passes
- [import-defer](../../import-defer/implementation.md) — why a deferred star import binds to `x_deferred`, also in `match_direct_import`
- [renaming](../../renaming/implementation.md#parallel-reads) — the same split for naming the bindings of a chunk
