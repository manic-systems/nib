//! Walk the workspace with the same ignore rules as `nib check`, then
//! build shard indices on a separate database handle. A write cancels
//! the builder. Resume at the interrupted shard with a fresh handle and
//! reuse cached summaries. Edits invalidate individual shards. Changes
//! to the file list require another walk.

use std::{
  path::PathBuf,
  time::{Duration, Instant},
};

use nib_analysis::{Database, Db as _, index::shard_index, workspace};

use crate::{registry::catch_cancellation, worker::Tagged};

pub(crate) enum Job {
  Walk(Vec<PathBuf>),
  /// Build the shard indices from shard `next` on.
  Build(Resume),
}

pub(crate) type Report = Tagged<Outcome>;

pub(crate) enum Outcome {
  Walked {
    /// The files, sorted.
    paths:   Vec<PathBuf>,
    started: Instant,
  },
  /// Resume with a fresh handle after a batch finishes or a write interrupts
  /// indexing.
  Paused(Resume),
  Done {
    files:   usize,
    /// How long the whole indexing took, pauses included.
    elapsed: Duration,
  },
}

pub(crate) struct Resume {
  next:    usize,
  started: Instant,
}

impl Resume {
  #[must_use]
  pub(crate) const fn start(started: Instant) -> Self {
    Self { next: 0, started }
  }
}

pub(crate) fn spawn(
  db: Database,
  job: Job,
  generation: u64,
  report: impl FnOnce(Report) + Send + 'static,
) -> std::io::Result<()> {
  let work = move || {
    let outcome = match job {
      Job::Walk(roots) => {
        let started = Instant::now();
        let mut paths = roots
          .iter()
          .flat_map(|root| workspace::nix_files(root))
          .filter_map(Result::ok)
          .collect::<Vec<_>>();
        paths.sort();
        paths.dedup();
        Outcome::Walked { paths, started }
      },
      Job::Build(resume) => build(&db, resume),
    };
    // The handle must go before the main loop's next write can proceed.
    drop(db);
    outcome
  };
  crate::worker::spawn("indexing", generation, work, report)
}

/// Pause between batches so salsa can evict old trees and scope maps.
/// Its LRU limits take effect only between revisions.
pub(crate) const BATCH: usize = 4;

fn build(db: &Database, mut resume: Resume) -> Outcome {
  let shards = db.workspace().to_vec();
  let mut files = 0;
  let mut built = 0;
  while let Some(shard) = shards.get(resume.next) {
    if built == BATCH {
      return Outcome::Paused(resume);
    }
    let result = catch_cancellation(|| Ok(shard_index(db, *shard).files.len()));
    match result {
      Err(error) if error.is_cancellation() => return Outcome::Paused(resume),
      Ok(_) | Err(_) => {
        resume.next += 1;
        built += 1;
      },
    }
  }
  // Counted at the end, since shards built before a pause are not counted
  // by this run; they come from the cache.
  for shard in &shards {
    // A shard that made nib panic counts as empty.
    let result = catch_cancellation(|| Ok(shard_index(db, *shard).files.len()));
    match result {
      Err(error) if error.is_cancellation() => return Outcome::Paused(resume),
      Ok(count) => files += count,
      Err(_) => {},
    }
  }
  Outcome::Done {
    files,
    elapsed: resume.started.elapsed(),
  }
}
