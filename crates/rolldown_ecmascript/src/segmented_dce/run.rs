use std::path::PathBuf;

use memchr::memmem;
use oxc::{
  allocator::{Allocator, Box as ArenaBox, Vec as ArenaVec},
  ast::{
    ast::{
      Argument, ArrayAssignmentTargetElement, ArrayExpressionElement, ArrowFunctionBody,
      AssignmentOperator, AssignmentTarget, BindingIdentifier, BindingPattern, ExportSpecifier,
      Expression, FormalParameterKind, FormalParameters, FunctionBody, FunctionType,
      IdentifierName, IdentifierReference, ImportOrExportKind, ModuleExportName, Program,
      Statement, VariableDeclarationKind, VariableDeclarator,
    },
    builder::AstBuilder,
  },
  codegen::{Codegen, CodegenOptions},
  minifier::Compressor,
  semantic::{
    NodeId, Reference, ReferenceFlags, ReferenceId, ScopeFlags, ScopeId, Scoping, SymbolFlags,
    SymbolId,
  },
  span::SPAN,
};

use super::{
  Context, Job,
  facts::{Constant, Fact, FactContext},
  link::{Links, MAX_READS, Shared},
  live::{SharedSlot, Slots, UseGraph},
  output::{SegmentMap, SegmentOutput},
  segment::{BARRIER_LINE, KEEP, Segment, barrier_index, marker, marker_mut},
  uses::{ForeignUses, Uses},
};

/// Removes the dead code of a segment and prints the rest. `None` if the markers aren't as
/// expected afterwards.
pub fn run(cx: &Context<'_>, links: &Links, job: Job) -> Option<SegmentOutput> {
  let Job { index, segment, foreign, targets } = job;
  let Segment { range, mut cell, scoping, start_lines, is_line_added, .. } = segment;
  let is_first = index == 0;
  cell.with_dependent_mut(|allocator, program| {
    let mut linker = Linker {
      allocator,
      builder: AstBuilder::from_program(allocator, program),
      root: scoping.root_scope_id(),
      scoping,
    };
    let Link { start_len, end_len, shared } = linker.link(program, links, index, &foreign)?;
    let slots = Slots::new(&linker.scoping, shared);
    Compressor::new(allocator).dead_code_elimination_with_scoping(
      program,
      linker.scoping,
      cx.compress.clone(),
    );

    // Check that the markers are still there and only those.
    let barrier = barrier_index(program)?;
    let keeps: Vec<(usize, usize)> = program
      .body
      .iter()
      .enumerate()
      .filter_map(|(index, statement)| {
        marker(statement, KEEP).map(|call| (index, call.arguments.len()))
      })
      .collect();
    let (start, end) = match (is_first, keeps.as_slice()) {
      (true, &[(end, len)]) if len == end_len => (0, end),
      (false, &[(_, len), (start, 0), (end, last_len)])
        if len == start_len && last_len == end_len =>
      {
        (start + 1, end)
      }
      _ => return None,
    };
    if start > barrier || end < barrier {
      return None;
    }

    let facts_cx = FactContext { targets: &targets, links, options: &cx.compress };
    let body = &program.body[start..barrier];
    let tail = if is_first { &program.body[end + 1..] } else { &[] };
    let graph = UseGraph::new(body, tail, slots, &facts_cx);
    let facts = facts_cx.collect(body);

    // The barrier is printed too. It owns the comments at the end of the segment.
    if is_first {
      program.body.drain(barrier + 1..=end);
    } else {
      program.directives.clear();
      program.body.truncate(barrier + 1);
      program.body.drain(..start);
    }
    let ret = Codegen::new()
      .with_options(CodegenOptions {
        source_map_path: cx.is_sourcemap_enabled.then(PathBuf::new),
        ..cx.codegen.clone()
      })
      .build(program);
    let mut code = ret.code;
    let barrier = memmem::find(code.as_bytes(), BARRIER_LINE.as_bytes())?;
    let tail = code[barrier + BARRIER_LINE.len()..].to_string();
    // A property can have the same name if it is written with an escape.
    if memmem::find(tail.as_bytes(), BARRIER_LINE.as_bytes()).is_some() {
      return None;
    }
    code.truncate(barrier);
    let map =
      ret.map.map(|map| SegmentMap::new(map, &cx.source[range], &code, start_lines, is_line_added));

    Some(SegmentOutput { code, tail, map, graph, facts })
  })
}

/// What was added to the program of a segment.
struct Link {
  /// The numbers of arguments of the `KEEP` markers.
  start_len: usize,
  end_len: usize,
  /// The bindings of other segments and then the own ones that other segments use.
  shared: Vec<SharedSlot>,
}

/// Adds to the program of a segment what the minifier has to know about the other segments.
struct Linker<'a> {
  allocator: &'a Allocator,
  builder: AstBuilder<'a>,
  scoping: Scoping,
  root: ScopeId,
}

/// The arguments of a call of the `KEEP` marker.
#[derive(Default)]
struct Arguments<'a> {
  expressions: Vec<Expression<'a>>,
  closure_reads: Vec<(SymbolId, &'a str, u32)>,
}

impl<'a> Linker<'a> {
  fn link(
    &mut self,
    program: &mut Program<'a>,
    links: &Links,
    index: usize,
    foreign: &ForeignUses,
  ) -> Option<Link> {
    let is_first = index == 0;
    let mut slots = Vec::with_capacity(foreign.uses.len() + links.owned[index].len());
    let mut start = Arguments::default();
    let mut end = Arguments::default();
    let mut start_stubs = vec![];
    let mut end_stubs = vec![];
    let mut exports = vec![];

    // The bindings of other segments that this segment uses.
    for (used, &live) in foreign.uses.iter().zip(&links.foreign[index]) {
      let shared = &links.shared[used.shared as usize];
      let name: &'a str = self.allocator.alloc_str(&shared.name);
      let symbol = self.bind(name, shared.flags, foreign.references(used));
      // This has the uses in dead code, too, because they are still in the program.
      let own = used.total();
      let mut elsewhere = shared.total();
      elsewhere.remove(live);
      let is_never_read = shared.is_never_read() && own.writes > 0;
      let is_declared_later = shared.owner > index;
      // The variable doesn't have its value yet when the segment calls the function.
      let is_called_early = is_declared_later && shared.flags.is_variable() && used.body.reads > 0;
      let stub = if is_never_read {
        // The minifier only removes the assignments when there is a declaration.
        Some(self.variable_stub(symbol, name, shared.flags, None))
      } else if is_called_early && matches!(shared.fact, Fact::PureFunction { .. }) {
        None
      } else {
        self.stub(symbol, name, shared)
      };
      slots.push(SharedSlot {
        id: used.shared,
        symbol,
        is_read_elsewhere: !is_never_read,
        is_written_elsewhere: is_never_read || stub.is_none(),
        is_assignable: shared.is_plain_variable
          && !shared.flags.is_const_variable()
          && !is_declared_later,
      });
      if !is_never_read {
        if elsewhere.writes > 0 {
          end.expressions.push(self.write_expression(symbol, name));
        }
        let read_count = match shared.fact {
          // Whether a constant replaces the reads depends on their number.
          Fact::Constant(_) if stub.is_some() => elsewhere.read_count().min(MAX_READS),
          // When the minifier knows the declaration, it also removes assignments to the properties
          // of a binding that isn't used otherwise.
          _ if stub.is_some() => 1,
          _ => u32::from(own.writes > 0 && (elsewhere.read_count() > 0 || shared.is_exported)),
        };
        for _ in 0..read_count {
          end.expressions.push(self.read_expression(symbol, name, self.root));
        }
        if stub.is_some() && shared.is_exported && !is_first {
          exports.push((symbol, name));
        }
      }
      if let Some(stub) = stub {
        if is_declared_later { &mut end_stubs } else { &mut start_stubs }.push(stub);
      }
    }

    // The segment's own bindings that other segments use.
    for &id in &links.owned[index] {
      let shared = &links.shared[id as usize];
      if !shared.is_needed_elsewhere() {
        continue;
      }
      let name: &'a str = self.allocator.alloc_str(&shared.name);
      let symbol = self.scoping.get_root_binding(name.into())?;
      let elsewhere = shared.elsewhere();
      slots.push(SharedSlot {
        id,
        symbol,
        is_read_elsewhere: elsewhere.read_count() > 0 || shared.is_exported,
        is_written_elsewhere: elsewhere.writes > 0,
        // That depends on the position of the declaration.
        is_assignable: false,
      });
      if shared.is_exported && !is_first {
        exports.push((symbol, name));
      }
      self.add_uses(&mut start, symbol, name, shared.before);
      self.add_uses(&mut end, symbol, name, shared.after);
    }

    // Without a call of its own, the minifier can remove the last `eval` of the chunk.
    if links.has_direct_eval_elsewhere(index) {
      end.expressions.push(self.direct_eval());
    }

    let start = self.finish_arguments(start);
    let end = self.finish_arguments(end);
    let link = Link { start_len: start.len(), end_len: end.len(), shared: slots };
    if is_first {
      if !start.is_empty() || !start_stubs.is_empty() || !exports.is_empty() {
        return None;
      }
    } else {
      marker_mut(program.body.first_mut()?, KEEP)?
        .arguments
        .extend(start.into_iter().map(Argument::from));
    }
    let barrier = barrier_index(program)?;
    let end_index = barrier
      + program.body[barrier..].iter().position(|statement| marker(statement, KEEP).is_some())?;
    marker_mut(&mut program.body[end_index], KEEP)?
      .arguments
      .extend(end.into_iter().map(Argument::from));
    if !exports.is_empty() {
      let Statement::ExportNamedDeclaration(export) = program.body.last_mut()? else {
        return None;
      };
      for (symbol, name) in exports {
        let local = self.read(symbol, name, self.root);
        export.specifiers.push(ExportSpecifier::new(
          SPAN,
          ModuleExportName::IdentifierReference(local),
          ModuleExportName::IdentifierName(IdentifierName::new(SPAN, name, &self.builder)),
          ImportOrExportKind::Value,
          &self.builder,
        ));
      }
    }
    if !start_stubs.is_empty() || !end_stubs.is_empty() {
      let count = program.body.len() + start_stubs.len() + end_stubs.len();
      let mut body = ArenaVec::with_capacity_in(count, &self.allocator);
      std::mem::swap(&mut body, &mut program.body);
      for (index, statement) in body.into_iter().enumerate() {
        if index == end_index {
          program.body.extend(end_stubs.drain(..));
        }
        program.body.push(statement);
        if index == 0 {
          program.body.extend(start_stubs.drain(..));
        }
      }
    }
    Some(link)
  }

  /// Declares a binding of another segment.
  fn bind(&mut self, name: &'a str, flags: SymbolFlags, references: &[ReferenceId]) -> SymbolId {
    let symbol = self.scoping.create_symbol(SPAN, name.into(), flags, self.root, NodeId::DUMMY);
    self.scoping.add_binding(self.root, name.into(), symbol);
    for &reference in references {
      self.scoping.get_reference_mut(reference).set_symbol_id(symbol);
      self.scoping.add_resolved_reference(symbol, reference);
    }
    // This order always removes the first one of the remaining references, which is found
    // without a search.
    if let Some((first, rest)) = references.split_first() {
      for &reference in std::iter::once(first).chain(rest.iter().rev()) {
        self.scoping.delete_root_unresolved_reference(name.into(), reference);
      }
    }
    symbol
  }

  fn read(&mut self, symbol: SymbolId, name: &'a str, scope: ScopeId) -> IdentifierReference<'a> {
    let id = IdentifierReference::new(SPAN, name, &self.builder);
    let node = id.node_id.get();
    let reference = self.scoping.create_reference(Reference::new_with_symbol_id(
      node,
      symbol,
      scope,
      ReferenceFlags::Read,
    ));
    self.scoping.add_resolved_reference(symbol, reference);
    id.reference_id.set(Some(reference));
    id
  }

  fn read_expression(&mut self, symbol: SymbolId, name: &'a str, scope: ScopeId) -> Expression<'a> {
    let id = self.read(symbol, name, scope);
    Expression::Identifier(ArenaBox::new_in(id, &self.allocator))
  }

  /// `[name] = 0`. The minifier would remove `name = 0` and the declaration if nothing reads the
  /// binding.
  fn write_expression(&mut self, symbol: SymbolId, name: &'a str) -> Expression<'a> {
    let reference = self.scoping.create_reference(Reference::new_with_symbol_id(
      NodeId::DUMMY,
      symbol,
      self.root,
      ReferenceFlags::Write,
    ));
    self.scoping.add_resolved_reference(symbol, reference);
    let target = ArrayAssignmentTargetElement::new_assignment_target_identifier_with_reference_id(
      SPAN,
      name,
      reference,
      &self.builder,
    );
    Expression::new_assignment_expression(
      SPAN,
      AssignmentOperator::Assign,
      AssignmentTarget::new_array_assignment_target(SPAN, [target], None, &self.builder),
      self.zero(),
      &self.builder,
    )
  }

  /// `eval()`. With it, the minifier keeps all top-level bindings as they are.
  fn direct_eval(&mut self) -> Expression<'a> {
    let callee = IdentifierReference::new(SPAN, "eval", &self.builder);
    let node = callee.node_id.get();
    let reference =
      self.scoping.create_reference(Reference::new(node, self.root, ReferenceFlags::Read));
    self.scoping.add_root_unresolved_reference("eval".into(), reference);
    callee.reference_id.set(Some(reference));
    self.scoping.scope_flags_mut(self.root).insert(ScopeFlags::DirectEval);
    let callee = Expression::Identifier(ArenaBox::new_in(callee, &self.allocator));
    Expression::new_call_expression(SPAN, callee, None, [], false, &self.builder)
  }

  fn zero(&self) -> Expression<'a> {
    Expression::new_numeric_literal(SPAN, 0.0, None, &self.builder)
  }

  fn add_uses(&mut self, to: &mut Arguments<'a>, symbol: SymbolId, name: &'a str, uses: Uses) {
    for _ in 0..uses.reads.min(MAX_READS) {
      to.expressions.push(self.read_expression(symbol, name, self.root));
    }
    if uses.closure_reads > 0 {
      to.closure_reads.push((symbol, name, uses.closure_reads.min(MAX_READS)));
    }
    if uses.writes > 0 {
      to.expressions.push(self.write_expression(symbol, name));
    }
  }

  /// Adds a function for the reads that are in functions.
  fn finish_arguments(&mut self, arguments: Arguments<'a>) -> Vec<Expression<'a>> {
    let Arguments { mut expressions, closure_reads } = arguments;
    if !closure_reads.is_empty() {
      let scope = self.add_function_scope(ScopeFlags::Arrow);
      let mut reads = ArenaVec::new_in(&self.allocator);
      for (symbol, name, count) in closure_reads {
        for _ in 0..count {
          reads.push(ArrayExpressionElement::from(self.read_expression(symbol, name, scope)));
        }
      }
      let array = Expression::new_array_expression(SPAN, reads, &self.builder);
      expressions.push(self.arrow_function(ArrowFunctionBody::from(array), scope));
    }
    expressions
  }

  fn add_function_scope(&mut self, flags: ScopeFlags) -> ScopeId {
    let strict = self.scoping.scope_flags(self.root) & ScopeFlags::StrictMode;
    self.scoping.add_scope(Some(self.root), NodeId::DUMMY, ScopeFlags::Function | flags | strict)
  }

  fn arrow_function(&self, body: ArrowFunctionBody<'a>, scope: ScopeId) -> Expression<'a> {
    let kind = FormalParameterKind::ArrowFormalParameters;
    let parameters = FormalParameters::boxed(SPAN, kind, [], None, &self.builder);
    Expression::new_arrow_function_expression_with_scope_id_and_pure_and_pife(
      SPAN,
      false,
      None,
      parameters,
      None,
      body,
      scope,
      false,
      false,
      &self.builder,
    )
  }

  /// A declaration that has the same meaning for the minifier as the one in another segment.
  fn stub(&mut self, symbol: SymbolId, name: &'a str, shared: &Shared) -> Option<Statement<'a>> {
    if shared.is_written() {
      return None;
    }
    let value = match &shared.fact {
      Fact::Unknown => return None,
      Fact::PureFunction { returns_undefined } if shared.flags.contains(SymbolFlags::Function) => {
        return Some(self.function_stub(symbol, name, *returns_undefined));
      }
      Fact::PureFunction { returns_undefined } => {
        let scope = self.add_function_scope(ScopeFlags::Arrow);
        let body = if *returns_undefined {
          ArrowFunctionBody::FunctionBody(FunctionBody::boxed(SPAN, [], [], &self.builder))
        } else {
          ArrowFunctionBody::from(self.zero())
        };
        Some(self.arrow_function(body, scope))
      }
      Fact::Constant(constant) => self.constant(constant),
    };
    Some(self.variable_stub(symbol, name, shared.flags, value))
  }

  fn variable_stub(
    &self,
    symbol: SymbolId,
    name: &'a str,
    flags: SymbolFlags,
    value: Option<Expression<'a>>,
  ) -> Statement<'a> {
    let kind = if flags.contains(SymbolFlags::ConstVariable) {
      VariableDeclarationKind::Const
    } else if flags.contains(SymbolFlags::BlockScopedVariable) {
      VariableDeclarationKind::Let
    } else {
      VariableDeclarationKind::Var
    };
    let id =
      BindingPattern::new_binding_identifier_with_symbol_id(SPAN, name, symbol, &self.builder);
    let declarator = VariableDeclarator::new(SPAN, id, None, value, false, &self.builder);
    Statement::new_variable_declaration(SPAN, kind, [declarator], false, &self.builder)
  }

  fn function_stub(
    &mut self,
    symbol: SymbolId,
    name: &'a str,
    returns_undefined: bool,
  ) -> Statement<'a> {
    let scope = self.add_function_scope(ScopeFlags::empty());
    let mut statements = ArenaVec::new_in(&self.allocator);
    if !returns_undefined {
      statements.push(Statement::new_return_statement(SPAN, Some(self.zero()), &self.builder));
    }
    let kind = FormalParameterKind::FormalParameter;
    Statement::new_function_declaration_with_scope_id_and_pure_and_pife(
      SPAN,
      FunctionType::FunctionDeclaration,
      Some(BindingIdentifier::new_with_symbol_id(SPAN, name, symbol, &self.builder)),
      false,
      false,
      false,
      None,
      None,
      FormalParameters::boxed(SPAN, kind, [], None, &self.builder),
      None,
      Some(FunctionBody::boxed(SPAN, [], statements, &self.builder)),
      scope,
      false,
      false,
      &self.builder,
    )
  }

  fn constant(&self, constant: &Constant) -> Option<Expression<'a>> {
    Some(match constant {
      Constant::Uninitialized => return None,
      Constant::Undefined => Expression::new_void_0(SPAN, &self.builder),
      Constant::Null => Expression::new_null_literal(SPAN, &self.builder),
      Constant::Boolean(value) => Expression::new_boolean_literal(SPAN, *value, &self.builder),
      Constant::Number(value) => Expression::new_numeric_literal(SPAN, *value, None, &self.builder),
      Constant::BigInt(value) => {
        let value: &'a str = self.allocator.alloc_str(value);
        Expression::new_big_int_literal(SPAN, value, None, &self.builder)
      }
      Constant::String(value) => {
        let value: &'a str = self.allocator.alloc_str(value);
        Expression::new_string_literal(SPAN, value, None, &self.builder)
      }
    })
  }
}
