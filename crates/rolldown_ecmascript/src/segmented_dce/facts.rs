//! What the minifier knows about a binding from its declaration, so it can be passed on to the
//! segments that use the binding.

use oxc::{
  ast::ast::{
    ArrowFunctionExpression, BindingIdentifier, BindingPattern, CallExpression, Expression,
    FormalParameters, Function, IdentifierReference, NewExpression, Statement, UnaryOperator,
    VariableDeclaration, VariableDeclarator,
  },
  ast_visit::{VisitJsMut, walk_js_mut},
  minifier::CompressOptions,
  semantic::ReferenceId,
  transformer::EngineTargets,
};
use oxc_ecmascript::{
  ConstantValue, GlobalContext, ValueType,
  side_effects::{
    MayHaveSideEffects, MayHaveSideEffectsContext, PropertyReadSideEffects, is_pure_function,
  },
};
use oxc_str::CompactStr;

use super::{
  link::{Links, Shared},
  segment::Segment,
};

/// The minifier only uses these facts for bindings that are never assigned to.
#[derive(Default)]
pub enum Fact {
  #[default]
  Unknown,
  /// A function without side effects.
  PureFunction {
    returns_undefined: bool,
  },
  Constant(Constant),
}

pub enum Constant {
  /// A declaration without a value.
  Uninitialized,
  Undefined,
  Null,
  Boolean(bool),
  Number(f64),
  /// The digits, with a sign if it's negative.
  BigInt(CompactStr),
  String(CompactStr),
}

impl Constant {
  fn value_type(&self) -> ValueType {
    match self {
      Self::Uninitialized | Self::Undefined => ValueType::Undefined,
      Self::Null => ValueType::Null,
      Self::Boolean(_) => ValueType::Boolean,
      Self::Number(_) => ValueType::Number,
      Self::BigInt(_) => ValueType::BigInt,
      Self::String(_) => ValueType::String,
    }
  }

  /// Whether the minifier only replaces a few reads by the value.
  pub fn is_long(&self) -> bool {
    match self {
      Self::Uninitialized | Self::Undefined | Self::Null | Self::Boolean(_) => false,
      Self::Number(value) => value.fract() != 0.0 || !(-99.0..=999.0).contains(value),
      Self::BigInt(_) => true,
      Self::String(value) => value.len() > 3,
    }
  }
}

/// The value of `(0, value)` is `value`. Other expressions in a sequence can call a function that
/// reads the variable before it is initialized. For `let` and `const` that is an error.
fn initial_value<'b, 'a>(
  init: &'b Expression<'a>,
  declaration: &VariableDeclaration<'a>,
) -> Option<&'b Expression<'a>> {
  match init {
    Expression::SequenceExpression(sequence)
      if declaration.kind.is_lexical()
        || sequence.expressions.len() == 2 && sequence.expressions[0].is_number_0() =>
    {
      sequence.expressions.last()
    }
    init => Some(init),
  }
}

/// What a reference is to.
#[derive(Clone, Copy)]
pub enum Target {
  Unknown,
  Global,
  /// A top-level binding with a constant value.
  Constant(ValueType),
}

/// Finds the targets of the references by `ReferenceId`. The segment isn't linked yet.
pub fn reference_targets(segment: &Segment, links: &Links) -> Vec<Target> {
  let scoping = &segment.scoping;
  let mut targets = vec![Target::Unknown; scoping.references_len()];
  for (name, references) in scoping.root_unresolved_references() {
    let target = match links.id(name.as_str()).map(|id| &links.shared[id as usize]) {
      None => Target::Global,
      Some(shared) => match &shared.fact {
        Fact::Constant(constant) if !shared.is_written() => Target::Constant(constant.value_type()),
        _ => continue,
      },
    };
    for reference in references {
      targets[reference.index()] = target;
    }
  }
  if !links.has_direct_eval {
    for (id, constant) in constants(&segment.cell.borrow_dependent().body) {
      let shared = links.id(id.name.as_str()).map(|id| &links.shared[id as usize]);
      let symbol = id.symbol_id();
      if !scoping.symbol_is_mutated(symbol)
        && scoping.symbol_redeclarations(symbol).is_empty()
        && !shared.is_some_and(Shared::is_written)
      {
        for reference in scoping.get_resolved_reference_ids(symbol) {
          targets[reference.index()] = Target::Constant(constant.value_type());
        }
      }
    }
  }
  targets
}

/// The top-level variables that are declared with a constant value.
pub fn constants<'b, 'a>(
  statements: &'b [Statement<'a>],
) -> impl Iterator<Item = (&'b BindingIdentifier<'a>, Constant)> {
  let declarations = statements.iter().filter_map(|statement| match statement {
    Statement::VariableDeclaration(declaration) => Some(&**declaration),
    _ => None,
  });
  declarations.flat_map(|declaration| {
    declaration.declarations.iter().filter_map(|declarator| {
      let BindingPattern::BindingIdentifier(id) = &declarator.id else { return None };
      Some((&**id, declared_constant(declarator, declaration)?))
    })
  })
}

fn declared_constant(
  declarator: &VariableDeclarator<'_>,
  declaration: &VariableDeclaration<'_>,
) -> Option<Constant> {
  match &declarator.init {
    Some(init) => constant(initial_value(init, declaration)?),
    None => Some(Constant::Uninitialized),
  }
}

/// Answers the questions of `MayHaveSideEffects` like the minifier does for the whole chunk.
pub struct FactContext<'s> {
  /// By `ReferenceId`.
  pub targets: &'s [Target],
  pub links: &'s Links,
  pub options: &'s CompressOptions,
}

impl FactContext<'_> {
  /// Collects what these statements say about the shared bindings that they declare.
  pub fn collect(&self, statements: &[Statement<'_>]) -> Vec<(u32, Fact)> {
    // A direct `eval` can assign to all bindings.
    if self.links.has_direct_eval {
      return vec![];
    }
    let mut facts = vec![];
    for statement in statements {
      match statement {
        Statement::FunctionDeclaration(function) => {
          let id = function.id.as_ref().and_then(|id| self.links.id(id.name.as_str()));
          facts.extend(id.map(|id| (id, self.function(function))));
        }
        Statement::VariableDeclaration(declaration) => {
          for declarator in &declaration.declarations {
            if let BindingPattern::BindingIdentifier(id) = &declarator.id
              && let Some(id) = self.links.id(id.name.as_str())
            {
              facts.push((id, self.variable(declarator, declaration)));
            }
          }
        }
        _ => {}
      }
    }
    facts
  }

  fn variable(
    &self,
    declarator: &VariableDeclarator<'_>,
    declaration: &VariableDeclaration<'_>,
  ) -> Fact {
    match declarator.init.as_ref().and_then(|init| initial_value(init, declaration)) {
      Some(Expression::ArrowFunctionExpression(arrow)) => self.arrow_function(arrow),
      Some(Expression::FunctionExpression(function)) => self.function(function),
      _ => declared_constant(declarator, declaration).map_or(Fact::Unknown, Fact::Constant),
    }
  }

  fn function(&self, function: &Function<'_>) -> Fact {
    let Some(body) = &function.body else { return Fact::Unknown };
    if function.r#async || function.generator || !self.are_pure_parameters(&function.params) {
      return Fact::Unknown;
    }
    if body.statements.iter().any(|statement| statement.may_have_side_effects(self)) {
      return Fact::Unknown;
    }
    Fact::PureFunction { returns_undefined: body.is_empty() }
  }

  fn arrow_function(&self, arrow: &ArrowFunctionExpression<'_>) -> Fact {
    if arrow.r#async || !self.are_pure_parameters(&arrow.params) {
      return Fact::Unknown;
    }
    let has_side_effects = match arrow.get_expression() {
      Some(expression) => expression.may_have_side_effects(self),
      None => arrow.get_function_body().is_none_or(|body| {
        body.statements.iter().any(|statement| statement.may_have_side_effects(self))
      }),
    };
    if has_side_effects {
      return Fact::Unknown;
    }
    Fact::PureFunction { returns_undefined: arrow.body.is_empty() }
  }

  /// Destructuring can throw, and default values are evaluated.
  fn are_pure_parameters(&self, parameters: &FormalParameters<'_>) -> bool {
    parameters.items.iter().all(|parameter| {
      parameter.pattern.is_binding_identifier()
        && !parameter.initializer.as_ref().is_some_and(|init| init.may_have_side_effects(self))
    }) && parameters.rest.as_ref().is_none_or(|rest| rest.rest.argument.is_binding_identifier())
  }
}

fn constant(value: &Expression<'_>) -> Option<Constant> {
  Some(match value {
    Expression::NullLiteral(_) => Constant::Null,
    Expression::BooleanLiteral(boolean) => Constant::Boolean(boolean.value),
    Expression::NumericLiteral(number) => Constant::Number(number.value),
    Expression::BigIntLiteral(number) => Constant::BigInt(number.value.as_str().into()),
    Expression::StringLiteral(string) => Constant::String(string.value.as_str()?.into()),
    Expression::UnaryExpression(unary) => match (unary.operator, &unary.argument) {
      (UnaryOperator::Void, Expression::NumericLiteral(_)) => Constant::Undefined,
      (UnaryOperator::UnaryNegation, Expression::NumericLiteral(number)) => {
        Constant::Number(-number.value)
      }
      (UnaryOperator::UnaryNegation, Expression::BigIntLiteral(number)) => {
        Constant::BigInt(format!("-{}", number.value).into())
      }
      (UnaryOperator::LogicalNot, Expression::NumericLiteral(number)) => {
        Constant::Boolean(number.value == 0.0)
      }
      _ => return None,
    },
    _ => return None,
  })
}

impl FactContext<'_> {
  /// Nothing is known about references that the minifier added.
  fn target(&self, reference: ReferenceId) -> Target {
    self.targets.get(reference.index()).copied().unwrap_or(Target::Unknown)
  }
}

impl<'a> GlobalContext<'a> for FactContext<'_> {
  fn is_global_reference(&self, reference: &IdentifierReference<'a>) -> bool {
    reference.reference_id.get().is_some_and(|id| matches!(self.target(id), Target::Global))
  }

  /// The minifier replaces the reads by most other values if they matter here.
  fn get_constant_value_for_reference_id(&self, id: ReferenceId) -> Option<ConstantValue<'a>> {
    match self.target(id) {
      Target::Constant(ValueType::Undefined) => Some(ConstantValue::Undefined),
      Target::Constant(ValueType::Null) => Some(ConstantValue::Null),
      _ => None,
    }
  }

  fn value_type_for_reference_id(&self, id: ReferenceId) -> Option<ValueType> {
    match self.target(id) {
      Target::Constant(value_type) => Some(value_type),
      _ => None,
    }
  }
}

impl MayHaveSideEffectsContext<'_> for FactContext<'_> {
  fn engine_targets(&self) -> Option<&EngineTargets> {
    Some(&self.options.target)
  }

  fn annotations(&self) -> bool {
    self.options.treeshake.annotations
  }

  fn manual_pure_functions(&self, callee: &Expression<'_>) -> bool {
    let functions = &self.options.treeshake.manual_pure_functions;
    !functions.is_empty() && is_pure_function(callee, functions)
  }

  fn property_read_side_effects(&self) -> PropertyReadSideEffects {
    self.options.treeshake.property_read_side_effects
  }

  fn property_write_side_effects(&self) -> bool {
    self.options.treeshake.property_write_side_effects
  }

  fn unknown_global_side_effects(&self) -> bool {
    self.options.treeshake.unknown_global_side_effects
  }
}

/// Marks calls of functions that have `@__NO_SIDE_EFFECTS__` in another segment as pure, like the
/// minifier does for functions that it finds in the same program.
pub struct PureCalls {
  /// Whether a reference is to such a function, by `ReferenceId`.
  is_pure: Vec<bool>,
}

impl PureCalls {
  pub fn new(references_len: usize, functions: impl Iterator<Item = ReferenceId>) -> Option<Self> {
    let mut is_pure = vec![];
    for reference in functions {
      is_pure.resize(references_len, false);
      is_pure[reference.index()] = true;
    }
    (!is_pure.is_empty()).then_some(Self { is_pure })
  }

  fn is_pure(&self, callee: &Expression<'_>) -> bool {
    callee
      .get_identifier_reference()
      .and_then(|id| id.reference_id.get())
      .is_some_and(|id| self.is_pure[id.index()])
  }
}

impl<'a> VisitJsMut<'a> for PureCalls {
  fn visit_call_expression(&mut self, it: &mut CallExpression<'a>) {
    if self.is_pure(&it.callee) {
      it.pure = true;
    }
    walk_js_mut::walk_call_expression(self, it);
  }

  fn visit_new_expression(&mut self, it: &mut NewExpression<'a>) {
    if self.is_pure(&it.callee) {
      it.pure = true;
    }
    walk_js_mut::walk_new_expression(self, it);
  }
}
