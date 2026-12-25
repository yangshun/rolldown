//! Puts the printed segments together again.

use std::borrow::Cow;

use memchr::memchr3_iter;
use oxc_sourcemap::{SourceMap, Token};
use rustc_hash::FxHashMap;

use super::{facts::Fact, live::UseGraph, segment::END_LINES};

pub struct SegmentOutput {
  pub code: String,
  /// The code that goes to the end of the chunk: the tail, if this is the first segment, and legal
  /// comments from code that is gone.
  pub tail: String,
  pub map: Option<SegmentMap>,
  pub graph: UseGraph,
  /// What the declarations say about the shared bindings after the dead code is gone.
  pub facts: Vec<(u32, Fact)>,
}

/// The mappings of a segment. The lines are those of the segment's program and its output.
pub struct SegmentMap {
  tokens: Box<[Token]>,
  names: Vec<Cow<'static, str>>,
  /// The lines of the program before the text of the segment.
  start_lines: u32,
  /// The lines of the segment's text in the chunk.
  source_lines: u32,
  is_line_added: bool,
  /// The lines of the segment's output. The barrier is in the line after them.
  code_lines: u32,
  /// The columns before the barrier. A block comment can be printed in front of it.
  code_columns: u32,
}

impl SegmentMap {
  pub fn new(
    map: SourceMap<'_>,
    source: &str,
    code: &str,
    start_lines: u32,
    is_line_added: bool,
  ) -> Self {
    let parts = map.into_parts();
    let (code_lines, code_columns) = end_position(code);
    Self {
      tokens: parts.tokens,
      names: parts.names.into_iter().map(|name| Cow::Owned(name.into_owned())).collect(),
      start_lines,
      source_lines: end_position(source).0,
      is_line_added,
      code_lines,
      code_columns,
    }
  }
}

/// Joins the code and the mappings. Like for the map of a whole chunk, a mapping's position in
/// the source is a position in the text of the chunk before dead code elimination.
pub fn join(segments: &[SegmentOutput]) -> (String, Option<SourceMap<'static>>) {
  let parts = || {
    let code = segments.iter().map(|segment| segment.code.as_str());
    code.chain(segments.iter().map(|segment| segment.tail.as_str()))
  };
  let mut code = String::with_capacity(parts().map(str::len).sum());
  code.extend(parts());

  let maps: Option<Vec<&SegmentMap>> =
    segments.iter().map(|segment| segment.map.as_ref()).collect();
  let map = maps.map(|maps| {
    let tail_lines = segments.iter().map(|segment| end_position(&segment.tail).0).sum();
    join_maps(&maps, tail_lines)
  });
  (code, map)
}

fn join_maps(maps: &[&SegmentMap], tail_lines: u32) -> SourceMap<'static> {
  let mut joiner = MapJoiner {
    tokens: Vec::with_capacity(maps.iter().map(|map| map.tokens.len()).sum()),
    ..MapJoiner::default()
  };
  // The first segment has the source and the code of the tail after the markers. A statement can
  // move from one part to the other, when an import is merged with an export.
  let first = maps[0];
  let tail_source_line = first.source_lines + u32::from(first.is_line_added) + END_LINES;
  let tail_code_line = first.code_lines + 1;
  let chunk_tail_source_line: u32 = maps.iter().map(|map| map.source_lines).sum();
  let first_source_line = |token: &Token| {
    let line = token.get_src_line();
    if line < tail_source_line { line } else { line - tail_source_line + chunk_tail_source_line }
  };

  let mut source_line = 0;
  for (index, map) in maps.iter().enumerate() {
    let tokens = map.tokens.iter().take_while(|token| token.get_dst_line() < map.code_lines);
    joiner.add(tokens, &map.names, 0, |token| {
      if index == 0 {
        first_source_line(token)
      } else {
        token.get_src_line() - map.start_lines + source_line
      }
    });
    source_line += map.source_lines;
    joiner.move_by(map.code_lines, map.code_columns);
  }

  let marker_lines = tail_source_line - END_LINES..tail_source_line;
  let tokens = first.tokens.iter().filter(|token| {
    // Lines without a mapping were mapped to the barrier.
    token.get_dst_line() >= tail_code_line && !marker_lines.contains(&token.get_src_line())
  });
  joiner.add(tokens, &first.names, tail_code_line, first_source_line);
  joiner.cover_lines(joiner.line + tail_lines);

  SourceMap::new(None, joiner.names, None, vec![], vec![], joiner.tokens.into_boxed_slice(), None)
}

#[derive(Default)]
struct MapJoiner {
  /// Where the output of the next segment starts.
  line: u32,
  column: u32,
  tokens: Vec<Token>,
  names: Vec<Cow<'static, str>>,
  name_ids: FxHashMap<String, u32>,
}

impl MapJoiner {
  /// Adds the mappings of the next output, which starts in the given line of its map.
  fn add<'t>(
    &mut self,
    tokens: impl Iterator<Item = &'t Token>,
    names: &[Cow<'static, str>],
    start_line: u32,
    source_line: impl Fn(&Token) -> u32,
  ) {
    let mut is_start = true;
    for token in tokens {
      let line = token.get_dst_line() - start_line;
      let column = token.get_dst_col() + if line == 0 { self.column } else { 0 };
      if is_start {
        is_start = false;
        self.cover_lines(self.line + line);
      }
      let name = token.get_name_id().map(|id| self.name_id(&names[id as usize]));
      self.tokens.push(Token::new(
        self.line + line,
        column,
        source_line(token),
        token.get_src_col(),
        token.get_source_id(),
        name,
      ));
    }
  }

  fn move_by(&mut self, lines: u32, columns: u32) {
    self.line += lines;
    self.column = columns + if lines == 0 { self.column } else { 0 };
  }

  /// Oxc's code generator gives a line without a mapping the position of the last mapping before
  /// it. It can't do that for the lines at the start of a segment.
  fn cover_lines(&mut self, end: u32) {
    let Some(&last) = self.tokens.last() else { return };
    for line in last.get_dst_line() + 1..end {
      let (source_line, source_column) = (last.get_src_line(), last.get_src_col());
      self.tokens.push(Token::new(line, 0, source_line, source_column, last.get_source_id(), None));
    }
  }

  fn name_id(&mut self, name: &str) -> u32 {
    if let Some(&id) = self.name_ids.get(name) {
      return id;
    }
    #[expect(clippy::cast_possible_truncation, reason = "there are fewer names than mappings")]
    let id = self.names.len() as u32;
    self.names.push(Cow::Owned(name.to_string()));
    self.name_ids.insert(name.to_string(), id);
    id
  }
}

/// The line and the column after the text, counted like oxc's code generator does for mappings.
fn end_position(text: &str) -> (u32, u32) {
  let bytes = text.as_bytes();
  let mut line = 0;
  let mut line_start = 0;
  // The line and the paragraph separator start with 0xE2.
  for at in memchr3_iter(b'\n', b'\r', 0xE2, bytes) {
    let len = match bytes[at] {
      b'\n' => 1,
      b'\r' if bytes.get(at + 1) != Some(&b'\n') => 1,
      0xE2 if matches!(bytes.get(at + 1..at + 3), Some([0x80, 0xA8 | 0xA9])) => 3,
      _ => continue,
    };
    line += 1;
    line_start = at + len;
  }
  #[expect(clippy::cast_possible_truncation, reason = "mappings only have columns up to u32")]
  let column = text[line_start..].encode_utf16().count() as u32;
  (line, column)
}
