//! Reachability of `let` bindings.
//!
//! Start with every `let` binding dead so unreachable cycles such as
//! `let a = b; b = a; in 1` stay dead. Other definitions remain live
//! because removing a field or parameter changes the interface.
//!
//! A shared source such as `src` in `inherit (src) a b;` stays live
//! while either name is live. Use [`ScopeMap::references_to`] to find
//! unused parameters.

use std::{collections::BTreeMap, sync::Arc};

use crate::{
  Db,
  SourceFile,
  scope::{DefinitionId, DefinitionKind, Reference, ScopeId, ScopeKind, ScopeMap, WithId},
  scopes,
};

/// The dead definitions, unused `with`s and needless `rec`s of one file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Liveness {
  live_definitions: Vec<bool>,
  dead_users:       BTreeMap<DefinitionId, Vec<DefinitionId>>,
  unused_withs:     Vec<WithId>,
  unnecessary_recs: Vec<ScopeId>,
}

impl Liveness {
  /// Returns whether `definition` is reachable.
  ///
  /// # Panics
  ///
  /// Panics if `definition` is outside the analysed map.
  #[must_use]
  pub fn is_live(&self, definition: DefinitionId) -> bool {
    self.live_definitions[definition.index()]
  }

  /// Returns whether `definition` is dead.
  ///
  /// # Panics
  ///
  /// Panics if `definition` is outside the analysed map.
  #[must_use]
  pub fn is_dead(&self, definition: DefinitionId) -> bool {
    !self.is_live(definition)
  }

  /// Returns sorted dead definitions that directly reference the dead
  /// `definition`, or an empty slice if none do.
  #[must_use]
  pub fn dead_users(&self, definition: DefinitionId) -> &[DefinitionId] {
    self.dead_users.get(&definition).map_or(&[], Vec::as_slice)
  }

  /// Returns the `with` expressions no reference can resolve through.
  #[must_use]
  pub fn unused_withs(&self) -> &[WithId] {
    &self.unused_withs
  }

  /// Returns recursive sets whose values, dynamic keys and inherit
  /// sources never refer to sibling attributes.
  #[must_use]
  pub fn unnecessary_recs(&self) -> &[ScopeId] {
    &self.unnecessary_recs
  }
}

/// Computes the liveness of every definition in `file`.
#[salsa::tracked(returns(clone))]
pub fn liveness(db: &dyn Db, file: SourceFile) -> Arc<Liveness> {
  Arc::new(compute(&scopes(db, file)))
}

/// Computes liveness from an existing scope map without caching it.
#[must_use]
pub fn compute(map: &ScopeMap) -> Liveness {
  let definitions = map.definitions();
  let mut live = definitions
    .iter()
    .map(|definition| definition.kind != DefinitionKind::Let)
    .collect::<Vec<_>>();

  // Which references to revisit when an owner of one of their regions
  // comes alive.
  let mut owned_regions = vec![Vec::new(); definitions.len()];
  for (index, region) in map.regions.iter().enumerate() {
    for owner in &region.owners {
      owned_regions[owner.index()].push(index);
    }
  }
  let mut region_references = vec![Vec::new(); map.regions.len()];
  for reference in map.references() {
    for region in map.regions_of(reference) {
      region_references[region.index()].push(reference.id);
    }
  }

  let region_live = |live: &[bool], region: usize| {
    map.regions[region]
      .owners
      .iter()
      .any(|owner| live[owner.index()])
  };
  let reference_live = |live: &[bool], reference: &Reference| {
    map
      .regions_of(reference)
      .all(|region| region_live(live, region.index()))
  };

  let mut queue = map
    .references()
    .iter()
    .rev()
    .map(|reference| reference.id)
    .collect::<Vec<_>>();
  while let Some(id) = queue.pop() {
    let reference = map.reference(id);
    let Some(target) = reference.definition() else {
      continue;
    };
    if live[target.index()] || !reference_live(&live, reference) {
      continue;
    }
    live[target.index()] = true;
    for region in &owned_regions[target.index()] {
      queue.extend(region_references[*region].iter().copied());
    }
  }

  let mut dead_users = BTreeMap::new();
  for definition in definitions {
    if live[definition.id.index()] {
      continue;
    }
    let mut users = map
      .references_to(definition.id)
      .flat_map(|reference| {
        // The innermost dead region names the binding actually holding the
        // reference, not every binding around it.
        map
          .regions_of(reference)
          .find(|region| !region_live(&live, region.index()))
          .map_or_else(Vec::new, |region| {
            map.regions[region.index()].owners.clone()
          })
      })
      .filter(|user| *user != definition.id)
      .collect::<Vec<_>>();
    users.sort_unstable();
    users.dedup();
    if !users.is_empty() {
      dead_users.insert(definition.id, users);
    }
  }

  let unused_withs = map
    .withs()
    .iter()
    .filter(|with| map.references_through(with.id).next().is_none())
    .map(|with| with.id)
    .collect();

  let unnecessary_recs = map
    .scopes()
    .iter()
    .filter(|scope| scope.kind == ScopeKind::Rec)
    .filter(|scope| {
      // Plain `inherit a;` in the set reads the outer scope, so every
      // reference to an attribute comes from inside the set itself.
      !scope
        .definitions()
        .any(|definition| map.references_to(definition).next().is_some())
    })
    .map(|scope| scope.id)
    .collect();

  Liveness {
    live_definitions: live,
    dead_users,
    unused_withs,
    unnecessary_recs,
  }
}
