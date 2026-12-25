use std::cmp::Ordering;

use oxc::semantic::{Scoping, SymbolFlags};
use oxc_str::CompactStr;
use rolldown_utils::share_work::share_work_map;
use rustc_hash::FxHashMap;

use super::{facts::Fact, uses::Uses};

/// A binding that is read more often than this isn't optimized differently.
pub const MAX_READS: u32 = 4;

/// A top-level binding that is used in another segment than the one that declares it.
#[expect(clippy::struct_excessive_bools, reason = "they don't depend on each other")]
pub struct Shared {
  pub name: CompactStr,
  /// The segment that declares it.
  pub owner: usize,
  /// It's a variable of a top-level declaration without destructuring. The minifier only removes
  /// assignments if it knows such a declaration.
  pub is_plain_variable: bool,
  pub flags: SymbolFlags,
  /// The declaration has `@__NO_SIDE_EFFECTS__`.
  pub has_no_side_effects: bool,
  /// There is more than one declaration.
  is_redeclared: bool,
  pub is_exported: bool,
  /// The uses in the segment that declares it, in those before it and in those after it. As far as
  /// this is known, they aren't in dead code. An export isn't a use here.
  pub own: Uses,
  pub before: Uses,
  pub after: Uses,
  /// What the declaration says about the value. This only helps if nothing assigns to the binding.
  pub fact: Fact,
}

/// What the segments know about the value of a shared binding.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Knowledge {
  Nothing,
  PureFunction {
    returns_undefined: bool,
  },
  /// Whether a long constant replaces the reads depends on their number.
  Constant {
    reads: u32,
  },
}

impl Shared {
  /// The uses in a segment that count for this binding.
  pub fn uses_mut(&mut self, segment: usize, is_in_tail: bool) -> &mut Uses {
    match segment.cmp(&self.owner) {
      Ordering::Equal => &mut self.own,
      Ordering::Less if !is_in_tail => &mut self.before,
      _ => &mut self.after,
    }
  }

  /// The uses in the segments that don't declare it.
  pub fn elsewhere(&self) -> Uses {
    let mut uses = self.before;
    uses.add(self.after);
    uses
  }

  pub fn total(&self) -> Uses {
    let mut uses = self.elsewhere();
    uses.add(self.own);
    uses
  }

  /// Whether the declaration has to stay for another segment. The first one has the exports.
  pub fn is_needed_elsewhere(&self) -> bool {
    self.elsewhere().is_used() || self.is_exported && self.owner != 0
  }

  pub fn is_written(&self) -> bool {
    self.is_redeclared || self.total().writes > 0
  }

  /// Whether assignments to the variable are the only uses, and the minifier can remove them.
  pub fn is_never_read(&self) -> bool {
    self.is_plain_variable && !self.is_exported && self.total().read_count() == 0
  }

  pub fn knowledge(&self) -> Knowledge {
    match &self.fact {
      _ if self.is_written() => Knowledge::Nothing,
      Fact::Unknown => Knowledge::Nothing,
      &Fact::PureFunction { returns_undefined } => Knowledge::PureFunction { returns_undefined },
      Fact::Constant(constant) => {
        let reads = if constant.is_long() { self.total().read_count().min(MAX_READS) } else { 0 };
        Knowledge::Constant { reads }
      }
    }
  }
}

/// The bindings that connect the segments.
pub struct Links {
  ids: FxHashMap<CompactStr, u32>,
  pub shared: Vec<Shared>,
  /// The shared bindings that a segment declares, by segment.
  pub owned: Vec<Vec<u32>>,
  /// How a segment uses the bindings of other segments, in the order of `ForeignUses::uses`. Like
  /// in `Shared`, the uses aren't in dead code.
  pub foreign: Vec<Vec<Uses>>,
  /// Some segment has a direct `eval`. It can use every binding of the chunk.
  pub has_direct_eval: bool,
  /// The segments with a direct `eval`.
  direct_evals: Vec<usize>,
}

impl Links {
  /// `None` if the segments can't be linked.
  pub fn new(segments: &[&Scoping]) -> Option<Self> {
    let count = segments.iter().map(|scoping| scoping.get_bindings(scoping.root_scope_id()).len());
    let mut owners: FxHashMap<&str, usize> =
      FxHashMap::with_capacity_and_hasher(count.sum(), rustc_hash::FxBuildHasher);
    for (segment, scoping) in segments.iter().enumerate() {
      for name in scoping.get_bindings(scoping.root_scope_id()).keys() {
        if owners.insert(name.as_str(), segment).is_some() {
          return None;
        }
      }
    }
    // The minifier writes `0 / 0` as `NaN` if it doesn't know about this binding.
    if owners.contains_key("NaN") {
      return None;
    }

    let used: Vec<Vec<(&str, usize)>> = share_work_map(segments.to_vec(), |scoping| {
      let unresolved = scoping.root_unresolved_references();
      // A segment never has an unresolved reference to a binding of its own.
      unresolved.keys().filter_map(|name| owners.get_key_value(name.as_str())).map(copy).collect()
    });

    let direct_evals: Vec<usize> = (0..segments.len())
      .filter(|&segment| segments[segment].root_scope_flags().contains_direct_eval())
      .collect();
    let mut this = Self {
      ids: FxHashMap::default(),
      shared: vec![],
      owned: vec![vec![]; segments.len()],
      foreign: vec![],
      has_direct_eval: !direct_evals.is_empty(),
      direct_evals,
    };
    for (name, owner) in used.into_iter().flatten() {
      if this.ids.contains_key(name) {
        continue;
      }
      #[expect(clippy::cast_possible_truncation, reason = "there are fewer bindings than bytes")]
      let id = this.shared.len() as u32;
      let scoping = segments[owner];
      let symbol = scoping.get_root_binding(name.into())?;
      let name = CompactStr::new(name);
      this.ids.insert(name.clone(), id);
      this.owned[owner].push(id);
      this.shared.push(Shared {
        name,
        owner,
        is_plain_variable: false,
        flags: scoping.symbol_flags(symbol),
        has_no_side_effects: scoping.no_side_effects().contains(&symbol),
        is_redeclared: !scoping.symbol_redeclarations(symbol).is_empty(),
        is_exported: false,
        own: Uses::default(),
        before: Uses::default(),
        after: Uses::default(),
        fact: Fact::Unknown,
      });
    }
    Some(this)
  }

  pub fn has_direct_eval_elsewhere(&self, segment: usize) -> bool {
    self.direct_evals.iter().any(|&it| it != segment)
  }

  pub fn id(&self, name: &str) -> Option<u32> {
    self.ids.get(name).copied()
  }

  pub fn set_facts(&mut self, facts: Vec<(u32, Fact)>) {
    for (shared, fact) in facts {
      self.shared[shared as usize].fact = fact;
    }
  }
}

fn copy<'n>((name, owner): (&&'n str, &usize)) -> (&'n str, usize) {
  (name, *owner)
}
