//! Dynamic-entry handling for the inclusion fixpoint: topological ordering of dynamic
//! entries (so ancestors include before descendants), aliveness determination (a dead
//! pure dynamic import must not retain its entry), and entry inclusion.

use std::cmp::Reverse;

use oxc::semantic::NodeId;
use oxc_index::{IndexVec, index_vec};
use petgraph::prelude::DiGraphMap;
use rolldown_common::{
  EntryPoint, EntryPointKind, ImportKind, ImportRecordIdx, ImportRecordMeta, Module, ModuleIdx,
  ResolvedImportRecord, dynamic_import_usage::DynamicImportExportsUsage,
};
use rolldown_utils::IndexBitSet;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::stages::link_stage::LinkStage;

use super::include_statements::{
  IncludeContext, StmtInclusionVec, SymbolIncludeReason, include_declaring_statements,
  include_module, include_symbol_and_check_cjs_bailout,
};
use super::passes::include_cjs_bailout_exports;

impl LinkStage<'_> {
  pub(super) fn include_dynamic_entries(
    &self,
    dynamic_entries: &mut [EntryPoint],
    context: &mut IncludeContext,
    unreachable_import_expression_node_ids: &FxHashSet<(ModuleIdx, NodeId)>,
  ) -> (FxHashSet<ModuleIdx>, Vec<(ModuleIdx, ImportRecordIdx)>) {
    let cycled_idx = self.sort_dynamic_entries_by_topological_order(dynamic_entries);
    let dynamic_entries_by_idx =
      dynamic_entries.iter().map(|entry| (entry.idx, entry)).collect::<FxHashMap<_, _>>();
    context.pending_dynamic_entries = dynamic_entries.iter().map(|entry| entry.idx).collect();
    let mut included_dynamic_entry = FxHashSet::default();
    let mut processed_bailout_modules = FxHashSet::default();
    while !context.pending_dynamic_entries.is_empty()
      || !context.bailout_cjs_tree_shaking_modules.is_empty()
    {
      let bailout_modules = std::mem::take(&mut context.bailout_cjs_tree_shaking_modules);
      include_cjs_bailout_exports(
        context,
        &self.metas,
        bailout_modules.into_iter().filter(|idx| processed_bailout_modules.insert(*idx)),
      );

      for idx in std::mem::take(&mut context.pending_dynamic_entries) {
        if included_dynamic_entry.contains(&idx) {
          continue;
        }
        let Some(entry) = dynamic_entries_by_idx.get(&idx) else {
          continue;
        };
        if self.process_and_retain_dynamic_entry(
          entry,
          cycled_idx.contains(&idx),
          context,
          unreachable_import_expression_node_ids,
        ) {
          included_dynamic_entry.insert(idx);
        }
      }
    }

    let mut unused_record_idxs = vec![];
    for entry in dynamic_entries {
      if !included_dynamic_entry.contains(&entry.idx)
        && let Some(unused) = self.is_dynamic_entry_alive(
          entry,
          cycled_idx.contains(&entry.idx),
          context.is_included_vec,
          unreachable_import_expression_node_ids,
        )
      {
        unused_record_idxs.extend(unused);
      }
    }
    (included_dynamic_entry, unused_record_idxs)
  }

  /// Process a dynamic entry and determine if it should be retained.
  /// Returns `true` if the entry should be kept, `false` if it should be filtered out.
  pub(super) fn process_and_retain_dynamic_entry(
    &self,
    entry: &EntryPoint,
    in_cycle: bool,
    context: &mut IncludeContext,
    unreachable_import_expression_node_ids: &FxHashSet<(ModuleIdx, NodeId)>,
  ) -> bool {
    if self
      .is_dynamic_entry_alive(
        entry,
        in_cycle,
        context.is_included_vec,
        unreachable_import_expression_node_ids,
      )
      .is_some()
    {
      return false;
    }
    let module = match &self.module_table[entry.idx] {
      Module::Normal(module) => module,
      Module::External(_module) => {
        // Case: import('external').
        return true;
      }
    };
    let meta = &self.metas[entry.idx];
    meta.referenced_symbols_by_entry_point_chunk.iter().for_each(|(symbol_ref, _came_from_cjs)| {
      if let Module::Normal(_) = &context.modules[symbol_ref.owner] {
        include_declaring_statements(context, symbol_ref);
        include_symbol_and_check_cjs_bailout(
          context,
          *symbol_ref,
          SymbolIncludeReason::EntryExport,
        );
      }
    });
    include_module(context, module);
    true
  }

  /// # Description
  /// Some dynamic entries also reference another dynamic entry, we need to ensure each
  /// dynamic entry is included before all its descendant dynamic entry.
  /// ```js
  /// // a.js
  /// export default import('./b.js').then((mod) => {
  ///   return mod;
  /// })
  ///
  /// // b.js
  /// export default import('./c.js').then((mod) => {
  ///  return mod;
  /// })
  ///
  /// // c.js
  /// export default 1;
  /// ```
  /// after first round user defined entry are included, `default` of `b.js` are included, but
  /// `default` of `c.js` is not included.
  /// note: We can't use default entry point order, since they are sorted by stable_id.
  ///
  /// # Complexity
  ///   - construct the dynamic entry relation graph: `O(M)` to find the modules that lead to an
  ///     `import()`, `M` the number of modules. Each entry then walks only those of its modules.
  ///   - ref https://en.wikipedia.org/wiki/Tarjan%27s_strongly_connected_components_algorithm#Complexity
  ///     `O(|V|+|E|)`, for the most of the scenario the relation graph is sparsely connected, we
  ///     could assume it is `O(N)`, `N` is the number of dynamic entries.
  ///   - So overall, the complexity is `O(M)` plus the walks, which are short unless many entries
  ///     share many modules that lead to an `import()`.
  pub(super) fn sort_dynamic_entries_by_topological_order(
    &self,
    dynamic_entries: &mut [EntryPoint],
  ) -> FxHashSet<ModuleIdx> {
    if dynamic_entries.is_empty() {
      return FxHashSet::default();
    }
    let mut graph: DiGraphMap<ModuleIdx, ()> = DiGraphMap::new();
    let leads_to_dynamic_import = self.modules_leading_to_dynamic_import();
    let mut last_walk = index_vec![0; self.module_table.modules.len()];
    for (entry, walk) in dynamic_entries.iter().zip(1..) {
      self.construct_dynamic_entry_graph(
        &mut graph,
        entry.idx,
        &leads_to_dynamic_import,
        &mut last_walk,
        walk,
      );
    }
    // https://docs.rs/petgraph/latest/petgraph/algo/fn.tarjan_scc.html
    // the order of struct connected component is sorted by reverse topological sort.
    let sccs = rolldown_utils::tarjan_scc(&graph);
    let cycled_idx = sccs.iter().filter(|scc| scc.len() > 1).flatten().copied().collect();
    let idx_to_order_map = sccs
      .into_iter()
      .enumerate()
      .filter(|(_idx, scc)| scc.len() == 1)
      .map(|(idx, scc)| (scc[0], idx))
      .collect::<FxHashMap<ModuleIdx, usize>>();
    // Entries in an `import()` cycle have no topological order; statement inclusion queues
    // their targets for another liveness check.
    dynamic_entries.sort_by_key(|item| {
      idx_to_order_map.get(&item.idx).map_or(Reverse(usize::MAX), |&order| Reverse(order))
    });
    cycled_idx
  }

  /// The modules that have an `import()`, or that reach one that does without going through an
  /// `import()`. Entering any other module adds nothing to the dynamic entry graph.
  fn modules_leading_to_dynamic_import(&self) -> IndexBitSet<ModuleIdx> {
    let modules = &self.module_table.modules;
    // Not `importers_idx`, which leaves out some kinds of records that the walk follows.
    let mut importers: IndexVec<ModuleIdx, Vec<ModuleIdx>> = index_vec![vec![]; modules.len()];
    let mut leads_to_dynamic_import = IndexBitSet::new(modules.len());
    let mut pending = vec![];
    for module in modules.iter().filter_map(Module::as_normal) {
      for rec in &module.import_records {
        let Some(importee_idx) = rec.resolved_module else {
          continue;
        };
        if rec.kind != ImportKind::DynamicImport {
          importers[importee_idx].push(module.idx);
        } else if leads_to_dynamic_import.set_bit(module.idx) {
          pending.push(module.idx);
        }
      }
    }
    while let Some(module_idx) = pending.pop() {
      for &importer_idx in &importers[module_idx] {
        if leads_to_dynamic_import.set_bit(importer_idx) {
          pending.push(importer_idx);
        }
      }
    }
    leads_to_dynamic_import
  }

  /// `last_walk` holds the number of the last walk that visited each module. Sharing it spares each
  /// walk a visited set of its own.
  fn construct_dynamic_entry_graph(
    &self,
    g: &mut DiGraphMap<ModuleIdx, ()>,
    entry: ModuleIdx,
    leads_to_dynamic_import: &IndexBitSet<ModuleIdx>,
    last_walk: &mut IndexVec<ModuleIdx, u32>,
    walk: u32,
  ) {
    // Depth first with an explicit stack, since a long import chain overflows the call stack. Each
    // item is the dynamic entry that reaches a module and the module's records left to visit.
    let mut stack = vec![];
    let mut enter = |module_idx: ModuleIdx, root_node: ModuleIdx, stack: &mut Vec<_>| {
      if leads_to_dynamic_import.has_bit(module_idx)
        && std::mem::replace(&mut last_walk[module_idx], walk) != walk
        && let Some(module) = self.module_table[module_idx].as_normal()
      {
        stack.push((root_node, module.import_records.iter()));
      }
    };
    enter(entry, entry, &mut stack);
    while let Some((root_node, records)) = stack.last_mut() {
      let root_node = *root_node;
      let Some(rec) = records.next() else {
        stack.pop();
        continue;
      };
      let Some(module_idx) = rec.resolved_module else {
        continue;
      };
      if rec.kind == ImportKind::DynamicImport {
        let seen = g.contains_node(module_idx);
        if root_node != module_idx {
          g.add_edge(root_node, module_idx, ());
          // Even it is visited before, we still needs to connect the edge
          if seen {
            continue;
          }
        }
        enter(module_idx, module_idx, &mut stack);
        continue;
      }
      enter(module_idx, root_node, &mut stack);
    }
  }

  /// Note:
  /// this function determine if a dynamic_entry is still alive, return the unused dynamic
  /// import record idxs(due to limitation of rustc borrow checker) if it is unused.
  fn is_dynamic_entry_alive(
    &self,
    entry_point: &EntryPoint,
    in_cycle: bool,
    is_stmt_included_vec: &StmtInclusionVec,
    unreachable_import_expression_node_ids: &FxHashSet<(ModuleIdx, NodeId)>,
  ) -> Option<Vec<(ModuleIdx, ImportRecordIdx)>> {
    let mut ret = vec![];
    let is_lived = match entry_point.kind {
      EntryPointKind::UserDefined | EntryPointKind::EmittedUserDefined => true,
      EntryPointKind::DynamicImport => {
        let is_dynamic_imported_module_exports_unused =
          self.dynamic_import_exports_usage_map.get(&entry_point.idx).is_some_and(
            |item| matches!(item, DynamicImportExportsUsage::Partial(set) if set.is_empty()),
          );

        // Mark the dynamic entry as lived if at least one statement that create this entry is included
        entry_point.related_stmt_infos.iter().any(
          |(module_idx, stmt_idx, node_id, import_record_idx)| {
            let module =
              &self.module_table[*module_idx].as_normal().expect("should be a normal module");
            let import_record = &module.import_records[*import_record_idx];
            // `include_statements` marks this call dead.
            if is_dropped_source_phase_call(self.options.treeshake.is_some(), import_record) {
              return false;
            }
            if unreachable_import_expression_node_ids.contains(&(*module_idx, *node_id)) {
              return false;
            }
            let all_dead_pure_dynamic_import = {
              let importee_side_effects = self.module_table[import_record.into_resolved_module()]
                .side_effects()
                .has_side_effects();

              // A top level pure dynamic import is unused only outside a cycle and when the
              // importee module has no side effects.
              !in_cycle
                && !importee_side_effects
                && import_record.meta.contains(ImportRecordMeta::TopLevelPureDynamicImport)
            };
            let is_stmt_included = is_stmt_included_vec[*module_idx].has_bit(*stmt_idx);
            let lived = is_stmt_included
              && (!is_dynamic_imported_module_exports_unused || !all_dead_pure_dynamic_import);

            if !lived && all_dead_pure_dynamic_import {
              ret.push((*module_idx, *import_record_idx));
            }
            lived
          },
        )
      }
    };
    (!is_lived).then_some(ret)
  }
}

/// With tree shaking, a call that drops the result of `import.source()` is dead. It does not run
/// its importee, so the side effects of the importee, a cycle through it, and other calls that read
/// the same source do not keep it (Principle 6 of internal-docs/source-phase-imports/design.md).
/// The call's own usage decides, not the usage of all importers, which can come from code that
/// tree shaking removes. Such a call never keeps a dynamic entry (`is_dynamic_entry_alive`), and
/// `include_statements` marks each one `DeadDynamicImport`, also when its importee is a user-defined
/// or emitted entry. `reference_needed_symbols` relies on this flag.
pub(in crate::stages::link_stage) fn is_dropped_source_phase_call(
  tree_shaking: bool,
  import_record: &ResolvedImportRecord,
) -> bool {
  tree_shaking
    && import_record.is_source_phase()
    && import_record.meta.contains(ImportRecordMeta::TopLevelPureDynamicImport)
}
