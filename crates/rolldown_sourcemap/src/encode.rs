use std::{borrow::Cow, ops::Range};

use oxc_sourcemap::{SourceMap, SourceMapParts, Token, TokenChunk};
use rolldown_utils::rayon::{
  IntoParallelIterator, IntoParallelRefIterator, ParallelIterator, current_num_threads,
};

use crate::parallel::concat_strings;

/// Tokens encoded per parallel task.
const TOKENS_PER_TASK: usize = 16 * 1024;
/// Bytes of `sourcesContent` escaped per parallel task. A longer source is one task.
const CONTENT_BYTES_PER_TASK: usize = 256 * 1024;

const CONTENTS_START: &str = "\"sourcesContent\":[";
const MAPPINGS_START: &str = "\"mappings\":\"";

/// Returns the same string as `map.to_json_string()`.
///
/// The map of a large chunk holds megabytes of `sourcesContent` and millions of mappings, and is
/// often the only large map of the build. So both are encoded in ranges on the rayon pool. Each
/// range is encoded as a small map of its own, so oxc stays the only encoder.
///
/// See internal-docs/sourcemap-chain/implementation.md ("Large chunks").
pub fn sourcemap_to_json_string(map: &SourceMap<'_>) -> String {
  let token_count = map.get_tokens().len();
  let content_bytes = map.get_source_contents().flatten().map(str::len).sum::<usize>();
  if (token_count <= TOKENS_PER_TASK && content_bytes <= CONTENT_BYTES_PER_TASK)
    || current_num_threads() == 1
    || map.get_encoded_scopes().is_some()
    || map.get_encoded_ranges().is_some()
  {
    return map.to_json_string();
  }

  // The rest of the map, with one empty source content and no mappings.
  let has_contents = map.get_source_contents().any(|content| content.is_some());
  let frame = SourceMap::from_parts(SourceMapParts {
    file: map.get_file().map(Cow::Borrowed),
    names: map.get_names().map(Cow::Borrowed).collect(),
    source_root: map.get_source_root().map(Cow::Borrowed),
    sources: map.get_sources().map(|source| source.map(Cow::Borrowed)).collect(),
    source_contents: if has_contents { vec![Some(Cow::Borrowed(""))] } else { vec![] },
    ignore_list: map.get_ignore_list().map(<[u32]>::to_vec),
    debug_id: map.get_debug_id().map(Cow::Borrowed),
    ..SourceMapParts::default()
  })
  .to_json_string();
  // Neither key can be part of a string, where its quotes would be escaped.
  let (head, tail) = split_after(&frame, MAPPINGS_START);
  let (head, between) = if has_contents {
    let (head, rest) = split_after(head, CONTENTS_START);
    (head, rest.strip_prefix("\"\"").expect("the frame has one empty source content"))
  } else {
    (head, "")
  };

  let mut tasks = Vec::new();
  if has_contents {
    tasks.extend(split_contents(map).into_iter().map(Task::Contents));
  }
  let content_tasks = tasks.len();
  tasks.extend(split_mappings(map));
  let fragments = tasks.into_par_iter().map(|task| task.encode(map)).collect::<Vec<_>>();

  let (contents, mappings) = fragments.split_at(content_tasks);
  let parts = std::iter::once(head)
    .chain(contents.iter().map(Fragment::as_str))
    .chain(std::iter::once(between))
    .chain(mappings.iter().map(Fragment::as_str))
    .chain(std::iter::once(tail))
    .collect::<Vec<_>>();
  concat_strings(&parts)
}

enum Task {
  Contents(Range<usize>),
  Mappings(MappingsRange),
}

impl Task {
  fn encode(self, map: &SourceMap<'_>) -> Fragment {
    match self {
      Self::Contents(range) => encode_contents(map, range),
      Self::Mappings(range) => encode_mappings(map, &range),
    }
  }
}

/// A part of the output: `json[range]`.
struct Fragment {
  json: String,
  range: Range<usize>,
}

impl Fragment {
  fn as_str(&self) -> &str {
    &self.json[self.range.clone()]
  }
}

fn split_after<'a>(json: &'a str, key: &str) -> (&'a str, &'a str) {
  let start = memchr::memmem::find(json.as_bytes(), key.as_bytes())
    .expect("an encoded sourcemap has every key it was given");
  json.split_at(start + key.len())
}

fn split_contents(map: &SourceMap<'_>) -> Vec<Range<usize>> {
  let mut ranges = Vec::new();
  let mut start = 0;
  let mut bytes = 0;
  for (index, content) in map.get_source_contents().enumerate() {
    bytes += content.map_or(0, str::len);
    if bytes >= CONTENT_BYTES_PER_TASK {
      ranges.push(start..index + 1);
      start = index + 1;
      bytes = 0;
    }
  }
  let count = map.get_source_contents().len();
  if start < count {
    ranges.push(start..count);
  }
  ranges
}

/// Encodes the items of `sourcesContent` in `range`, after a comma if there are items before them.
fn encode_contents(map: &SourceMap<'_>, range: Range<usize>) -> Fragment {
  // The leading item is an empty string. It keeps `sourcesContent` in the output when every item
  // of the range is `null`, and it is cut off below, with its comma for the first range.
  let mut source_contents = Vec::with_capacity(range.len() + 1);
  source_contents.push(Some(Cow::Borrowed("")));
  source_contents.extend(
    map
      .get_source_contents()
      .skip(range.start)
      .take(range.len())
      .map(|content| content.map(Cow::Borrowed)),
  );
  let json = SourceMap::from_parts(SourceMapParts { source_contents, ..SourceMapParts::default() })
    .to_json_string();
  let start =
    split_after(&json, CONTENTS_START).0.len() + "\"\"".len() + usize::from(range.start == 0);
  let end = json.len() - "],\"mappings\":\"\"}".len();
  Fragment { range: start..end, json }
}

/// Tokens to encode, and the last tokens before them with a source and with a name. Each field of a
/// mapping is relative to the last one before it.
struct MappingsRange {
  tokens: Range<usize>,
  source: Option<Token>,
  name: Option<Token>,
}

fn split_mappings(map: &SourceMap<'_>) -> Vec<Task> {
  let count = map.get_tokens().len();
  let has_names = map.get_names().len() > 0;
  let ranges = (0..count)
    .step_by(TOKENS_PER_TASK)
    .map(|start| start..count.min(start + TOKENS_PER_TASK))
    .collect::<Vec<_>>();
  // Most ranges end with a token that has a source, and have a name near the end.
  let last_tokens = ranges
    .par_iter()
    .map(|range| {
      let last = |has_field: fn(&Token) -> bool| {
        #[expect(clippy::cast_possible_truncation)]
        range.clone().rev().filter_map(|index| map.get_token(index as u32)).find(has_field)
      };
      let name = has_names
        .then(|| last(|token| token.get_source_id().is_some() && token.get_name_id().is_some()));
      (last(|token| token.get_source_id().is_some()), name.flatten())
    })
    .collect::<Vec<_>>();
  let (mut source, mut name) = (None, None);
  ranges
    .into_iter()
    .zip(last_tokens)
    .map(|(tokens, (last_source, last_name))| {
      let task = Task::Mappings(MappingsRange { tokens, source, name });
      source = last_source.or(source);
      name = last_name.or(name);
      task
    })
    .collect()
}

/// Encodes the mappings of a range, after a comma if the token before it is on the same line.
fn encode_mappings(map: &SourceMap<'_>, range: &MappingsRange) -> Fragment {
  let MappingsRange { tokens, source, name } = range;
  #[expect(clippy::cast_possible_truncation)]
  let before = tokens.start.checked_sub(1).and_then(|index| map.get_token(index as u32));
  let tokens = map.get_tokens().skip(tokens.start).take(tokens.len()).collect::<Box<[_]>>();
  let same_line = before
    .zip(tokens.first())
    .is_some_and(|(before, first)| before.get_dst_line() == first.get_dst_line());
  #[expect(clippy::cast_possible_truncation)]
  let chunk = TokenChunk::new(
    0,
    tokens.len() as u32,
    before.map_or(0, |token| token.get_dst_line()),
    before.map_or(0, |token| token.get_dst_col()),
    source.map_or(0, |token| token.get_src_line()),
    source.map_or(0, |token| token.get_src_col()),
    name.and_then(|token| token.get_name_id()).unwrap_or(0),
    source.and_then(|token| token.get_source_id()).unwrap_or(0),
  );
  let mut json = SourceMap::from_parts(SourceMapParts {
    tokens,
    token_chunks: Some(vec![chunk]),
    ..SourceMapParts::default()
  })
  .to_json_string();
  let mut start = split_after(&json, MAPPINGS_START).0.len();
  if same_line {
    // Turn the opening quote into the comma.
    start -= 1;
    json.replace_range(start..=start, ",");
  }
  let end = json.len() - "\"}".len();
  Fragment { range: start..end, json }
}

#[cfg(test)]
mod tests {
  use std::borrow::Cow;

  use oxc_sourcemap::{SourceMap, SourceMapParts, Token};

  use super::{CONTENT_BYTES_PER_TASK, TOKENS_PER_TASK, sourcemap_to_json_string};

  fn tokens(count: usize, line_len: usize, named: impl Fn(usize) -> bool) -> Box<[Token]> {
    #[expect(clippy::cast_possible_truncation)]
    (0..count)
      .map(|index| {
        let (line, col) = ((index / line_len) as u32, (index % line_len) as u32 * 3);
        if index % 7 == 6 {
          return Token::unmapped(line, col);
        }
        let index32 = index as u32;
        let name = named(index).then_some(index32 % 5);
        Token::new(line, col, index32 / 3, index32 * 37 % 90, Some(index32 / 1000 % 4), name)
      })
      .collect()
  }

  #[test]
  fn matches_the_serial_encoder() {
    let long = "a \"quoted\" line\n\u{2028}\tb\\".repeat(CONTENT_BYTES_PER_TASK / 16);
    let contents = [
      vec![],
      vec![None, None],
      vec![Some(long.as_str()), Some(""), None, Some(&long), None],
      vec![None, Some("short"), Some("\"sourcesContent\":[\"\"],\"mappings\":\"")],
    ];
    let token_lists = [
      tokens(0, 1, |_| false),
      tokens(10, 4, |_| true),
      tokens(3 * TOKENS_PER_TASK, usize::MAX, |index| index % 3 == 0),
      // Tasks start on a new line.
      tokens(3 * TOKENS_PER_TASK + 5, TOKENS_PER_TASK / 4, |_| false),
      // The last name is several tasks back.
      tokens(4 * TOKENS_PER_TASK, 11, |index| index == 9 || index == 4 * TOKENS_PER_TASK - 2),
      // A task without a source.
      vec![Token::unmapped(0, 0); 3 * TOKENS_PER_TASK].into_boxed_slice(),
    ];
    for source_contents in &contents {
      for tokens in &token_lists {
        for is_full in [false, true] {
          let map = SourceMap::from_parts(SourceMapParts {
            file: is_full.then(|| "\"mappings\":\"".into()),
            names: vec!["\"mappings\":\"".into(), "b".into(), "c".into(), "d".into(), "e".into()],
            source_root: is_full.then(|| "root".into()),
            sources: vec![Some("\"sourcesContent\":[\"\"".into()), None],
            source_contents: source_contents.iter().map(|c| c.map(Cow::Borrowed)).collect(),
            tokens: tokens.clone(),
            ignore_list: is_full.then(|| vec![0, 1]),
            debug_id: is_full.then(|| "id".into()),
            ..SourceMapParts::default()
          });
          assert_eq!(sourcemap_to_json_string(&map), map.to_json_string());
        }
      }
    }
  }
}
