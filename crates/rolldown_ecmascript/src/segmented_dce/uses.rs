use std::ops::Range;

use oxc::{
  ast::ast::{ExportNamedDeclaration, IdentifierReference, ModuleExportName},
  ast_visit::VisitJs,
  semantic::{ReferenceId, Scoping},
};
use rustc_hash::FxHashSet;

use super::{link::Links, segment::Segment};

/// How often a binding is used, by the kinds of uses that the minifier tells apart.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Uses {
  /// Reads that run when the top level of the segment runs.
  pub reads: u32,
  /// Reads in functions. They can run at any time.
  pub closure_reads: u32,
  pub writes: u32,
}

impl Uses {
  pub fn of(reference: ReferenceId, scoping: &Scoping) -> Self {
    let reference = scoping.get_reference(reference);
    let root = scoping.root_scope_id();
    let mut uses = Self { writes: u32::from(reference.is_write()), ..Self::default() };
    if reference.is_read() {
      let is_in_closure = scoping
        .scope_ancestors(reference.scope_id())
        .take_while(|&scope| scope != root)
        .any(|scope| scoping.scope_flags(scope).is_function());
      *if is_in_closure { &mut uses.closure_reads } else { &mut uses.reads } = 1;
    }
    uses
  }

  pub fn add(&mut self, other: Self) {
    self.reads += other.reads;
    self.closure_reads += other.closure_reads;
    self.writes += other.writes;
  }

  pub fn remove(&mut self, other: Self) {
    self.reads -= other.reads;
    self.closure_reads -= other.closure_reads;
    self.writes -= other.writes;
  }

  pub fn read_count(self) -> u32 {
    self.reads + self.closure_reads
  }

  pub fn is_used(self) -> bool {
    self.read_count() + self.writes > 0
  }
}

/// How a segment uses a binding of another segment, apart from exporting it.
pub struct Use {
  pub shared: u32,
  /// The uses in the tail are kept apart, because it runs after all other segments.
  pub body: Uses,
  pub tail: Uses,
  /// A range of `ForeignUses::references`.
  references: Range<u32>,
}

impl Use {
  pub fn total(&self) -> Uses {
    let mut total = self.body;
    total.add(self.tail);
    total
  }
}

/// How the text of a segment uses the bindings of other segments.
#[derive(Default)]
pub struct ForeignUses {
  /// Sorted by `Use::shared`.
  pub uses: Vec<Use>,
  references: Vec<ReferenceId>,
}

impl ForeignUses {
  /// `index` is the position of the segment in the chunk.
  pub fn collect(segment: &Segment, index: usize, links: &Links) -> Self {
    let scoping = &segment.scoping;
    let mut tail = TailReferences::default();
    for statement in segment.tail() {
      tail.visit_statement(statement);
    }
    let mut found: Vec<(u32, &[ReferenceId])> = scoping
      .root_unresolved_references()
      .iter()
      .filter_map(|(name, references)| {
        let shared = links.id(name.as_str())?;
        (links.shared[shared as usize].owner != index).then_some((shared, references.as_slice()))
      })
      .collect();
    found.sort_unstable_by_key(|&(shared, _)| shared);

    let mut this = Self { uses: Vec::with_capacity(found.len()), references: vec![] };
    for (shared, references) in found {
      #[expect(clippy::cast_possible_truncation, reason = "reference ids are u32")]
      let start = this.references.len() as u32;
      this.references.extend_from_slice(references);
      #[expect(clippy::cast_possible_truncation, reason = "reference ids are u32")]
      let end = this.references.len() as u32;
      let mut used =
        Use { shared, body: Uses::default(), tail: Uses::default(), references: start..end };
      for &id in references {
        if !tail.exported.contains(&id) {
          let uses = if tail.others.contains(&id) { &mut used.tail } else { &mut used.body };
          uses.add(Uses::of(id, scoping));
        }
      }
      this.uses.push(used);
    }
    this
  }

  pub fn references(&self, used: &Use) -> &[ReferenceId] {
    &self.references[used.references.start as usize..used.references.end as usize]
  }
}

#[derive(Default)]
struct TailReferences {
  /// The references of `export { name }`.
  exported: FxHashSet<ReferenceId>,
  others: FxHashSet<ReferenceId>,
}

impl<'a> VisitJs<'a> for TailReferences {
  fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
    self.exported.extend(it.specifiers.iter().filter_map(|specifier| match &specifier.local {
      ModuleExportName::IdentifierReference(id) => id.reference_id.get(),
      _ => None,
    }));
  }

  fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
    self.others.extend(it.reference_id.get());
  }
}
