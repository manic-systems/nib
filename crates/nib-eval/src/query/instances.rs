//! Module systems nested in the values of a configuration.

use serde_json::json;

use super::{InstancesQuery, Script};
use crate::EvalFailure;

/// The nested configurations query.
pub const INSTANCES_NIX: &str = include_str!("../nix/instances.nix");

impl Script for InstancesQuery {
  const SOURCE: &'static str = INSTANCES_NIX;

  fn args(&self) -> serde_json::Value {
    json!({ "excluded": self.excluded })
  }

  fn recover(&mut self, failure: &EvalFailure) -> bool {
    super::exclude(&mut self.excluded, failure, "nib-instance: ")
  }
}
