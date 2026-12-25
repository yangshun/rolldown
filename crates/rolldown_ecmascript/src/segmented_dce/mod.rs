//! Removes the dead code of a large chunk on several threads.
//!
//! The minifier works on one program on one thread. So the text of the chunk is cut into
//! segments, and every segment is a program of its own. Before the minifier runs, each segment
//! gets to know how the others use its bindings and what the declarations of the bindings that it
//! uses are like.
//!
//! See internal-docs/chunk-dce/design.md for the reasons and internal-docs/chunk-dce/implementation.md
//! for how it works.

mod cuts;
mod facts;
mod link;
mod live;
mod output;
mod run;
mod segment;
#[cfg(test)]
mod tests;
mod uses;

pub use cuts::SegmentSize;

use std::ops::Range;

use oxc::{
  ast::ast::Comment,
  ast_visit::VisitJsMut,
  codegen::CodegenOptions,
  minifier::{CompressOptions, MinifierOptions},
  span::SourceType,
};
use oxc_sourcemap::SourceMap;
use rolldown_utils::share_work::share_work_map;

use self::{
  cuts::Cuts,
  facts::{Fact, FactContext, PureCalls, Target, constants, reference_targets},
  link::{Knowledge, Links},
  live::Liveness,
  output::{SegmentOutput, join},
  run::run,
  segment::{Reject, Segment, find_split_chain},
  uses::{ForeignUses, Use, Uses},
};

/// What is the same for all segments of a chunk.
struct Context<'s> {
  source: &'s str,
  source_type: SourceType,
  /// The chunk isn't a module and starts with `"use strict"`.
  is_strict: bool,
  compress: CompressOptions,
  codegen: &'s CodegenOptions,
  is_sourcemap_enabled: bool,
}

/// Does the same as `EcmaCompiler::dce_or_minify` with `MinifyMode::Dce`, but in segments. Returns
/// `None` if the source can't be split or isn't valid.
///
/// The result doesn't depend on the number of threads. The map only has names and mappings.
pub fn dce_in_segments(
  source: &str,
  source_type: SourceType,
  minify_options: &MinifierOptions,
  codegen: &CodegenOptions,
  is_sourcemap_enabled: bool,
  segment_size: SegmentSize,
) -> Option<(String, Option<SourceMap<'static>>)> {
  let compress = minify_options.compress.as_ref()?;
  // The top level of a script is visible to other scripts.
  if source_type.is_script()
    || minify_options.mangle.is_some()
    || minify_options.mangle_properties.is_some()
  {
    return None;
  }
  let mut cuts = Cuts::find(source, source_type, segment_size)?;
  let first = &source[cuts.range(0)];
  let cx = Context {
    source,
    source_type,
    is_strict: !source_type.is_module()
      && ["\"use strict\"", "'use strict'"]
        .iter()
        .any(|directive| first.starts_with(directive) || first.contains(&format!("\n{directive}"))),
    compress: CompressOptions {
      target: compress.target.clone(),
      treeshake: compress.treeshake.clone(),
      ..CompressOptions::dce()
    },
    codegen,
    is_sourcemap_enabled,
  };
  let segments = parse_segments(&cx, &mut cuts)?;
  let (chunk, jobs, file_comments) = Chunk::link(&cx, &cuts, segments)?;
  Some(join(&chunk.run(jobs, &file_comments)?))
}

fn parse_segments(cx: &Context<'_>, cuts: &mut Cuts) -> Option<Vec<Segment>> {
  // The whole text is parsed, and at most as much again. More isn't worth it.
  let mut budget = 2 * cx.source.len();
  let mut results = parse_missing(cx, cuts, vec![], &mut budget)?;

  // The first bad segment usually starts at the start of a statement, because the segment before it
  // isn't bad. So its end is in the middle of a statement, for example in a template literal. It is
  // joined with the segments after it, which doubles its size in every round.
  let mut joined = 0;
  loop {
    let is_bad: Vec<bool> = results.iter().map(|it| matches!(it, Err(Reject::BadCut))).collect();
    let Some(first) = is_bad.iter().position(|&is_bad| is_bad) else { break };
    if first + 1 == is_bad.len() {
      return None;
    }
    let count = joined.max(1);
    let mut end = 0;
    cuts.remove(|cut| {
      if is_bad[cut] && (cut == 0 || !is_bad[cut - 1]) {
        end = cut + count;
      }
      cut < end
    });
    joined += count;
    if !cuts.has_good_sizes() {
      return None;
    }
    results = parse_missing(cx, cuts, results.into_iter().flatten().collect(), &mut budget)?;
  }
  let segments: Vec<Segment> = results.into_iter().flatten().collect();

  let moves: Vec<(usize, usize)> = (0..segments.len() - 1)
    .filter_map(|cut| Some((cut, find_split_chain(&segments, cut, cx.source)?)))
    .collect();
  if moves.is_empty() {
    return Some(segments);
  }
  cuts.move_to(&moves);
  if !cuts.has_good_sizes() {
    return None;
  }
  let results = parse_missing(cx, cuts, segments, &mut { usize::MAX })?;
  results.into_iter().collect::<Result<_, _>>().ok()
}

/// Parses the segments that aren't in `parsed`. Returns `None` if one of them isn't supported, or
/// if they have more bytes than the budget.
fn parse_missing(
  cx: &Context<'_>,
  cuts: &Cuts,
  parsed: Vec<Segment>,
  budget: &mut usize,
) -> Option<Vec<Result<Segment, Reject>>> {
  let mut parsed = parsed.into_iter().peekable();
  let mut missing = 0;
  let segments: Vec<(usize, Option<Segment>)> = (0..cuts.segment_count())
    .map(|index| {
      let Range { start, end } = cuts.range(index);
      while parsed.next_if(|segment| segment.range.start < start).is_some() {}
      let segment = parsed.next_if(|segment| segment.range == (start..end));
      if segment.is_none() {
        missing += end - start;
      }
      (index, segment)
    })
    .collect();
  *budget = budget.checked_sub(missing)?;
  let results = share_work_map(segments, |(index, segment)| {
    segment.map_or_else(|| Segment::parse(cx, cuts, index), Ok)
  });
  let is_supported = !results.iter().any(|it| matches!(it, Err(Reject::Unsupported)));
  is_supported.then_some(results)
}

/// A segment that is ready for the minifier.
struct Job {
  index: usize,
  segment: Segment,
  foreign: ForeignUses,
  /// See `reference_targets`.
  targets: Vec<Target>,
}

/// Comments that were moved to the first segment, with their text.
type FileComments = Vec<(Comment, String)>;

/// A chunk whose segments are linked with each other.
struct Chunk<'s> {
  cx: &'s Context<'s>,
  cuts: &'s Cuts,
  links: Links,
}

impl<'s> Chunk<'s> {
  fn link(
    cx: &'s Context<'s>,
    cuts: &'s Cuts,
    segments: Vec<Segment>,
  ) -> Option<(Self, Vec<Job>, FileComments)> {
    let scopings: Vec<_> = segments.iter().map(|segment| &segment.scoping).collect();
    let mut links = Links::new(&scopings)?;
    for name in segments[0].exports() {
      if let Some(shared) = links.id(name) {
        links.shared[shared as usize].is_exported = true;
      }
    }
    // The tail belongs to the first segment, but it runs last. Its functions can run before it.
    let is_in_tail = |&id: &u32| segments[0].is_declared_in_tail(&links.shared[id as usize].name);
    if links.owned[0].iter().any(is_in_tail) {
      return None;
    }

    // The uses of the bindings and the constants have to be known before anything else.
    let segments: Vec<(usize, Segment)> = segments.into_iter().enumerate().collect();
    let results = share_work_map(segments, |(index, segment)| {
      let foreign = ForeignUses::collect(&segment, index, &links);
      let own: Vec<Uses> = links.owned[index]
        .iter()
        .map(|&shared| own_uses(&segment, &links.shared[shared as usize].name))
        .collect();
      let plain_variables: Vec<u32> =
        segment.plain_variables().filter_map(|name| links.id(name)).collect();
      let constants: Vec<(u32, Fact)> = constants(&segment.cell.borrow_dependent().body)
        .filter_map(|(id, constant)| Some((links.id(id.name.as_str())?, Fact::Constant(constant))))
        .collect();
      (index, segment, foreign, own, plain_variables, constants)
    });
    let mut segments = Vec::with_capacity(results.len());
    for (index, segment, foreign, own, plain_variables, constants) in results {
      for shared in plain_variables {
        links.shared[shared as usize].is_plain_variable = true;
      }
      links.set_facts(constants);
      for (&shared, uses) in links.owned[index].iter().zip(own) {
        links.shared[shared as usize].own = uses;
      }
      links.foreign.push(foreign.uses.iter().map(Use::total).collect());
      for used in &foreign.uses {
        let shared = &mut links.shared[used.shared as usize];
        shared.uses_mut(index, false).add(used.body);
        shared.uses_mut(index, true).add(used.tail);
      }
      segments.push((index, segment, foreign));
    }

    let results = share_work_map(segments, |(index, segment, foreign)| {
      let (job, file_comments) = prepare(&links, index, segment, foreign);
      let facts_cx = FactContext { targets: &job.targets, links: &links, options: &cx.compress };
      let facts = facts_cx.collect(&job.segment.cell.borrow_dependent().body);
      (job, facts, file_comments)
    });
    let mut jobs = Vec::with_capacity(results.len());
    let mut file_comments = vec![];
    for (job, facts, comments) in results {
      jobs.push(job);
      file_comments.extend(comments);
      links.set_facts(facts);
    }
    jobs[0].segment.add_file_comments(&file_comments);
    Some((Self { cx, cuts, links }, jobs, file_comments))
  }

  /// Parses a segment again, so it can be processed another time.
  fn reparse(&self, index: usize) -> Option<Job> {
    let segment = Segment::parse(self.cx, self.cuts, index).ok()?;
    let foreign = ForeignUses::collect(&segment, index, &self.links);
    Some(prepare(&self.links, index, segment, foreign).0)
  }

  fn run(
    mut self,
    mut jobs: Vec<Job>,
    file_comments: &[(Comment, String)],
  ) -> Option<Vec<SegmentOutput>> {
    let mut outputs: Vec<SegmentOutput> = Vec::with_capacity(jobs.len());
    // Nearly all chunks need less than half of this. It limits the time if there is always some
    // more code that is only found to be dead after the last round.
    let mut budget = 2 * jobs.len() + 4;
    loop {
      let results = share_work_map(jobs, |job| (job.index, run(self.cx, &self.links, job)));
      let old: Vec<(Uses, Knowledge)> =
        self.links.shared.iter().map(|shared| (shared.elsewhere(), shared.knowledge())).collect();
      for (index, output) in results {
        let mut output = output?;
        self.links.set_facts(std::mem::take(&mut output.facts));
        match outputs.get_mut(index) {
          Some(old) => *old = output,
          None => outputs.push(output),
        }
      }
      let live = Liveness::find(&outputs, &self.links);
      live.update(&mut self.links);

      let is_stale =
        |&index: &usize| live.has_dead_code(index) || self.has_news(index, &outputs[index], &old);
      let stale: Vec<usize> = (0..outputs.len()).filter(is_stale).collect();
      if stale.is_empty() {
        break;
      }
      budget = budget.checked_sub(stale.len())?;
      let results = share_work_map(stale, |index| self.reparse(index));
      jobs = results.into_iter().collect::<Option<_>>()?;
      if let Some(Job { index: 0, segment, .. }) = jobs.first_mut() {
        segment.add_file_comments(file_comments);
      }
    }
    // The minifier can do more once the last direct `eval` is gone.
    let is_eval_dead =
      self.links.has_direct_eval && !outputs.iter().any(|output| output.graph.has_direct_eval);
    (!is_eval_dead && self.is_consistent(&outputs)).then_some(outputs)
  }

  /// Whether the minifier can do more in a segment, because more is known about the bindings that
  /// it shares with others.
  fn has_news(&self, index: usize, output: &SegmentOutput, old: &[(Uses, Knowledge)]) -> bool {
    output.graph.shared.iter().enumerate().any(|(slot, it)| {
      let shared = &self.links.shared[it.id as usize];
      let (old_uses, old_knowledge) = old[it.id as usize];
      if shared.owner == index {
        if shared.elsewhere() == old_uses {
          return false;
        }
        if !shared.is_needed_elsewhere() {
          return true;
        }
      }
      let knowledge = shared.knowledge();
      knowledge != old_knowledge
        && match knowledge {
          Knowledge::Nothing => false,
          Knowledge::PureFunction { .. } => output.graph.is_called[slot],
          Knowledge::Constant { .. } => output.graph.totals[slot].read_count() > 0,
        }
    })
  }

  /// Checks that what the minifier assumed about other segments is true for their final code. This
  /// is always so if `Liveness` knows the rules of the minifier. Otherwise the output would be
  /// broken.
  fn is_consistent(&self, outputs: &[SegmentOutput]) -> bool {
    // How many segments read and write a binding, and whether its declaration is there.
    let mut found = vec![(0, 0, false); self.links.shared.len()];
    let uses = |output: &SegmentOutput, slot: usize| {
      let uses = output.graph.totals[slot];
      (u32::from(uses.read_count() > 0), u32::from(uses.writes > 0))
    };
    for (index, output) in outputs.iter().enumerate() {
      for (slot, it) in output.graph.shared.iter().enumerate() {
        let (reads, writes) = uses(output, slot);
        let found = &mut found[it.id as usize];
        found.0 += reads;
        found.1 += writes;
        found.2 |=
          self.links.shared[it.id as usize].owner == index && output.graph.is_declared[slot];
      }
    }
    outputs.iter().enumerate().all(|(index, output)| {
      output.graph.shared.iter().enumerate().all(|(slot, it)| {
        let shared = &self.links.shared[it.id as usize];
        let (reads, writes, is_declared) = found[it.id as usize];
        let own = uses(output, slot);
        // The first segment has the exports.
        let is_used = own != (0, 0) || index == 0 && shared.owner != 0 && shared.is_exported;
        (it.is_read_elsewhere || reads == own.0)
          && (it.is_written_elsewhere || writes == own.1)
          && (is_declared || !is_used)
      })
    })
  }
}

fn prepare(
  links: &Links,
  index: usize,
  mut segment: Segment,
  foreign: ForeignUses,
) -> (Job, FileComments) {
  let functions = foreign.uses.iter().filter(|used| {
    let shared = &links.shared[used.shared as usize];
    shared.has_no_side_effects && !shared.is_written()
  });
  let references = functions.flat_map(|used| foreign.references(used).iter().copied());
  if let Some(mut calls) = PureCalls::new(segment.scoping.references_len(), references) {
    segment.cell.with_dependent_mut(|_, program| calls.visit_program(program));
  }
  let targets = reference_targets(&segment, links);
  let file_comments = if index == 0 { vec![] } else { segment.take_file_comments() };
  (Job { index, segment, foreign, targets }, file_comments)
}

fn own_uses(segment: &Segment, name: &str) -> Uses {
  let mut uses = Uses::default();
  if let Some(symbol) = segment.scoping.get_root_binding(name.into()) {
    for &reference in segment.scoping.get_resolved_reference_ids(symbol) {
      uses.add(Uses::of(reference, &segment.scoping));
    }
  }
  uses
}
