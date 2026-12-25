//! Finds the code that is dead because only dead code in other segments uses it.
//!
//! The minifier keeps a declaration that another segment uses, even if that use is in dead code
//! too. So what is left of the segments is put together here. The rules are those of the minifier,
//! because all code that is dead here has to disappear when the segments are processed again.

use oxc::{
  ast::ast::{
    AssignmentExpression, AssignmentOperator, AssignmentTarget, BindingIdentifier, BindingPattern,
    CallExpression, ExportNamedDeclaration, Expression, ExpressionStatement, IdentifierReference,
    ModuleExportName, Statement, VariableDeclaration,
  },
  ast_visit::{VisitJs, walk_js},
  semantic::{Scoping, SymbolId},
};
use oxc_ecmascript::side_effects::MayHaveSideEffects;
use rustc_hash::FxHashMap;

use super::{facts::FactContext, link::Links, output::SegmentOutput, uses::Uses};

const NONE: u32 = u32::MAX;

/// Dead functions that use each other are looked for this many times. There is only more to find
/// if other code was dead because of such functions.
const MAX_SEARCHES: usize = 16;

/// A binding that other segments declare or use, and what the minifier knows about it.
pub struct SharedSlot {
  /// The index in `Links::shared`.
  pub id: u32,
  pub symbol: SymbolId,
  /// If one of these is false, the minifier can rely on it.
  pub is_read_elsewhere: bool,
  pub is_written_elsewhere: bool,
  /// The minifier can remove assignments to it, because it knows the declaration.
  pub is_assignable: bool,
}

/// The top-level bindings that a segment uses or declares. The slots of the bindings of other
/// segments come first, then those of the own bindings that other segments use, then the rest.
pub struct Slots {
  shared: Vec<SharedSlot>,
  /// By `ReferenceId`. References to other bindings have the slot `NONE`.
  references: Vec<(u32, Uses)>,
  /// By `SymbolId`.
  symbols: Vec<u32>,
  is_import: Vec<bool>,
}

impl Slots {
  pub fn new(scoping: &Scoping, shared: Vec<SharedSlot>) -> Self {
    let mut this = Self {
      shared: vec![],
      references: vec![(NONE, Uses::default()); scoping.references_len()],
      symbols: vec![NONE; scoping.symbols_len()],
      is_import: vec![],
    };
    for slot in &shared {
      this.add(scoping, slot.symbol);
    }
    this.shared = shared;
    for &symbol in scoping.get_bindings(scoping.root_scope_id()).values() {
      if this.symbols[symbol.index()] == NONE {
        this.add(scoping, symbol);
      }
    }
    this
  }

  fn add(&mut self, scoping: &Scoping, symbol: SymbolId) {
    let slot = to_u32(self.is_import.len());
    for &reference in scoping.get_resolved_reference_ids(symbol) {
      self.references[reference.index()] = (slot, Uses::of(reference, scoping));
    }
    self.symbols[symbol.index()] = slot;
    self.is_import.push(scoping.symbol_flags(symbol).is_import());
  }
}

/// What is left of a segment. The first node has the code that isn't in any other node.
pub struct UseGraph {
  /// The bindings of the first slots.
  pub shared: Vec<SharedSlot>,
  nodes: Vec<Node>,
  uses: Vec<NodeUse>,
  /// The node with the code of the tail that isn't in any other node. All nodes after it are
  /// parts of the tail, too.
  tail: usize,
  /// By slot. The reads of a function in its own declaration don't count.
  pub totals: Vec<Uses>,
  pub is_called: Vec<bool>,
  pub is_declared: Vec<bool>,
  pub has_direct_eval: bool,
}

/// Code that disappears as a whole.
struct Node {
  kind: NodeKind,
  /// The nodes inside of this one are those between it and this index.
  end: u32,
  /// The last one of the uses that aren't in a node inside of this one.
  last_use: u32,
}

/// When the code is dead, apart from being inside of dead code. The numbers are slots.
#[derive(Clone, Copy)]
enum NodeKind {
  Never,
  /// A function declaration is dead if no other code uses it. Functions that only use each other
  /// are dead, too.
  Function(u32),
  /// Another declaration without side effects is dead if nothing uses it.
  Declaration(u32),
  /// An assignment is dead if nothing reads the variable. Its value isn't a part of the node if
  /// it has side effects.
  Assignment(u32),
}

impl NodeKind {
  fn slot(self) -> Option<u32> {
    match self {
      Self::Never => None,
      Self::Function(slot) | Self::Declaration(slot) | Self::Assignment(slot) => Some(slot),
    }
  }
}

/// All uses of a binding in a node.
struct NodeUse {
  node: u32,
  slot: u32,
  uses: Uses,
  /// Another one of the same node.
  previous: u32,
}

impl UseGraph {
  pub fn new(
    body: &[Statement<'_>],
    tail: &[Statement<'_>],
    slots: Slots,
    cx: &FactContext<'_>,
  ) -> Self {
    let Slots { shared, references, symbols, is_import } = slots;
    let len = is_import.len();
    let mut is_assignable = vec![false; len];
    for (slot, shared) in shared.iter().enumerate() {
      is_assignable[slot] = shared.is_assignable;
    }
    let mut builder = GraphBuilder {
      references: &references,
      symbols: &symbols,
      is_import: &is_import,
      cx,
      graph: Self {
        shared,
        nodes: vec![Node { kind: NodeKind::Never, end: 0, last_use: NONE }],
        uses: vec![],
        tail: 0,
        totals: vec![Uses::default(); len],
        is_called: vec![false; len],
        is_declared: vec![false; len],
        has_direct_eval: false,
      },
      node: 0,
      function: NONE,
      is_assignable,
      last_uses: vec![NONE; len],
      names: vec![],
      unknown: vec![],
    };
    for statement in body {
      builder.visit_top_level(statement);
    }
    builder.start_tail();
    for statement in tail {
      builder.visit_top_level(statement);
    }
    builder.finish()
  }

  fn uses(&self, node: usize) -> impl Iterator<Item = &NodeUse> {
    let mut next = self.nodes[node].last_use;
    std::iter::from_fn(move || {
      let used = self.uses.get(next as usize)?;
      next = used.previous;
      Some(used)
    })
  }
}

struct GraphBuilder<'s, 'a> {
  /// See `Slots`.
  references: &'s [(u32, Uses)],
  symbols: &'s [u32],
  is_import: &'s [bool],
  cx: &'s FactContext<'s>,
  graph: UseGraph,
  /// The node that is visited.
  node: u32,
  /// The slot of the function that is visited. A function that only uses itself is dead.
  function: u32,
  /// Whether the minifier knows the declaration of a variable at this point, by slot.
  is_assignable: Vec<bool>,
  /// The index of the last use of a binding in the graph.
  last_uses: Vec<u32>,
  /// The declared bindings that aren't shared.
  names: Vec<(&'a str, u32)>,
  /// The names of references that the minifier added.
  unknown: Vec<&'a str>,
}

impl<'a> GraphBuilder<'_, 'a> {
  fn visit_top_level(&mut self, statement: &Statement<'a>) {
    match statement {
      // The code in the `eval` can use everything.
      _ if self.cx.links.has_direct_eval => self.visit_statement(statement),
      Statement::FunctionDeclaration(function) => {
        let slot = self.slot_of(function.id.as_ref());
        self.visit_node(NodeKind::Function, slot, true, |this| this.visit_statement(statement));
      }
      Statement::ClassDeclaration(class) if !class.may_have_side_effects(self.cx) => {
        let slot = self.slot_of(class.id.as_ref());
        self.visit_node(NodeKind::Declaration, slot, false, |this| this.visit_statement(statement));
      }
      Statement::VariableDeclaration(declaration) => self.visit_variables(declaration),
      _ => self.visit_statement(statement),
    }
  }

  fn visit_variables(&mut self, declaration: &VariableDeclaration<'a>) {
    for declarator in &declaration.declarations {
      let id = match &declarator.id {
        BindingPattern::BindingIdentifier(id) if !declaration.kind.is_using() => Some(&**id),
        _ => None,
      };
      let slot = self.slot_of(id);
      let init = declarator.init.as_ref();
      if init.is_some_and(|init| init.may_have_side_effects(self.cx)) {
        self.visit_variable_declarator(declarator);
      } else {
        let is_function = init.is_some_and(Expression::is_function);
        self.visit_node(NodeKind::Declaration, slot, is_function, |this| {
          this.visit_variable_declarator(declarator);
        });
      }
      if let Some(slot) = slot
        && !declaration.kind.is_const()
      {
        self.is_assignable[slot as usize] = true;
      }
    }
  }

  /// Visits an expression whose value isn't used.
  fn visit_unused(&mut self, it: &Expression<'a>) {
    match it {
      Expression::AssignmentExpression(assignment) => self.visit_assignment(assignment, false),
      Expression::SequenceExpression(sequence) => {
        for expression in &sequence.expressions {
          self.visit_unused(expression);
        }
      }
      _ => self.visit_expression(it),
    }
  }

  fn visit_assignment(&mut self, it: &AssignmentExpression<'a>, is_value_used: bool) {
    let target = match &it.left {
      AssignmentTarget::AssignmentTargetIdentifier(id)
        if it.operator == AssignmentOperator::Assign && !self.cx.links.has_direct_eval =>
      {
        self.uses_of(id).map(|(slot, _)| slot)
      }
      _ => None,
    };
    let Some(slot) = target.filter(|&slot| self.is_assignable[slot as usize]) else {
      return walk_js::walk_assignment_expression(self, it);
    };
    let has_value = !is_value_used && !it.right.may_have_side_effects(self.cx);
    self.visit_node(NodeKind::Assignment, Some(slot), false, |this| {
      this.add(slot, Uses { writes: 1, ..Uses::default() });
      if has_value {
        this.visit_expression(&it.right);
      }
    });
    if !has_value {
      self.visit_expression(&it.right);
    }
  }

  /// Without a slot, the code becomes a part of the node around it.
  fn visit_node(
    &mut self,
    kind: fn(u32) -> NodeKind,
    slot: Option<u32>,
    is_function: bool,
    visit: impl FnOnce(&mut Self),
  ) {
    let Some(slot) = slot else { return visit(self) };
    let index = self.graph.nodes.len();
    self.graph.nodes.push(Node { kind: kind(slot), end: 0, last_use: NONE });
    let outer = std::mem::replace(&mut self.node, to_u32(index));
    if is_function {
      self.function = slot;
    }
    visit(self);
    if is_function {
      self.function = NONE;
    }
    self.node = outer;
    self.graph.nodes[index].end = to_u32(self.graph.nodes.len());
  }

  fn start_tail(&mut self) {
    let tail = self.graph.nodes.len();
    self.graph.nodes.push(Node { kind: NodeKind::Never, end: 0, last_use: NONE });
    self.graph.nodes[0].end = to_u32(tail);
    self.graph.tail = tail;
    self.node = to_u32(tail);
  }

  fn add(&mut self, slot: u32, mut uses: Uses) {
    if slot == self.function {
      uses = Uses { writes: uses.writes, ..Uses::default() };
    }
    if !uses.is_used() {
      return;
    }
    self.graph.totals[slot as usize].add(uses);
    let last_use = &mut self.last_uses[slot as usize];
    match self.graph.uses.get_mut(*last_use as usize) {
      Some(last) if last.node == self.node => last.uses.add(uses),
      _ => {
        *last_use = to_u32(self.graph.uses.len());
        let node = &mut self.graph.nodes[self.node as usize];
        let previous = std::mem::replace(&mut node.last_use, *last_use);
        self.graph.uses.push(NodeUse { node: self.node, slot, uses, previous });
      }
    }
  }

  fn slot_of(&self, id: Option<&BindingIdentifier<'_>>) -> Option<u32> {
    let symbol = id?.symbol_id.get()?;
    self.symbols.get(symbol.index()).copied().filter(|&slot| slot != NONE)
  }

  fn uses_of(&mut self, id: &IdentifierReference<'a>) -> Option<(u32, Uses)> {
    let known = id.reference_id.get().and_then(|id| self.references.get(id.index()));
    if known.is_none() {
      self.unknown.push(id.name.as_str());
    }
    known.copied().filter(|&(slot, _)| slot != NONE)
  }

  fn finish(mut self) -> UseGraph {
    // A local binding can have the same name. Then the top-level one only seems to be used.
    if !self.unknown.is_empty() {
      let shared = self.graph.shared.iter().enumerate().map(|(slot, shared)| {
        (self.cx.links.shared[shared.id as usize].name.as_str(), to_u32(slot))
      });
      let slots: FxHashMap<&str, u32> = self.names.drain(..).chain(shared).collect();
      self.node = 0;
      for name in std::mem::take(&mut self.unknown) {
        if let Some(&slot) = slots.get(name) {
          self.add(slot, Uses { reads: 1, closure_reads: 1, writes: 1 });
        }
      }
    }

    let UseGraph { shared, nodes, totals, tail, .. } = &mut self.graph;
    let mut declarations = vec![NONE; totals.len()];
    for index in 0..nodes.len() {
      let kind = nodes[index].kind;
      let Some(slot) = kind.slot().map(|slot| slot as usize) else { continue };
      // The minifier has a reason if it keeps code that seems to be dead already.
      let is_kept = if matches!(kind, NodeKind::Assignment(_)) {
        totals[slot].read_count() == 0
          && !shared.get(slot).is_some_and(|shared| shared.is_read_elsewhere)
      } else {
        let other = std::mem::replace(&mut declarations[slot], to_u32(index));
        if let Some(other) = nodes.get_mut(other as usize) {
          other.kind = NodeKind::Never;
          true
        } else {
          !totals[slot].is_used() && slot >= shared.len()
        }
      };
      if is_kept {
        nodes[index].kind = NodeKind::Never;
      }
    }
    nodes[*tail].end = to_u32(nodes.len());
    self.graph
  }
}

impl<'a> VisitJs<'a> for GraphBuilder<'_, 'a> {
  fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
    if let Some((slot, uses)) = self.uses_of(it) {
      self.add(slot, uses);
    }
  }

  /// `Links` has the shared bindings that are exported.
  fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
    for specifier in &it.specifiers {
      if let ModuleExportName::IdentifierReference(id) = &specifier.local
        && let Some((slot, uses)) = self.uses_of(id)
        && slot as usize >= self.graph.shared.len()
        // An import that is only exported can be merged with the export.
        && !self.is_import[slot as usize]
      {
        self.add(slot, uses);
      }
    }
  }

  fn visit_expression_statement(&mut self, it: &ExpressionStatement<'a>) {
    self.visit_unused(&it.expression);
  }

  fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
    self.visit_assignment(it, true);
  }

  fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
    if let Expression::Identifier(callee) = &it.callee {
      self.graph.has_direct_eval |= !it.optional && callee.name == "eval";
      if let Some((slot, _)) = self.uses_of(callee) {
        self.graph.is_called[slot as usize] = true;
      }
    }
    walk_js::walk_call_expression(self, it);
  }

  fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
    if let Some(slot) = self.slot_of(Some(it)) {
      self.graph.is_declared[slot as usize] = true;
      if slot as usize >= self.graph.shared.len() {
        self.names.push((it.name.as_str(), slot));
      }
    }
  }
}

/// What is dead in the whole chunk.
pub struct Liveness<'s> {
  outputs: &'s [SegmentOutput],
  /// The index of the first slot and the first node, by segment.
  starts: Vec<(usize, usize)>,
  /// The slot of a shared binding in the segment that declares it.
  shared: Vec<Option<usize>>,
  /// The slots of the shared bindings that are exported.
  exported: Vec<usize>,
  /// How the code that isn't dead uses a binding. The uses of a shared binding in all segments are
  /// at its slot in the segment that declares it.
  counts: Vec<Uses>,
  is_dead: Vec<bool>,
  /// The nodes of a binding: the first one by slot, and the next one by node.
  first_nodes: Vec<u32>,
  next_nodes: Vec<u32>,
  /// The bindings that lost their last read.
  unread: Vec<usize>,
}

impl<'s> Liveness<'s> {
  pub fn find(outputs: &'s [SegmentOutput], links: &Links) -> Self {
    let mut starts = Vec::with_capacity(outputs.len());
    let mut shared = vec![None; links.shared.len()];
    let (mut slots, mut nodes) = (0, 0);
    for (segment, output) in outputs.iter().enumerate() {
      starts.push((slots, nodes));
      for (slot, it) in output.graph.shared.iter().enumerate() {
        if links.shared[it.id as usize].owner == segment {
          shared[it.id as usize] = Some(slots + slot);
        }
      }
      slots += output.graph.totals.len();
      nodes += output.graph.nodes.len();
    }
    let mut this = Self {
      outputs,
      starts,
      shared,
      exported: vec![],
      counts: vec![Uses::default(); slots],
      is_dead: vec![false; nodes],
      first_nodes: vec![NONE; slots],
      next_nodes: vec![NONE; nodes],
      unread: vec![],
    };

    for (segment, output) in outputs.iter().enumerate() {
      let first_node = this.starts[segment].1;
      for (slot, &uses) in output.graph.totals.iter().enumerate() {
        let binding = this.binding(segment, to_u32(slot));
        this.counts[binding].add(uses);
      }
      for (index, node) in output.graph.nodes.iter().enumerate() {
        if let Some(slot) = node.kind.slot() {
          let binding = this.binding(segment, slot);
          let next = std::mem::replace(&mut this.first_nodes[binding], to_u32(first_node + index));
          this.next_nodes[first_node + index] = next;
        }
      }
    }
    for (slot, shared) in this.shared.iter().zip(&links.shared) {
      // An import that is only exported can be merged with the export.
      if let Some(slot) = *slot
        && shared.is_exported
        && !shared.flags.is_import()
      {
        this.exported.push(slot);
        this.counts[slot].reads += 1;
      }
    }

    this.unread.extend((0..slots).filter(|&slot| this.counts[slot].read_count() == 0));
    this.remove_unused();
    for _ in 0..MAX_SEARCHES {
      if !this.remove_unreachable_functions() {
        break;
      }
      this.remove_unused();
    }
    this
  }

  /// The slot of a binding in the segment that declares it.
  fn binding(&self, segment: usize, slot: u32) -> usize {
    let shared = self.outputs[segment].graph.shared.get(slot as usize);
    shared
      .and_then(|shared| self.shared[shared.id as usize])
      .unwrap_or(self.starts[segment].0 + slot as usize)
  }

  /// The segment of a node and its index there.
  fn locate(&self, node: u32) -> (usize, usize) {
    let node = node as usize;
    let segment = self.starts.partition_point(|&(_, first)| first <= node) - 1;
    (segment, node - self.starts[segment].1)
  }

  fn remove_unused(&mut self) {
    while let Some(binding) = self.unread.pop() {
      let mut node = self.first_nodes[binding];
      while node != NONE {
        let (segment, index) = self.locate(node);
        let is_dead = match self.outputs[segment].graph.nodes[index].kind {
          NodeKind::Never => false,
          NodeKind::Assignment(_) => self.counts[binding].read_count() == 0,
          NodeKind::Function(_) | NodeKind::Declaration(_) => !self.counts[binding].is_used(),
        };
        if is_dead {
          self.remove(segment, index);
        }
        node = self.next_nodes[node as usize];
      }
    }
  }

  fn remove(&mut self, segment: usize, node: usize) {
    let graph = &self.outputs[segment].graph;
    let first_node = self.starts[segment].1;
    for index in node..graph.nodes[node].end as usize {
      if std::mem::replace(&mut self.is_dead[first_node + index], true) {
        continue;
      }
      for used in graph.uses(index) {
        let binding = self.binding(segment, used.slot);
        self.counts[binding].remove(used.uses);
        if self.counts[binding].read_count() == 0 {
          self.unread.push(binding);
        }
      }
    }
  }

  /// Returns whether there were any.
  fn remove_unreachable_functions(&mut self) -> bool {
    let mut search = Search { is_reached: vec![false; self.counts.len()], functions: vec![] };
    for &binding in &self.exported {
      search.reach(self, binding);
    }
    for (segment, output) in self.outputs.iter().enumerate() {
      let mut index = 0;
      while let Some(node) = output.graph.nodes.get(index) {
        index = match node.kind {
          NodeKind::Function(_) => node.end as usize,
          _ => {
            search.visit(self, segment, index);
            index + 1
          }
        };
      }
    }
    while let Some((segment, function)) = search.functions.pop() {
      for index in function..self.outputs[segment].graph.nodes[function].end as usize {
        search.visit(self, segment, index);
      }
    }

    let mut is_any_dead = false;
    for (segment, output) in self.outputs.iter().enumerate() {
      for (index, node) in output.graph.nodes.iter().enumerate() {
        if let NodeKind::Function(slot) = node.kind
          && !search.is_reached[self.binding(segment, slot)]
          && !self.is_dead[self.starts[segment].1 + index]
        {
          self.remove(segment, index);
          is_any_dead = true;
        }
      }
    }
    is_any_dead
  }

  /// Whether some code of the segment is dead that the minifier doesn't know about yet.
  pub fn has_dead_code(&self, segment: usize) -> bool {
    let start = self.starts[segment].1;
    self.is_dead[start..start + self.outputs[segment].graph.nodes.len()].contains(&true)
  }

  /// Replaces the uses of the shared bindings by those that aren't in dead code.
  pub fn update(&self, links: &mut Links) {
    for shared in &mut links.shared {
      (shared.own, shared.before, shared.after) = Default::default();
    }
    for uses in links.foreign.iter_mut().flatten() {
      *uses = Uses::default();
    }
    for (segment, SegmentOutput { graph, .. }) in self.outputs.iter().enumerate() {
      for index in 0..graph.nodes.len() {
        if self.is_dead[self.starts[segment].1 + index] {
          continue;
        }
        for used in graph.uses(index) {
          if let Some(SharedSlot { id, .. }) = graph.shared.get(used.slot as usize) {
            let shared = &mut links.shared[*id as usize];
            shared.uses_mut(segment, index >= graph.tail).add(used.uses);
            if let Some(uses) = links.foreign[segment].get_mut(used.slot as usize) {
              uses.add(used.uses);
            }
          }
        }
      }
    }
  }
}

/// Finds the functions that code outside of functions can reach.
struct Search {
  is_reached: Vec<bool>,
  functions: Vec<(usize, usize)>,
}

impl Search {
  fn visit(&mut self, liveness: &Liveness<'_>, segment: usize, node: usize) {
    if !liveness.is_dead[liveness.starts[segment].1 + node] {
      for used in liveness.outputs[segment].graph.uses(node) {
        self.reach(liveness, liveness.binding(segment, used.slot));
      }
    }
  }

  fn reach(&mut self, liveness: &Liveness<'_>, binding: usize) {
    if std::mem::replace(&mut self.is_reached[binding], true) {
      return;
    }
    let mut node = liveness.first_nodes[binding];
    while node != NONE {
      let (segment, index) = liveness.locate(node);
      if matches!(liveness.outputs[segment].graph.nodes[index].kind, NodeKind::Function(_)) {
        self.functions.push((segment, index));
      }
      node = liveness.next_nodes[node as usize];
    }
  }
}

#[expect(clippy::cast_possible_truncation, reason = "there are fewer of them than bytes")]
fn to_u32(index: usize) -> u32 {
  index as u32
}
