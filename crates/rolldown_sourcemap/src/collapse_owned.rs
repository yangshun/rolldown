use std::borrow::Cow;

use oxc_sourcemap::Token;
use rolldown_utils::rayon::{ParallelIterator, ParallelSliceMut};

use rustc_hash::FxHashMap;

use crate::SourceMap;

/// Tokens traced per parallel task. Fixed rather than derived from the thread count, so a map is
/// split the same way on every machine.
const TOKENS_PER_TASK: usize = 16 * 1024;

/// Collapses `[origin_map, second_map]` while consuming both maps by value, so `origin_map`'s
/// `sources` and `source_contents` and the surviving `names` of either map are moved, not cloned.
/// Unreferenced and overridden names are pruned, and surviving names are deduplicated in
/// first-reference order.
///
/// This runs once per minified chunk, on a map that covers the whole chunk. `second_map`'s token
/// buffer is rewritten in place, one range of tokens per task: a traced map never has more tokens
/// than the map it traces. The result equals `collapse_sourcemaps(&[&origin_map, &second_map])`.
///
/// See internal-docs/sourcemap-chain/implementation.md ("Large chunks").
pub fn collapse_two_sourcemaps_owned(origin_map: SourceMap, second_map: SourceMap) -> SourceMap {
  let mut origin = origin_map.into_parts();
  let mut second = second_map.into_parts();
  let mut tokens = std::mem::take(&mut second.tokens).into_vec();

  #[expect(clippy::cast_possible_truncation)]
  let tracer = Tracer {
    origin: &origin.tokens,
    origin_names: origin.names.len() as u32,
    second_names: second.names.len() as u32,
  };
  let ranges = if tokens.len() <= TOKENS_PER_TASK {
    vec![tracer.trace_range(&mut tokens)]
  } else {
    tokens
      .par_chunks_mut(TOKENS_PER_TASK)
      .map(|range| tracer.trace_range(range))
      .collect::<Vec<_>>()
  };
  let len = join_ranges(&mut tokens, &ranges);
  tokens.truncate(len);

  let kept_raw_ids = intern_names(&mut tokens, &ranges, &origin.names, &second.names);
  let origin_name_count = origin.names.len();
  let names = kept_raw_ids
    .into_iter()
    .map(|raw_id| {
      // Each kept id is distinct, so every name is moved out at most once.
      let raw_idx = raw_id as usize;
      std::mem::take(match raw_idx.checked_sub(origin_name_count) {
        None => &mut origin.names[raw_idx],
        Some(idx) => &mut second.names[idx],
      })
    })
    .collect();

  SourceMap::new(
    None,
    names,
    None,
    origin.sources,
    origin.source_contents,
    tokens.into_boxed_slice(),
    None,
  )
}

/// Gives equal names one id, in the order the tokens first reference them, and renumbers `tokens`.
/// Returns the raw id of each kept name.
fn intern_names(
  tokens: &mut [Token],
  ranges: &[TracedRange],
  origin_names: &[Cow<'static, str>],
  second_names: &[Cow<'static, str>],
) -> Vec<u32> {
  const UNSEEN: u32 = u32::MAX;
  let mut kept_raw_ids = Vec::new();
  if ranges.iter().all(|range| range.name_ids.is_empty()) {
    return kept_raw_ids;
  }
  let mut raw_to_new = vec![UNSEEN; origin_names.len() + second_names.len()];
  let mut id_by_name = FxHashMap::<&str, u32>::default();
  for &raw_id in ranges.iter().flat_map(|range| &range.name_ids) {
    let raw_idx = raw_id as usize;
    if raw_to_new[raw_idx] == UNSEEN {
      let name = match raw_idx.checked_sub(origin_names.len()) {
        None => &origin_names[raw_idx],
        Some(idx) => &second_names[idx],
      };
      raw_to_new[raw_idx] = *id_by_name.entry(name).or_insert_with(|| {
        kept_raw_ids.push(raw_id);
        #[expect(clippy::cast_possible_truncation)]
        let id = (kept_raw_ids.len() - 1) as u32;
        id
      });
    }
  }
  renumber_names(tokens, &raw_to_new);
  kept_raw_ids
}

/// Replaces the raw name ids of `tokens` with their interned ids.
fn renumber_names(tokens: &mut [Token], raw_to_new: &[u32]) {
  let renumber = |tokens: &mut [Token]| {
    for token in tokens {
      if let Some(raw_id) = token.get_name_id() {
        *token = Token::new(
          token.get_dst_line(),
          token.get_dst_col(),
          token.get_src_line(),
          token.get_src_col(),
          token.get_source_id(),
          Some(raw_to_new[raw_id as usize]),
        );
      }
    }
  };
  if tokens.len() <= TOKENS_PER_TASK {
    renumber(tokens);
  } else {
    tokens.par_chunks_mut(TOKENS_PER_TASK).for_each(renumber);
  }
}

/// Where the unmapped segments of a line go. A token that traces to no source ends the mapped
/// range before it. Without a mapped range before it on its line, it is kept only once the line
/// gets a mapping: approximate lookups clamp positions before the first segment, so dropping it
/// would extend the first mapping backwards in another composition. Further misses add nothing.
///
/// `remap_tokens_with_unmapped` applies the same rules to borrowed chains.
#[derive(Clone, Copy, Default)]
struct LineState {
  dst_line: u32,
  has_mapping: bool,
  is_mapped: bool,
  leading_unmapped: Option<Token>,
}

impl LineState {
  /// The state right after a mapped token, whatever came before it.
  fn after_mapped(token: Token) -> Self {
    Self {
      dst_line: token.get_dst_line(),
      has_mapping: true,
      is_mapped: true,
      leading_unmapped: None,
    }
  }

  fn enter_line(&mut self, dst_line: u32) {
    if self.dst_line != dst_line {
      *self = Self { dst_line, ..Self::default() };
    }
  }

  /// Returns the token to emit for a miss, if any.
  fn miss(&mut self, unmapped: Token) -> Option<Token> {
    self.enter_line(unmapped.get_dst_line());
    if self.is_mapped {
      self.is_mapped = false;
      return Some(unmapped);
    }
    if !self.has_mapping && self.leading_unmapped.is_none() {
      self.leading_unmapped = Some(unmapped);
    }
    None
  }

  /// Returns the leading unmapped token to emit before `mapped`, if any.
  fn hit(&mut self, mapped: Token) -> Option<Token> {
    self.enter_line(mapped.get_dst_line());
    let leading = self.leading_unmapped.take();
    self.has_mapping = true;
    self.is_mapped = true;
    leading
  }
}

/// A range of tokens after tracing. What its misses before the first hit emit depends on the
/// range before it, so `join_ranges` handles those. From the first hit on, the output is known.
struct TracedRange {
  input_len: usize,
  /// The first miss before the first hit, and the first such miss on the last line that has one.
  /// The others emit nothing in any state.
  leading_misses: [Option<Token>; 2],
  /// The tokens from the first hit on, at the start of the range. 0 without a hit.
  len: usize,
  /// The state after the last token, when the range has a hit.
  end: LineState,
  /// The raw ids of the names in the traced tokens, in order, with repeats.
  name_ids: Vec<u32>,
}

struct Tracer<'a> {
  origin: &'a [Token],
  origin_names: u32,
  second_names: u32,
}

impl Tracer<'_> {
  /// Traces `tokens` and writes the result to the start of `tokens`, with raw name ids: names of
  /// the second map come after the names of the origin map.
  fn trace_range(&self, tokens: &mut [Token]) -> TracedRange {
    let mut cursor = Cursor { tokens: self.origin, index: 0 };
    let mut name_ids = Vec::new();
    let mut leading_misses = [None::<Token>; 2];
    let mut len = 0;
    let mut state = LineState::default();

    for read in 0..tokens.len() {
      let token = tokens[read];
      if let Some(traced) = self.trace(token, &mut cursor) {
        if let Some(raw_id) = traced.get_name_id()
          && name_ids.last() != Some(&raw_id)
        {
          name_ids.push(raw_id);
        }
        // Nothing is pending at the first hit: `state` starts with it.
        if len == 0 {
          state = LineState::after_mapped(traced);
        } else if let Some(leading) = state.hit(traced) {
          tokens[len] = leading;
          len += 1;
        }
        tokens[len] = traced;
        len += 1;
        continue;
      }
      let unmapped = Token::unmapped(token.get_dst_line(), token.get_dst_col());
      if len > 0 {
        if let Some(unmapped) = state.miss(unmapped) {
          tokens[len] = unmapped;
          len += 1;
        }
      } else if leading_misses[0].is_none() {
        leading_misses[0] = Some(unmapped);
      } else if leading_misses[1]
        .or(leading_misses[0])
        .is_some_and(|miss| miss.get_dst_line() != unmapped.get_dst_line())
      {
        leading_misses[1] = Some(unmapped);
      }
    }
    TracedRange { input_len: tokens.len(), leading_misses, len, end: state, name_ids }
  }

  #[inline]
  fn trace(&self, token: Token, cursor: &mut Cursor<'_>) -> Option<Token> {
    token.get_source_id()?;
    let original = cursor.lookup_approx(token.get_src_line(), token.get_src_col())?;
    let source_id = original.get_source_id()?;
    // An id past the end of its own map's names must not name something in the other map.
    let name_id = original.get_name_id().filter(|&id| id < self.origin_names).or_else(|| {
      token.get_name_id().filter(|&id| id < self.second_names).map(|id| id + self.origin_names)
    });
    Some(Token::new(
      token.get_dst_line(),
      token.get_dst_col(),
      original.get_src_line(),
      original.get_src_col(),
      Some(source_id),
      name_id,
    ))
  }
}

/// Moves the traced ranges together and adds the tokens that depend on the range before. Returns
/// the number of tokens in the result.
fn join_ranges(tokens: &mut [Token], ranges: &[TracedRange]) -> usize {
  let mut state = LineState::default();
  let mut start = 0;
  let mut len = 0;
  for range in ranges {
    let mut leading = [None; 3];
    for (slot, miss) in leading.iter_mut().zip(range.leading_misses) {
      *slot = miss.and_then(|miss| state.miss(miss));
    }
    if range.len > 0 {
      leading[2] = state.hit(tokens[start]);
      state = range.end;
    }
    // Every token added here stands for a token that was read before `start + range.len`, so
    // there is room for it. Move the range first: the added tokens may overwrite its start.
    let added = leading.iter().flatten().count();
    if start != len + added {
      tokens.copy_within(start..start + range.len, len + added);
    }
    for token in leading.into_iter().flatten() {
      tokens[len] = token;
      len += 1;
    }
    len += range.len;
    start += range.input_len;
  }
  len
}

/// Tokens a lookup scans one by one before it gallops.
const FORWARD_SCAN: usize = 8;

/// Looks up generated positions in tokens sorted by generated position. Lookups while tracing
/// mostly move forward by a few tokens, so each search starts from the previous result. It needs
/// no per-line table, which would take a pass over the whole map before the first task starts.
struct Cursor<'a> {
  tokens: &'a [Token],
  /// The first token at or after the previous position.
  index: usize,
}

impl Cursor<'_> {
  /// Returns the first token at the position if there is one, else the last token before it on
  /// the line, else the first token of the line. This matches
  /// `oxc_sourcemap::SourceMap::lookup_token_approx`.
  #[inline]
  fn lookup_approx(&mut self, line: u32, col: u32) -> Option<Token> {
    let target = (line, col);
    let next = self.first_at_or_after(target);
    self.index = next;
    let after = self.tokens.get(next).copied();
    if after.is_some_and(|token| position(token) == target) {
      return after;
    }
    let before = next.checked_sub(1).map(|index| self.tokens[index]);
    before
      .filter(|token| token.get_dst_line() == line)
      .or_else(|| after.filter(|token| token.get_dst_line() == line))
  }

  #[inline]
  fn first_at_or_after(&self, target: (u32, u32)) -> usize {
    let tokens = self.tokens;
    let mut low = self.index;
    if low > 0 && position(tokens[low - 1]) >= target {
      return self.first_at_or_after_backwards(target);
    }
    let scan_end = tokens.len().min(low + FORWARD_SCAN);
    while low < scan_end {
      if position(tokens[low]) >= target {
        return low;
      }
      low += 1;
    }
    let mut step = FORWARD_SCAN;
    while low < tokens.len() {
      let probe = (low + step).min(tokens.len() - 1);
      if position(tokens[probe]) >= target {
        return low + tokens[low..probe].partition_point(|&token| position(token) < target);
      }
      low = probe + 1;
      step *= 2;
    }
    low
  }

  /// The search when `tokens[index - 1]` is at or after `target`.
  fn first_at_or_after_backwards(&self, target: (u32, u32)) -> usize {
    let mut high = self.index - 1;
    let mut step = 1;
    while high > 0 {
      let probe = high.saturating_sub(step);
      if position(self.tokens[probe]) < target {
        return probe
          + 1
          + self.tokens[probe + 1..high].partition_point(|&token| position(token) < target);
      }
      high = probe;
      step *= 2;
    }
    high
  }
}

#[inline]
fn position(token: Token) -> (u32, u32) {
  (token.get_dst_line(), token.get_dst_col())
}

#[cfg(test)]
mod tests {
  use std::borrow::Cow;

  use oxc_sourcemap::Token;

  use super::{Cursor, TOKENS_PER_TASK, collapse_two_sourcemaps_owned};
  use crate::{SourceMap, collapse_sourcemaps};

  struct Random(u32);

  impl Random {
    fn below(&mut self, bound: u32) -> u32 {
      self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
      (self.0 >> 8) % bound
    }
  }

  fn map(tokens: Vec<Token>, names: &[&'static str]) -> SourceMap {
    SourceMap::new(
      None,
      names.iter().copied().map(Cow::Borrowed).collect(),
      None,
      vec![Some("a.js".into()), Some("b.js".into())],
      vec![Some("a".into()), None],
      tokens.into_boxed_slice(),
      None,
    )
  }

  /// Sorted tokens; one in `miss_rate` is unmapped, and lines hold `line_len` tokens on average.
  fn random_tokens(
    random: &mut Random,
    count: usize,
    line_len: u32,
    miss_rate: u32,
    src_lines: u32,
  ) -> Vec<Token> {
    let (mut line, mut col) = (0, 0);
    (0..count)
      .map(|index| {
        if random.below(line_len) == 0 {
          line += 1 + random.below(2);
          col = 0;
        }
        col += random.below(4);
        if random.below(miss_rate) == 0 {
          return Token::unmapped(line, col);
        }
        #[expect(clippy::cast_possible_truncation)]
        let near = (index as u64 * u64::from(src_lines) / count as u64) as u32;
        // Ids 4 and 5 are out of range.
        let name = (random.below(4) == 0).then(|| random.below(6));
        let src_line = if random.below(50) == 0 { random.below(src_lines) } else { near };
        Token::new(line, col, src_line, random.below(40), Some(random.below(2)), name)
      })
      .collect()
  }

  #[test]
  fn owned_collapse_matches_borrowed_collapse() {
    let mut random = Random(7);
    for (count, line_len, miss_rate) in [
      (0, 4, 4),
      (1, 4, 2),
      (300, 6, 3),
      (300, 1_000_000, 2),
      (3 * TOKENS_PER_TASK + 11, 9, 5),
      (3 * TOKENS_PER_TASK, 1_000_000, 2),
      (2 * TOKENS_PER_TASK + 1, 1_000_000, 1_000_000),
      // Whole tasks without a mapped token.
      (3 * TOKENS_PER_TASK, 20_000, 1),
    ] {
      for origin_miss_rate in [2, 1_000_000] {
        let origin = random_tokens(&mut random, count, 8, origin_miss_rate, 500);
        let origin_lines = origin.last().map_or(1, |token| token.get_dst_line() + 2);
        let second = random_tokens(&mut random, count, line_len, miss_rate, origin_lines);
        // "b" is in both maps, and "a" twice in one.
        for (origin_names, second_names) in [
          (&["a", "b", "a", "c"][..], &["d", "b", "e", "d"][..]),
          (&[][..], &["d", "b", "e", "d"][..]),
          (&["a", "b", "a", "c"][..], &[][..]),
          (&[][..], &[][..]),
        ] {
          let origin = map(origin.clone(), origin_names);
          let second = map(second.clone(), second_names);
          let expected = collapse_sourcemaps(&[&origin, &second]);
          let actual = collapse_two_sourcemaps_owned(origin, second);
          assert!(actual.get_tokens().eq(expected.get_tokens()));
          assert!(actual.get_names().eq(expected.get_names()));
          assert_eq!(actual.to_json_string(), expected.to_json_string());
        }
      }
    }
  }

  #[test]
  fn cursor_matches_approximate_lookup() {
    let mut random = Random(3);
    let map = map(random_tokens(&mut random, 2_000, 30, 5, 100), &[]);
    let tokens = map.get_tokens().collect::<Vec<_>>();
    let table = map.generate_lookup_table();
    let mut cursor = Cursor { tokens: &tokens, index: 0 };
    let last_line = tokens.last().unwrap().get_dst_line();
    let (mut line, mut col) = (0, 0);
    for _ in 0..20_000 {
      if random.below(5) == 0 {
        (line, col) = (random.below(last_line + 3), random.below(80));
      } else {
        col += random.below(6);
      }
      assert_eq!(
        cursor.lookup_approx(line, col),
        map.lookup_token_approx(&table, line, col),
        "query ({line}, {col})"
      );
    }
    assert_eq!(Cursor { tokens: &[], index: 0 }.lookup_approx(0, 0), None);
  }
}
