use std::ops::Range;

use memchr::{memchr, memmem};
use oxc::{
  allocator::Allocator,
  ast::ast::{
    BindingPattern, CallExpression, Comment, CommentContent, CommentPlacement, Expression,
    ModuleExportName, Program, Statement,
  },
  parser::{ParseOptions, Parser},
  semantic::{ReferenceId, Scoping, SemanticBuilder},
  span::GetSpan,
};
use self_cell::self_cell;

use super::{Context, cuts::Cuts};

macro_rules! barrier {
  () => {
    "__rolldown_dce_barrier__"
  };
}
macro_rules! keep {
  () => {
    "__rolldown_dce_keep__"
  };
}

/// What the names of both markers start with. A chunk that contains it can't be processed.
const MARKER_PREFIX: &str = "__rolldown_dce_";
/// Nothing is known about this function, so the minifier moves nothing across its call.
pub const BARRIER: &str = barrier!();
pub const BARRIER_LINE: &str = concat!(barrier!(), "();\n");
/// The bindings that other segments use are passed to this function, so that the minifier sees
/// that they are used.
pub const KEEP: &str = keep!();

const STRICT: &str = "\"use strict\";\n";
/// The first call is for the uses in earlier segments. Declarations with facts about bindings of
/// earlier segments are added between the calls.
const START: &str = concat!(keep!(), "();\n", keep!(), "();\n");
/// The last call is for the uses in later segments.
const END: &str = concat!(barrier!(), "();\n", keep!(), "();\n");
/// Gets the bindings that the tail exports.
const EXPORT: &str = "export {};\n";

pub const END_LINES: u32 = 2;

self_cell!(
  pub struct SegmentProgram {
    owner: Allocator,

    #[covariant]
    dependent: Program,
  }
);

// SAFETY: The arena is owned by the cell, and everything in the cell was allocated in it. So all
// of it moves to the other thread together. See internal-docs/ast-construction/implementation.md.
unsafe impl Send for SegmentProgram {}

/// Why the text of a segment can't be processed on its own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reject {
  /// One of the cuts at its ends is in the middle of a statement.
  BadCut,
  /// The chunk can't be processed in segments.
  Unsupported,
}

/// A part of a chunk as a program of its own, with markers for the parts before and after it.
pub struct Segment {
  /// The part of the chunk, without the tail.
  pub range: Range<usize>,
  pub cell: SegmentProgram,
  pub scoping: Scoping,
  /// The lines and the bytes of the program's text before the text of the range.
  pub start_lines: u32,
  start_len: usize,
  /// Whether a line break was added to the text of the range.
  pub is_line_added: bool,
}

impl Segment {
  pub fn parse(cx: &Context<'_>, cuts: &Cuts, index: usize) -> Result<Self, Reject> {
    let range = cuts.range(index);
    let is_first = index == 0;
    let is_last = index + 1 == cuts.segment_count();
    let is_esm = cx.source_type.is_module();
    let body = &cx.source[range.clone()];
    let tail = if is_first { &cx.source[cuts.tail()..] } else { "" };
    let has_marker = |text: &str| memmem::find(text.as_bytes(), MARKER_PREFIX.as_bytes()).is_some();
    if has_marker(body) || has_marker(tail) {
      return Err(Reject::Unsupported);
    }

    let strict = if cx.is_strict && !is_first { STRICT } else { "" };
    let start = if is_first { "" } else { START };
    let is_line_added = !body.ends_with('\n');
    let line = if is_line_added { "\n" } else { "" };
    let export = if is_esm && !is_first { EXPORT } else { "" };
    let cell = SegmentProgram::try_new(Allocator::default(), |allocator| {
      let text = allocator.alloc_concat_strs_array([strict, start, body, line, END, tail, export]);
      let ret = Parser::new(allocator, text, cx.source_type)
        .with_options(ParseOptions { preserve_parens: false, ..ParseOptions::default() })
        .parse();
      if ret.fatal_error || !ret.diagnostics.is_empty() {
        return Err(Reject::BadCut);
      }
      let mut program = ret.program;
      if is_last && cuts.tail() == cx.source.len() {
        move_last_comments(&mut program);
      }
      Ok(program)
    })?;

    let program = cell.borrow_dependent();
    let barrier = barrier_index(program).ok_or(Reject::BadCut)?;
    if is_first {
      // The text after the cut can start with a directive, which has to stay in front.
      if barrier == 0 && !is_last {
        return Err(Reject::BadCut);
      }
      if !is_esm && program.has_use_strict_directive() != cx.is_strict {
        return Err(Reject::Unsupported);
      }
    } else if program.body[..barrier].iter().any(|it| it.as_module_declaration().is_some()) {
      // The first segment has the imports and the tail has the exports.
      return Err(Reject::Unsupported);
    }
    if !is_last
      && let Some(last) = barrier.checked_sub(1)
      && !is_terminated(&program.body[last], program.source_text)
    {
      return Err(Reject::BadCut);
    }

    let scoping = SemanticBuilder::new().build(program).semantic.into_scoping();
    // The names could be written with escapes.
    let markers = [(BARRIER, 1), (KEEP, if is_first { 1 } else { 3 })];
    let has_only_markers = markers.iter().all(|&(name, count)| {
      scoping.root_unresolved_references().get(name).is_some_and(|it| it.len() == count)
    });
    if !has_only_markers {
      return Err(Reject::Unsupported);
    }
    Ok(Self {
      range,
      cell,
      scoping,
      start_lines: u32::from(!strict.is_empty()) + if is_first { 0 } else { 2 },
      start_len: strict.len() + start.len(),
      is_line_added,
    })
  }

  /// The statements of the tail and the markers before it. Empty if the segment has no tail.
  pub fn tail(&self) -> &[Statement<'_>] {
    let program = self.cell.borrow_dependent();
    let start = if self.range.start == 0 { barrier_index(program) } else { None };
    &program.body[start.unwrap_or(program.body.len())..]
  }

  /// The names of the top-level bindings that the tail exports.
  pub fn exports(&self) -> impl Iterator<Item = &str> {
    let specifiers = self.tail().iter().flat_map(|statement| match statement {
      Statement::ExportNamedDeclaration(export) => export.specifiers.as_slice(),
      _ => &[],
    });
    specifiers.filter_map(|specifier| match &specifier.local {
      ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
      _ => None,
    })
  }

  /// Whether the tail declares this top-level binding.
  pub fn is_declared_in_tail(&self, name: &str) -> bool {
    let Some(tail) = self.tail().first().map(|statement| statement.span().start) else {
      return false;
    };
    self.scoping.get_root_binding(name.into()).is_some_and(|symbol| {
      let declarations = self.scoping.symbol_redeclarations(symbol).iter().map(|it| it.span);
      declarations.chain([self.scoping.symbol_span(symbol)]).any(|span| span.start > tail)
    })
  }

  /// The names of the top-level variables that are declared without destructuring.
  pub fn plain_variables(&self) -> impl Iterator<Item = &str> {
    let declarators =
      self.cell.borrow_dependent().body.iter().flat_map(|statement| match statement {
        Statement::VariableDeclaration(it) if !it.kind.is_using() => it.declarations.as_slice(),
        _ => &[],
      });
    declarators.filter_map(|declarator| match &declarator.id {
      BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
      _ => None,
    })
  }

  /// The segment's own statements.
  fn statements(&self) -> &[Statement<'_>] {
    let program = self.cell.borrow_dependent();
    // There are two markers at the start.
    let start = if self.range.start == 0 { 0 } else { 2 };
    &program.body[start..barrier_index(program).unwrap_or(start)]
  }

  /// The references to a top-level binding of this or another segment.
  fn references(&self, name: &str) -> &[ReferenceId] {
    match self.scoping.get_root_binding(name.into()) {
      Some(symbol) => self.scoping.get_resolved_reference_ids(symbol),
      None => self.scoping.root_unresolved_references().get(name).map_or(&[], |ids| ids.as_slice()),
    }
  }

  /// Takes the comments that make coverage tools ignore the file, with their text. They are
  /// printed at the start of the output, so they have to be in the first segment.
  pub fn take_file_comments(&mut self) -> Vec<(Comment, String)> {
    if !self.cell.borrow_dependent().comments.iter().any(is_file_comment) {
      return vec![];
    }
    self.cell.with_dependent_mut(|_, program| {
      let mut taken = vec![];
      program.comments.retain(|comment| {
        let is_taken = is_file_comment(comment);
        if is_taken {
          let text = comment.span.source_text(program.source_text);
          taken.push((comment.clone(), text.to_string()));
        }
        !is_taken
      });
      taken
    })
  }

  pub fn add_file_comments(&mut self, comments: &[(Comment, String)]) {
    if comments.is_empty() {
      return;
    }
    self.cell.with_dependent_mut(|allocator, program| {
      // Comments refer to the source text, so the text of the added ones goes to its end.
      let mut text = program.source_text.to_string();
      for (comment, comment_text) in comments {
        let mut comment = comment.clone();
        #[expect(clippy::cast_possible_truncation, reason = "sources are shorter than 4 GiB")]
        let start = text.len() as u32;
        text.push_str(comment_text);
        #[expect(clippy::cast_possible_truncation, reason = "sources are shorter than 4 GiB")]
        let end = text.len() as u32;
        comment.span = oxc::span::Span::new(start, end);
        program.comments.push(comment);
      }
      program.source_text = allocator.alloc_str(&text);
    });
  }
}

fn is_file_comment(comment: &Comment) -> bool {
  comment.content == CommentContent::CoverageIgnoreFile
}

/// The minifier moves the value of a variable that is read once into the statement after its
/// declaration. If that statement also declares such a variable, its value moves on, and so on.
/// When a cut is in between those statements, this returns the position after the last one.
pub fn find_split_chain(segments: &[Segment], cut: usize, source: &str) -> Option<usize> {
  let is_function = |it: &Statement<'_>| matches!(it, Statement::FunctionDeclaration(_));
  let is_skipped =
    |it: &Statement<'_>| is_function(it) || matches!(it, Statement::VariableDeclaration(_));

  let (before, after) = segments.split_at(cut + 1);
  let (segment, last) = before.iter().rev().find_map(|segment| {
    Some((segment, segment.statements().iter().rev().find(|&statement| !is_function(statement))?))
  })?;
  let mut variable = last_variable(last).filter(|name| segment.references(name).is_empty())?;

  let mut end = None;
  'segments: for segment in after {
    let mut statements = segment.statements();
    loop {
      let index = match segment.references(variable) {
        [] => statements.len(),
        &[read] => {
          let read = segment.scoping.get_reference(read);
          if read.is_write() || read.scope_id() != segment.scoping.root_scope_id() {
            break 'segments;
          }
          // The parser numbers a node after its children, so this finds the statement with the
          // read.
          statements.partition_point(|statement| statement.node_id() < read.node_id())
        }
        _ => break 'segments,
      };
      if !statements[..index].iter().all(is_skipped) {
        break 'segments;
      }
      let Some(statement) = statements.get(index) else { continue 'segments };
      let statement_end = statement.span().end as usize - segment.start_len + segment.range.start;
      let line_end = memchr(b'\n', &source.as_bytes()[statement_end..]);
      if let Some(line_end) = line_end.map(|at| statement_end + at)
        && source[statement_end..line_end].trim().is_empty()
        && is_terminated(statement, segment.cell.borrow_dependent().source_text)
      {
        end = Some(line_end + 1);
      }
      let Some(name) = last_variable(statement) else { break 'segments };
      variable = name;
      statements = &statements[index + 1..];
    }
  }
  end
}

/// The name of the last variable if the minifier could move its value.
fn last_variable<'b>(statement: &'b Statement<'_>) -> Option<&'b str> {
  let Statement::VariableDeclaration(declaration) = statement else { return None };
  let declarator = declaration.declarations.last()?;
  let BindingPattern::BindingIdentifier(id) = &declarator.id else { return None };
  (declarator.init.is_some() && !declaration.kind.is_using()).then_some(id.name.as_str())
}

/// The call if the statement is a call of the marker function with this name.
pub fn marker<'b, 'a>(statement: &'b Statement<'a>, name: &str) -> Option<&'b CallExpression<'a>> {
  let Statement::ExpressionStatement(statement) = statement else { return None };
  let Expression::CallExpression(call) = &statement.expression else { return None };
  call.callee.get_identifier_reference().is_some_and(|id| id.name == name).then_some(&**call)
}

pub fn marker_mut<'b, 'a>(
  statement: &'b mut Statement<'a>,
  name: &str,
) -> Option<&'b mut CallExpression<'a>> {
  let Statement::ExpressionStatement(statement) = statement else { return None };
  let Expression::CallExpression(call) = &mut statement.expression else { return None };
  if call.callee.get_identifier_reference().is_some_and(|id| id.name == name) {
    Some(&mut **call)
  } else {
    None
  }
}

pub fn barrier_index(program: &Program<'_>) -> Option<usize> {
  program.body.iter().position(|statement| marker(statement, BARRIER).is_some())
}

/// Without the barrier, the comments at the end of the chunk would belong to the last statement
/// and disappear together with it. Legal comments never disappear.
fn move_last_comments(program: &mut Program<'_>) {
  let Some(barrier) = barrier_index(program).filter(|&barrier| barrier > 0) else { return };
  let last = program.body[barrier - 1].node_id();
  let barrier = program.body[barrier].node_id();
  for comment in &mut program.comments {
    if comment.node_id.get() == Some(barrier) && !comment.is_legal() {
      comment.node_id.set(Some(last));
      comment.placement = CommentPlacement::Trailing;
    }
  }
}

/// Whether the statement ends without the help of automatic semicolon insertion. Otherwise the
/// text after the cut could be a part of it, for example if it starts with `(`.
fn is_terminated(statement: &Statement<'_>, source: &str) -> bool {
  match statement {
    Statement::BlockStatement(_)
    | Statement::ClassDeclaration(_)
    | Statement::EmptyStatement(_)
    | Statement::FunctionDeclaration(_)
    | Statement::SwitchStatement(_)
    | Statement::TryStatement(_) => true,
    Statement::ForInStatement(statement) => is_terminated(&statement.body, source),
    Statement::ForOfStatement(statement) => is_terminated(&statement.body, source),
    Statement::ForStatement(statement) => is_terminated(&statement.body, source),
    Statement::IfStatement(statement) => {
      is_terminated(statement.alternate.as_ref().unwrap_or(&statement.consequent), source)
    }
    Statement::LabeledStatement(statement) => is_terminated(&statement.body, source),
    Statement::WhileStatement(statement) => is_terminated(&statement.body, source),
    Statement::WithStatement(statement) => is_terminated(&statement.body, source),
    _ => statement.span().source_text(source).ends_with(';'),
  }
}
