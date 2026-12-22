//! Module systems nested in the values of a configuration.

use super::{InstancesQuery, Script};

/// The nested configurations query.
pub const INSTANCES_NIX: &str = include_str!("../nix/instances.nix");

impl Script for InstancesQuery {
  const SOURCE: &'static str = INSTANCES_NIX;
}
