//! Answers kept in memory between evaluations.

use std::{any::Any, collections::HashMap, sync::Arc};

use super::{Query, Stored};
use crate::cache::Digest;

// Enough for the inlay hints of a long package list. If the answers on screen
// did not fit, each refresh would evict what the next one asks for.
const MAX_REMEMBERED: usize = 4096;

struct Remembered {
  value:  Arc<dyn Any + Send + Sync>,
  /// When it was last read or written, or `None` if it is never evicted.
  recent: Option<u64>,
}

/// Answers by [`Query::key_digest`]. Persistent and heavy queries, of which
/// there are a few per configuration, stay. The least recently used of the
/// others makes room.
#[derive(Default)]
pub(super) struct Memory {
  answers: HashMap<Digest, Remembered>,
  clock:   u64,
}

impl Memory {
  pub(super) fn get<Q: Query>(&mut self, key: &Digest) -> Option<Arc<Stored<Q::Output>>> {
    let answer = self.answers.get_mut(key)?;
    if let Some(recent) = &mut answer.recent {
      self.clock += 1;
      *recent = self.clock;
    }
    Arc::clone(&answer.value).downcast().ok()
  }

  pub(super) fn insert<Q: Query>(&mut self, key: Digest, answer: Arc<Stored<Q::Output>>) {
    self.clock += 1;
    let recent = (!Q::PERSIST && !Q::HEAVY).then_some(self.clock);
    self.answers.insert(key, Remembered {
      value: answer,
      recent,
    });
    if self.answers.len() > MAX_REMEMBERED {
      let oldest = self
        .answers
        .iter()
        .filter_map(|(key, answer)| Some((answer.recent?, *key)))
        .min();
      if let Some((_, key)) = oldest {
        self.answers.remove(&key);
      }
    }
  }
}
