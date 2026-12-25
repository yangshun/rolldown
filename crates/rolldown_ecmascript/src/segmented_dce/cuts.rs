use std::ops::Range;

use memchr::{memchr, memchr_iter, memmem, memrchr};
use oxc::{
  allocator::Allocator,
  ast::ast::Statement,
  parser::Parser,
  span::{GetSpan, SourceType},
};

/// An `export` statement that starts further away from the end than this isn't looked for.
const MAX_TAIL: usize = 1 << 20;

/// The size of the segments in bytes.
#[derive(Clone, Copy)]
pub struct SegmentSize {
  /// Statements aren't cut, so most segments are a little larger or smaller than this.
  pub ideal: usize,
  /// If a segment has to be larger than this, the chunk isn't cut at all.
  pub max: usize,
}

/// Where the text of a chunk is cut into segments. A cut is always at the start of a line.
///
/// The final `export` statements and everything after them, the tail, is a part of the first
/// segment, because the minifier merges imports with exports.
pub struct Cuts {
  /// The starts of all segments but the first one.
  starts: Vec<usize>,
  tail: usize,
  max_size: usize,
}

impl Cuts {
  /// `None` if there is no way to cut the source into segments of the right size.
  ///
  /// This only looks at lines, so a cut can be in the middle of a template literal. Then the
  /// segments next to it don't parse, see `Cuts::remove`.
  pub fn find(source: &str, source_type: SourceType, size: SegmentSize) -> Option<Self> {
    let bytes = source.as_bytes();
    let tail = if source_type.is_module() { find_tail(source, source_type) } else { None };
    let tail = tail.unwrap_or(source.len());
    let count = tail / size.ideal.max(1);
    let mut starts = Vec::with_capacity(count);
    let mut from = 1;
    for i in 1..count {
      let ideal = tail / count * i;
      let limit = ideal + tail / count;
      from = from.max(ideal);
      if from >= limit {
        continue;
      }
      // Inside of a module, statements are more likely to depend on the statement before them.
      let middle = from.midpoint(limit);
      if let Some(cut) = find_module(bytes, from..middle)
        .or_else(|| find_declaration(bytes, from..limit))
        .or_else(|| find_module(bytes, middle..limit))
      {
        starts.push(cut);
        from = cut + 1;
      }
    }
    let this = Self { starts, tail, max_size: size.max };
    this.has_good_sizes().then_some(this)
  }

  /// Whether there are at least two segments, and none of them is too large.
  pub fn has_good_sizes(&self) -> bool {
    !self.starts.is_empty()
      && (0..self.segment_count()).all(|segment| self.range(segment).len() <= self.max_size)
  }

  pub fn segment_count(&self) -> usize {
    self.starts.len() + 1
  }

  /// The text of a segment. The first segment also has the tail.
  pub fn range(&self, segment: usize) -> Range<usize> {
    let start = if segment == 0 { 0 } else { self.starts[segment - 1] };
    start..self.starts.get(segment).copied().unwrap_or(self.tail)
  }

  pub fn tail(&self) -> usize {
    self.tail
  }

  /// Removes the cuts for which `is_removed` returns true. The cut `i` is between the segments
  /// `i` and `i + 1`.
  pub fn remove(&mut self, mut is_removed: impl FnMut(usize) -> bool) {
    let mut cut = 0;
    self.starts.retain(|_| {
      cut += 1;
      !is_removed(cut - 1)
    });
  }

  /// Moves cuts, given as sorted pairs of a cut and its new position. The cuts that a cut passes on
  /// its way are removed.
  pub fn move_to(&mut self, moves: &[(usize, usize)]) {
    let mut moves = moves.iter().peekable();
    let mut starts = Vec::with_capacity(self.starts.len());
    // Where the last cut goes if it was moved.
    let mut moved = 0;
    for (cut, &start) in self.starts.iter().enumerate() {
      let position = moves.next_if(|&&(moved_cut, _)| moved_cut == cut).map(|&(_, to)| to);
      if start > moved && moved > 0 {
        starts.push(moved);
        moved = 0;
      }
      match position {
        Some(position) => moved = moved.max(position),
        None if start >= moved => {
          starts.push(start);
          moved = 0;
        }
        None => {}
      }
    }
    if moved > 0 && moved < self.tail {
      starts.push(moved);
    }
    self.starts = starts;
  }
}

/// The start of the final `export` statements.
fn find_tail(source: &str, source_type: SourceType) -> Option<usize> {
  let mut from = source.len().saturating_sub(MAX_TAIL);
  while !source.is_char_boundary(from) {
    from += 1;
  }
  let mut tail = None;
  // For an entry that is a CommonJS module, Rolldown prints `export default` and then the names.
  for _ in 0..2 {
    let end = tail.unwrap_or(source.len());
    let Some(at) = memmem::rfind(&source.as_bytes()[from..end], b"\nexport ") else { break };
    let start = from + at + 1;
    // The text can also be in a template literal.
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, &source[start..], source_type).parse();
    let mut statements = ret.program.body.iter();
    let is_export = !ret.fatal_error
      && ret.diagnostics.is_empty()
      && matches!(
        statements.next(),
        Some(Statement::ExportNamedDeclaration(_) | Statement::ExportDefaultDeclaration(_))
      );
    let next = statements.next().map(|statement| start + statement.span().start as usize);
    if !is_export || tail.is_some() && next != tail {
      break;
    }
    tail = Some(start);
  }
  tail
}

fn line_at(bytes: &[u8], start: usize) -> &[u8] {
  let line = &bytes[start..];
  &line[..memchr(b'\n', line).unwrap_or(line.len())]
}

/// Whether the last statement before the position ends there, as far as its last character tells.
fn follows_statement(bytes: &[u8], position: usize) -> bool {
  let before = bytes[..position].trim_ascii_end();
  let line_start = memrchr(b'\n', before).map_or(0, |at| at + 1);
  // The statement after a comment owns it.
  let is_comment = before[line_start..].trim_ascii_start().starts_with(b"//");
  matches!(before.last(), Some(b';' | b'}')) && !is_comment
}

/// The first comment with the path of a module that starts in the range. Rolldown prints one
/// before every module, after an empty line.
fn find_module(bytes: &[u8], range: Range<usize>) -> Option<usize> {
  const START: &[u8] = b"\n\n// ";
  // The comment follows two line breaks.
  let from = range.start.saturating_sub(2);
  let to = bytes.len().min(range.end - 1 + START.len() - 2);
  memmem::find_iter(&bytes[from..to], START).map(|at| from + at + 2).find(|&at| {
    let path = &line_at(bytes, at)[3..];
    memchr(b' ', path).is_none() && memchr(b'.', path).is_some() && follows_statement(bytes, at)
  })
}

/// The first declaration in the range that is at the start of a line.
fn find_declaration(bytes: &[u8], range: Range<usize>) -> Option<usize> {
  const KEYWORDS: [&[u8]; 6] =
    [b"function ", b"var ", b"const ", b"let ", b"class ", b"async function "];
  let from = range.start.saturating_sub(1);
  memchr_iter(b'\n', &bytes[from..range.end]).map(|at| from + at + 1).find(|&at| {
    let line = &bytes[at..];
    KEYWORDS.iter().any(|keyword| line.starts_with(keyword)) && follows_statement(bytes, at)
  })
}
