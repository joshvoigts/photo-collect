//! Coordinate source processing, workers, and post-processing passes.
//!
//! See [the pipeline notes](../docs/internals.md#pipeline).

use crate::cluster;
use crate::config::{Config, NearPolicy};
use crate::decide::{self, Answers, Criteria, Decision};
use crate::decode;
use crate::decode::Format;
use crate::describe;
use crate::dirs::{canonical, Dirs, Folder};
use crate::manifest::{
  HashIndex, Manifest, Record, Status, CAPTION_PROMPT, CRITERIA,
};
#[cfg(test)]
use crate::model::FakeJudge;
use crate::model::{Http, Judge, Prompt, Writer};
use crate::naming;
use crate::occasion;
use crate::phash;
use crate::provenance;
use crate::rebuild::{Move, Recon};
use crate::thumbs::{self, Sink};
use crate::walk::{self, Found};
use anyhow::{anyhow, bail, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy)]
pub struct Options {
  pub dry_run: bool,
}

/// Caption work selected for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Captions {
  /// Captions disabled.
  Off,
  /// Caption keepers without alt text.
  Missing,
  /// Recaption every keeper.
  All,
}

#[derive(Debug, Default)]
pub struct Summary {
  /// Source files found by the walk.
  pub scanned: usize,
  /// Photos selected for processing.
  pub queued: usize,
  /// Photos sent to the decision model.
  pub asked: usize,
  pub gone: usize,
  /// Source roots not fully scanned.
  pub skipped_roots: usize,
  /// JPEGs written to either output folder.
  pub wrote: usize,
  pub dup_exact: usize,
  pub dup_near: usize,
  /// Written JPEGs in `final/`.
  pub keepers: usize,
  /// Written JPEGs in `exclude/`, excluding size-floor cases.
  pub exclusions: usize,
  /// Photos excluded by the size floor.
  pub too_small: usize,
  /// Photos whose decoder is not compiled in.
  pub unsupported: usize,
  pub errors: usize,
  /// Rows moved to a new source path.
  pub renamed: usize,
  /// Rows whose cache key was refreshed.
  pub rekeyed: usize,
  /// Keeper packets rewritten after a source move.
  pub restamped: usize,
  /// Folder and manifest discrepancies found at startup.
  pub folders: Recon,
  /// Photos left queued when a health streak stopped the run.
  pub stopped: Option<usize>,
  /// Whether source reads, rather than the model, caused the stop.
  pub stop_by_source: bool,
}

impl Summary {
  /// Format the ingest summary.
  pub fn line(&self) -> String {
    format!(
      "scanned {} · untouched {} · queued {} · asked {} · wrote {} {} · {} · unsupported {} · errors {} · gone {}{}",
      self.scanned,
      self.untouched(),
      self.queued,
      self.asked,
      self.wrote,
      self.landed(),
      self.dup(),
      self.unsupported,
      self.errors,
      self.gone,
      self.skipped()
    )
  }

  /// Photos left unopened because no work was queued.
  pub fn untouched(&self) -> usize {
    self.scanned.saturating_sub(self.queued)
  }

  /// Format output folder counts.
  fn landed(&self) -> String {
    format!(
      "(final {} · exclude {} · small {})",
      self.keepers, self.exclusions, self.too_small
    )
  }

  /// Format duplicate counts.
  fn dup(&self) -> String {
    let both = self.dup_exact + self.dup_near;
    if both == 0 {
      "dup 0".to_string()
    } else {
      format!(
        "dup {both} (exact {} · near {})",
        self.dup_exact, self.dup_near
      )
    }
  }

  /// Format a dry-run summary.
  pub fn preview(&self) -> String {
    let tail = self.skipped();
    format!(
      "scanned {} photos · {} untouched · {} queued{}",
      self.scanned,
      self.untouched(),
      self.queued,
      tail
    )
  }

  /// Format an idle-run summary, including decoder waits.
  pub fn idle(&self, unreadable: usize) -> String {
    let gone = if self.gone > 0 {
      format!(" · {} recorded gone", self.gone)
    } else {
      String::new()
    };
    // Phrased about the build, not the photos, because that is what the reader
    // has to go and change.
    let waiting = if unreadable > 0 {
      format!(" · {unreadable} rows this build cannot read")
    } else {
      String::new()
    };
    format!(
      "nothing queued · {} photos untouched{}{}{}",
      self.untouched(),
      self.skipped(),
      gone,
      waiting
    )
  }

  /// Format source-move counts when nonzero.
  pub fn cascade(&self) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (count, word) in [
      (self.renamed, "renamed"),
      (self.rekeyed, "re-keyed"),
      (self.restamped, "re-stamped"),
    ] {
      if count > 0 {
        parts.push(format!("{count} {word}"));
      }
    }
    parts.join(" · ")
  }

  /// Explain a stopped run and the work left for the next one.
  pub fn stopped_line(&self) -> Option<String> {
    let left = self.stopped?;
    if self.stop_by_source {
      return Some(format!(
        "stopped: {} photos in a row could not be read from their sources, so \
         the other {left} wait for the next run — as do the captions and the \
         occasion names · check that every root in [paths].sources is mounted; \
         each reason is printed above, beside its own path",
        SOURCE_ABORT_AFTER
      ));
    }
    Some(format!(
      "stopped: {} photos in a row got no answer from the decision model, so \
       the other {left} wait for the next run — as do the captions and the \
       occasion names · check [model].url and [model].name; each reason is \
       printed above, beside its own path",
      describe::ABORT_AFTER
    ))
  }

  /// Fold worker counts into the run summary.
  fn absorb(&mut self, counts: Summary) {
    self.scanned += counts.scanned;
    self.queued += counts.queued;
    self.asked += counts.asked;
    self.gone += counts.gone;
    self.skipped_roots += counts.skipped_roots;
    self.wrote += counts.wrote;
    self.dup_exact += counts.dup_exact;
    self.dup_near += counts.dup_near;
    self.keepers += counts.keepers;
    self.exclusions += counts.exclusions;
    self.too_small += counts.too_small;
    self.unsupported += counts.unsupported;
    self.errors += counts.errors;
    self.renamed += counts.renamed;
    self.rekeyed += counts.rekeyed;
    self.restamped += counts.restamped;
    // Merge stop state without adding counts.
    self.stopped = self.stopped.or(counts.stopped);
    self.stop_by_source |= counts.stop_by_source;
  }

  /// Format skipped-root counts when nonzero.
  fn skipped(&self) -> String {
    if self.skipped_roots == 0 {
      String::new()
    } else {
      format!(" · sources skipped {}", self.skipped_roots)
    }
  }
}

#[derive(Default)]
struct Counters {
  /// JPEGs written, either folder. See [`Summary::wrote`].
  wrote: AtomicUsize,
  /// Requests made of the decision model. See [`Summary::asked`].
  asked: AtomicUsize,
  dup_exact: AtomicUsize,
  dup_near: AtomicUsize,
  /// Of this run's writes, the ones into `final/`.
  keepers: AtomicUsize,
  /// Of this run's writes, the ones into `exclude/`, less [`Self::too_small`].
  exclusions: AtomicUsize,
  too_small: AtomicUsize,
  /// Photos whose format this build cannot decode. Not `errors`: nothing
  /// failed, the decoder was simply never compiled in.
  unsupported: AtomicUsize,
  errors: AtomicUsize,
  /// Rows the cascade moved to a new source path.
  renamed: AtomicUsize,
  /// Rows whose cache key was refreshed and nothing else happened.
  rekeyed: AtomicUsize,
  /// Keepers whose packet was rewritten to name a source that moved.
  restamped: AtomicUsize,
}

impl Counters {
  /// Convert worker counters into a summary.
  fn snapshot(&self) -> Summary {
    let read = |n: &AtomicUsize| n.load(Ordering::Relaxed);
    Summary {
      // Walk-owned fields are filled by `ingest`.
      scanned: 0,
      queued: 0,
      gone: 0,
      skipped_roots: 0,
      asked: read(&self.asked),
      wrote: read(&self.wrote),
      dup_exact: read(&self.dup_exact),
      dup_near: read(&self.dup_near),
      keepers: read(&self.keepers),
      exclusions: read(&self.exclusions),
      too_small: read(&self.too_small),
      unsupported: read(&self.unsupported),
      errors: read(&self.errors),
      renamed: read(&self.renamed),
      rekeyed: read(&self.rekeyed),
      restamped: read(&self.restamped),
      // Folder findings are owned by `ingest`.
      folders: Recon::default(),
      // Stop state is filled by `ingest`.
      stopped: None,
      stop_by_source: false,
    }
  }
}

/// Consecutive decision-model failures before stopping.
#[derive(Default)]
struct ModelHealth(AtomicUsize);

impl ModelHealth {
  /// Record one unanswered model request.
  fn went_unanswered(&self) {
    self.0.fetch_add(1, Ordering::Relaxed);
  }

  /// Reset the failure streak unless already stopped.
  fn answered(&self) {
    let _ = self.0.fetch_update(
      Ordering::Relaxed,
      Ordering::Relaxed,
      |n| (n < describe::ABORT_AFTER).then_some(0),
    );
  }

  /// Whether the model failure threshold was reached.
  fn stopped(&self) -> bool {
    self.0.load(Ordering::Relaxed) >= describe::ABORT_AFTER
  }
}

/// Consecutive source-read failures allowed before stopping.
const SOURCE_ABORT_AFTER: usize = 8;

/// Consecutive source-read failures before stopping.
#[derive(Default)]
struct SourceHealth(AtomicUsize);

impl SourceHealth {
  /// Reading the source bytes failed.
  fn read_failed(&self) {
    self.0.fetch_add(1, Ordering::Relaxed);
  }

  /// Reset the read failure streak unless already stopped.
  fn read_ok(&self) {
    let _ = self.0.fetch_update(
      Ordering::Relaxed,
      Ordering::Relaxed,
      |n| (n < SOURCE_ABORT_AFTER).then_some(0),
    );
  }

  /// Whether the source failure threshold was reached.
  fn stopped(&self) -> bool {
    self.0.load(Ordering::Relaxed) >= SOURCE_ABORT_AFTER
  }
}

struct Ctx<'a> {
  cfg: &'a Config,
  manifest: &'a Manifest,
  index: &'a Mutex<HashIndex>,
  /// Optional decision model.
  judge: Option<&'a dyn Judge>,
  /// Shared model health.
  health: &'a ModelHealth,
  /// Shared source health.
  sources: &'a SourceHealth,
  counters: &'a Counters,
  final_dir: &'a Path,
  exclude_dir: &'a Path,
  /// Optional thumbnail sink.
  thumbs: Option<&'a Sink<'a>>,
  /// Output names claimed by this run.
  claimed: &'a Mutex<HashSet<String>>,
  /// Exclusion policy shared by all workers.
  criteria: &'a Criteria,
  /// Canonical roots successfully scanned.
  scanned: &'a [PathBuf],
}

impl Ctx<'_> {
  /// Where this folder is in this run.
  fn dir_of(&self, folder: Folder) -> &Path {
    match folder {
      Folder::Final => self.final_dir,
      Folder::Exclude => self.exclude_dir,
    }
  }

  /// Recover the folder from an existing output when a failed row has no
  /// folder status.
  fn folder_of_output(&self, r: &Record) -> Option<Folder> {
    let parent = Path::new(r.out_path.as_deref()?).parent()?;
    if parent == self.final_dir {
      Some(Folder::Final)
    } else if parent == self.exclude_dir {
      Some(Folder::Exclude)
    } else {
      None
    }
  }
}

/// Canonical source roots, excluding nested roots and missing paths.
fn roots(cfg: &Config) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
  if cfg.paths.sources.is_empty() {
    bail!(
      "no source directory: set [paths].sources or pass --source"
    );
  }
  let mut existing: Vec<PathBuf> = Vec::new();
  let mut missing: Vec<PathBuf> = Vec::new();
  for configured in &cfg.paths.sources {
    if !configured.exists() {
      missing.push(configured.clone());
      continue;
    }
    // Use one path spelling for manifest keys and gone checks.
    let root = canonical(configured);
    if !existing.contains(&root) {
      existing.push(root);
    }
  }
  let mut roots = existing.clone();
  roots
    .retain(|r| !existing.iter().any(|o| o != r && r.starts_with(o)));
  Ok((roots, missing))
}

/// Describe the configured run before any blocking work.
fn announcement(cfg: &Config, opts: Options) -> String {
  let shown = |p: Option<PathBuf>| {
    p.map(|p| p.display().to_string())
      .unwrap_or_else(|| "(not set)".to_string())
  };
  let (final_dir, exclude_dir) = Dirs::spelled(cfg);
  let sources = if cfg.paths.sources.is_empty() {
    "(not set)".to_string()
  } else {
    cfg
      .paths
      .sources
      .iter()
      .map(|p| p.display().to_string())
      .collect::<Vec<_>>()
      .join(", ")
  };
  format!(
    "{}: {sources} → final {} · exclude {}",
    if opts.dry_run {
      "ingest --dry-run"
    } else {
      "ingest"
    },
    shown(final_dir),
    shown(exclude_dir),
  )
}

/// Configure models and run ingest.
pub fn run(
  cfg: &Config,
  opts: Options,
  state_path: &Path,
) -> Result<Summary> {
  cfg.validate()?;
  // A missing decision model keeps new photos without asking.
  let judge = cfg
    .model
    .url
    .as_deref()
    .map(|url| Http::deciding(url, &cfg.model.name));
  // Require a writer only when a pass will generate text.
  let mut words = Vec::new();
  if !opts.dry_run {
    if cfg.describe.enabled {
      words.push("[describe].enabled");
    }
    if cfg.occasions.name {
      words.push("[occasions].name");
    }
  }
  let writer = Http::wanted(&cfg.describe, &words)?;
  if judge.is_none() && !opts.dry_run {
    println!(
      "no decision model configured; keeping new photos without model-based \
       exclusions (existing size and dedup rules still apply)"
    );
  }
  // Report configuration only after validation succeeds.
  println!("{}", announcement(cfg, opts));
  ingest(
    cfg,
    opts,
    state_path,
    judge.as_ref().map(|http| http as &dyn Judge),
    writer.as_ref().map(|http| http as &dyn Writer),
  )
}

/// Run ingest with a keep-all fake judge for tests.
#[cfg(test)]
pub(crate) fn keep_everything(
  cfg: &Config,
  opts: Options,
  state_path: &Path,
) -> Result<Summary> {
  ingest(
    cfg,
    opts,
    state_path,
    // Answer every question so rows look current.
    Some(&FakeJudge(|_: &[u8]| {
      Ok(Answers::complete(&[("blur", 0.02)]))
    })),
    None,
  )
}

/// Run ingest with explicitly supplied models.
pub(crate) fn ingest(
  cfg: &Config,
  opts: Options,
  state_path: &Path,
  judge: Option<&dyn Judge>,
  writer: Option<&dyn Writer>,
) -> Result<Summary> {
  let (roots, missing) = roots(cfg)?;
  for path in &missing {
    eprintln!(
            "warning: source does not exist, skipped: {} (an unmounted SMB share looks like \
             this; its photos are left alone, not recorded as gone)",
            path.display()
        );
  }
  if roots.is_empty() {
    bail!(
            "no source directory exists: set [paths].sources or pass --source (an unmounted \
             SMB share looks like this; refusing to guess)"
        );
  }
  let mut dirs = Dirs::resolve(cfg)?;

  // Create and verify output folders unless this is a dry run.
  if !opts.dry_run {
    dirs = dirs.prepare()?;
    dirs.probe_writable()?;
  }

  // Use the canonical thumbnail path; failures are handled by the sink.
  let thumbs = match opts.dry_run {
    true => None,
    false => {
      dirs.thumbs_dir(cfg).map(|dir| Sink::new(dir, &cfg.thumbs))
    }
  };

  let manifest = Manifest::open(state_path)?;
  // Reconcile folder moves before queueing work.
  let recon = Recon::reconcile(&dirs, &manifest, cfg.worker_count())?;
  // Keep planned moves for the summary.
  let planned: HashMap<String, Move> = recon.moves.clone();
  let into = |folder: Folder| {
    recon.moves.values().filter(|m| m.folder == folder).count()
  };
  if opts.dry_run {
    if !recon.moves.is_empty() {
      println!(
        "would apply {} folder moves (into final {} · into exclude {})",
        recon.moves.len(),
        into(Folder::Final),
        into(Folder::Exclude),
      );
    }
  } else {
    for mv in recon.moves.values() {
      manifest.set_state(
        &mv.src_path,
        mv.folder.status(),
        mv.decision.as_deref(),
        &mv.out_path,
      )?;
    }
    if !recon.moves.is_empty() {
      println!(
        "folders: into final {} · into exclude {}",
        into(Folder::Final),
        into(Folder::Exclude),
      );
    }
  }

  // Share one exclusion policy across all passes.
  let criteria = cfg.model.criteria();
  // Recompute decisions from stored probabilities without overriding hand moves.
  if let Some(moved) =
    reclassify(&manifest, &dirs, &criteria, &planned, opts.dry_run)?
  {
    println!("{}", moved.line());
  }

  let walked = walk::walk_roots(&roots);
  if !walked.unreadable.is_empty() {
    // Report incomplete scans before any deletion decisions.
    eprintln!(
            "warning: {} places in the sources could not be read (incomplete scan; deletions will not be recorded)",
            walked.unreadable.len()
        );
    // Name unreadable roots explicitly.
    for root in roots.iter().filter(|r| walked.unreadable.contains(r))
    {
      eprintln!("  unreadable source: {}", root.display());
    }
    for d in walked
      .unreadable
      .iter()
      .filter(|d| !roots.contains(d))
      .take(5)
    {
      eprintln!("  unreadable: {}", d.display());
    }
  }
  if !walked.non_utf8.is_empty() {
    eprintln!(
            "warning: {} files have names that are not valid UTF-8 and were skipped (rows are keyed by path text)",
            walked.non_utf8.len()
        );
    for p in walked.non_utf8.iter().take(5) {
      eprintln!("  skipped: {}", p.display());
    }
  }

  // Empty or unreadable roots are not evidence of deletion.
  let populated: Vec<&Path> = roots
    .iter()
    .map(PathBuf::as_path)
    .filter(|root| {
      walked.files.iter().any(|f| f.path.starts_with(root))
    })
    .collect();
  for root in roots.iter().map(PathBuf::as_path) {
    if !populated.contains(&root) {
      eprintln!(
                "warning: no photos found under {} (an unmounted mountpoint looks like this); \
                 its rows are left alone, not recorded as gone",
                root.display()
            );
    }
  }

  let mut queue: Vec<(Found, Cause)> = Vec::new();
  let mut mix = QueueMix::default();
  let mut seen: Vec<String> = Vec::with_capacity(walked.files.len());
  // Preserve unreadable rows without queueing or retiring them; rebuild reports them.
  let unreadable: HashSet<String> = manifest
    .unreadable_rows()?
    .into_iter()
    .map(|row| row.src_path)
    .collect();
  if !unreadable.is_empty() {
    eprintln!(
      "warning: {} rows hold a status this build has no name for; they are \
       left alone, not read, not moved, not retired — \
       `photo-collect rebuild --dry-run` lists them",
      unreadable.len()
    );
  }
  for f in walked.files {
    let key = f.path.to_string_lossy().into_owned();
    if unreadable.contains(key.as_str()) {
      seen.push(key);
      continue;
    }
    let mut row = manifest.get(&key)?;
    // Apply planned folder moves before deriving the processing cause.
    if let (Some(r), Some(mv)) =
      (row.as_mut(), planned.get(key.as_str()))
    {
      mv.apply_to(r);
    }
    // Keep the queue cause for later duplicate and relocation decisions.
    let why = cause_with_model(row.as_ref(), &f, judge.is_some());
    seen.push(key);
    if why != Cause::Skip {
      if let Some(reason) = Reason::of(row.as_ref(), why) {
        mix.bump(reason);
      }
      queue.push((f, why));
    }
  }

  let mut summary = Summary {
    scanned: seen.len(),
    queued: queue.len(),
    skipped_roots: missing.len() + roots.len() - populated.len(),
    folders: recon,
    ..Default::default()
  };

  // Print the queue forecast before processing starts, including on stopped runs.
  if !queue.is_empty() {
    println!("{}", mix.line(queue.len()));
  }

  if opts.dry_run {
    println!("{}", summary.preview());
    preview_captions(&manifest, cfg)?;
    // Preview thumbnail work without writing files.
    thumbs::fill(&dirs, cfg, true)?;
    return Ok(summary);
  }

  // Only complete, populated scans may support deletion decisions.
  let scanned: Vec<PathBuf> = if walked.unreadable.is_empty() {
    populated.iter().map(|root| root.to_path_buf()).collect()
  } else {
    Vec::new()
  };

  // Retire missing rows only after relocations have updated their paths.
  let retire = |manifest: &Manifest| -> Result<usize> {
    if !walked.unreadable.is_empty() {
      return Ok(0);
    }
    let mut n = 0;
    for root in &populated {
      n += manifest.mark_gone(&root.to_string_lossy(), &seen)?;
    }
    Ok(n)
  };

  if queue.is_empty() {
    summary.gone = retire(&manifest)?;
    // Keep the standing unsupported count visible on idle runs.
    let unreadable = manifest.count_status(Status::Unsupported)?;
    println!("{}", summary.idle(unreadable));
    // Refresh derived state even when no photos were queued.
    settle_occasions(&manifest, cfg)?;
    stamp_clusters(&manifest, cfg)?;
    thumbs::fill(&dirs, cfg, false)?;
    describe_keepers(&manifest, writer, cfg)?;
    name_occasions(&manifest, cfg, writer)?;
    return Ok(summary);
  }

  // Build the dedup index from stored hashes, not by rescanning every file.
  let index = manifest.load_hashes()?;
  let index = Arc::new(Mutex::new(index));
  let manifest = Arc::new(manifest);
  let counters = Arc::new(Counters::default());
  let done = Arc::new(AtomicUsize::new(0));
  let claimed = Arc::new(Mutex::new(HashSet::new()));
  let health = Arc::new(ModelHealth::default());
  let sources = Arc::new(SourceHealth::default());

  let workers = cfg.worker_count();
  let total = queue.len();
  // Workers share a mutex-protected queue; pop reverses the walk order.
  let queue = Arc::new(Mutex::new(queue));
  let scanned = Arc::new(scanned);

  // Scoped workers share the run's judge, policy, and output sink.
  let criteria = &criteria;
  // Share the thumbnail sink and its live flag across workers.
  let thumbs = thumbs.as_ref();
  std::thread::scope(|scope| -> Result<()> {
    let mut handles = Vec::new();
    for _ in 0..workers {
      let queue = Arc::clone(&queue);
      let index = Arc::clone(&index);
      let manifest = Arc::clone(&manifest);
      let counters = Arc::clone(&counters);
      let done = Arc::clone(&done);
      let claimed = Arc::clone(&claimed);
      let health = Arc::clone(&health);
      let sources = Arc::clone(&sources);
      let cfg = cfg.clone();
      let final_dir = dirs.final_dir.clone();
      let exclude_dir = dirs.exclude_dir.clone();
      let scanned = Arc::clone(&scanned);
      handles.push(scope.spawn(move || {
        let ctx = Ctx {
          cfg: &cfg,
          manifest: &manifest,
          index: &index,
          judge,
          health: &health,
          sources: &sources,
          counters: &counters,
          final_dir: &final_dir,
          exclude_dir: &exclude_dir,
          thumbs,
          claimed: &claimed,
          criteria,
          scanned: &scanned,
        };
        loop {
          // Check before dequeuing so stopped work remains untouched for a retry.
          if health.stopped() || sources.stopped() {
            break;
          }
          let next = queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop();
          let Some((f, why)) = next else { break };
          process_file(&f, &ctx, why);
          let n = done.fetch_add(1, Ordering::Relaxed) + 1;
          if n.is_multiple_of(100) || n == total {
            // Report queue progress without final retirement totals.
            let got = |c: &AtomicUsize| c.load(Ordering::Relaxed);
            println!(
                            "[{n}/{total} done] asked {} · wrote {} (final {} · exclude {} · small {}) · dup {} · unsupported {} · errors {}",
                            got(&counters.asked),
                            got(&counters.wrote),
                            got(&counters.keepers),
                            got(&counters.exclusions),
                            got(&counters.too_small),
                            got(&counters.dup_exact)
                              + got(&counters.dup_near),
                            got(&counters.unsupported),
                            got(&counters.errors),
                        );
          }
        }
      }));
    }
    for h in handles {
      // Join every worker before returning; scoped threads propagate panics.
      h.join().map_err(|_| anyhow!("a worker thread panicked"))?;
    }
    Ok(())
  })?;

  summary.absorb(counters.snapshot());
  // A stopped run reports unstarted work only when the queue still has entries.
  let left = queue.lock().unwrap_or_else(|e| e.into_inner()).len();
  let stopped_model = health.stopped();
  let stopped_source = sources.stopped();
  let stopped = (stopped_model || stopped_source) && left > 0;
  summary.stopped = stopped.then_some(left);
  summary.stop_by_source = stopped && stopped_source;
  // Relocated rows are already recorded under their new paths.
  summary.gone = retire(&manifest)?;
  settle_occasions(&manifest, cfg)?;
  // Refresh duplicate links before the slower caption and thumbnail passes.
  stamp_clusters(&manifest, cfg)?;
  // Fill missing thumbnails locally, even when model work stopped.
  thumbs::fill(&dirs, cfg, false)?;
  // Skip generation-based passes after a stop; local passes may still finish.
  if !stopped {
    describe_keepers(&manifest, writer, cfg)?;
    // Name occasions after writing the captions their labels use.
    name_occasions(&manifest, cfg, writer)?;
  }
  Ok(summary)
}

/// Return the caption policy for this library.
///
/// A changed prompt requires all keepers to be captioned again. Missing prompt
/// metadata queues only keepers that still need captions.
fn captions(manifest: &Manifest, cfg: &Config) -> Result<Captions> {
  if !cfg.describe.enabled {
    return Ok(Captions::Off);
  }
  let written = manifest.meta(CAPTION_PROMPT)?;
  Ok(match written.as_deref() {
    Some(prompt) if prompt != describe::PROMPT => Captions::All,
    _ => Captions::Missing,
  })
}

/// Preview caption work without inference or writes.
///
/// Dry runs use recorded folders and do not apply planned moves.
fn preview_captions(manifest: &Manifest, cfg: &Config) -> Result<()> {
  let want = captions(manifest, cfg)?;
  if want == Captions::Off {
    return Ok(());
  }
  let queued = manifest.caption_targets(want == Captions::All)?.len();
  let counts = manifest.caption_counts()?;
  println!(
    "captions: {queued} keepers queued · {} of {} have alt text (keepers as \
     recorded; a dry run applies no folder moves, so rescuing photos out of \
     exclude/ adds to it)",
    counts.described, counts.keepers
  );
  Ok(())
}

/// Write alt text and landmarks for keepers after folder placement.
fn describe_keepers(
  manifest: &Manifest,
  writer: Option<&dyn Writer>,
  cfg: &Config,
) -> Result<()> {
  let want = captions(manifest, cfg)?;
  if want == Captions::Off {
    return Ok(());
  }
  // Direct callers must provide a writer when captions are enabled.
  let Some(writer) = writer else {
    bail!(
      "the caption pass was asked for with no writer: `ingest` takes one \
       whenever `[describe].enabled` is on"
    );
  };
  let pass = describe::run(
    manifest,
    writer,
    &cfg.describe,
    want == Captions::All,
  )?;
  // A failed recaption can still have an old `alt`; leave the old prompt so the
  // next pass selects that keeper again.
  if pass.failed == 0 {
    manifest.set_meta(CAPTION_PROMPT, describe::PROMPT)?;
  }
  println!("{}", pass.line());
  Ok(())
}

/// Reclassify stored answers when exclusion criteria change.
///
/// This is local arithmetic and never calls a model. A row is moved only when its
/// current folder still matches the folder predicted by the recorded criteria;
/// disagreement is treated as a hand move and left untouched. Missing or unknown
/// criteria are recorded without changing rows.
#[derive(Debug, PartialEq)]
struct Reclassified {
  /// Rows moved into the other folder.
  moved: usize,
  /// Rows left where a hand put them.
  hands: usize,
}

impl Reclassified {
  /// Format the reclassification counts for display.
  fn line(&self) -> String {
    format!(
      "criteria: {} rows reclassified · {} left alone (a hand decided \
       them, and the folder keeps their word)",
      self.moved, self.hands
    )
  }
}

/// Return counts only when reclassification changed or preserved a row.
fn reclassify(
  manifest: &Manifest,
  dirs: &Dirs,
  criteria: &Criteria,
  planned: &HashMap<String, Move>,
  dry_run: bool,
) -> Result<Option<Reclassified>> {
  let today = criteria.fingerprint();
  let recorded = manifest.meta(CRITERIA)?;
  if recorded.as_deref() == Some(today.as_str()) {
    return Ok(None);
  }
  let Some(before) =
    recorded.as_deref().and_then(Criteria::from_fingerprint)
  else {
    if !dry_run {
      manifest.set_meta(CRITERIA, &today)?;
    }
    return Ok(None);
  };
  let mut out = Reclassified { moved: 0, hands: 0 };
  for r in manifest.folder_rows()? {
    let Some(answers) =
      r.answers.as_deref().and_then(Answers::from_json)
    else {
      continue;
    };
    // Include planned moves when determining the row's current folder.
    let here = planned
      .get(r.src_path.as_str())
      .map(|mv| mv.folder)
      .or_else(|| Folder::of_status(r.status));
    let Some(here) = here else { continue };
    if place_for(decide::classify(&answers, &before)) != here {
      out.hands += 1;
      continue;
    }
    let now = decide::classify(&answers, criteria);
    let into = place_for(now);
    if into == here {
      continue;
    }
    out.moved += 1;
    if dry_run {
      continue;
    }
    // Keep the row pointed at the file actually moved, including collision variants.
    let dest = match r.out_path.as_deref() {
      Some(old) if Path::new(old).exists() => {
        rename_into(Path::new(old), dirs.dir_of(into))?
      }
      // Missing outputs are re-created under the new folder.
      Some(old) => dirs
        .dir_of(into)
        .join(Path::new(old).file_name().unwrap_or_default()),
      // Folder-only rows keep an empty output path.
      None => PathBuf::new(),
    };
    manifest.set_state(
      &r.src_path,
      into.status(),
      Some(now.as_str()),
      &dest.to_string_lossy(),
    )?;
  }
  if !dry_run {
    manifest.set_meta(CRITERIA, &today)?;
  }
  // Stay quiet when no rows moved or were preserved as hand decisions.
  Ok((out.moved + out.hands > 0).then_some(out))
}

/// Move a generated JPEG into `dir`, adding a numeric variant on name collision.
///
/// Return the actual destination so the manifest never points at another file.
fn rename_into(from: &Path, dir: &Path) -> Result<PathBuf> {
  let stem = from
    .file_stem()
    .map(|s| s.to_string_lossy().into_owned())
    .unwrap_or_default();
  let mut n = 1u32;
  loop {
    let path = dir.join(naming::variant(&stem, n));
    if !path.exists() {
      std::fs::rename(from, &path).with_context(|| {
        format!("moving {} to {}", from.display(), path.display())
      })?;
      return Ok(path);
    }
    n += 1;
  }
}

/// Refresh occasion membership after manifest or folder changes.
fn settle_occasions(manifest: &Manifest, cfg: &Config) -> Result<()> {
  let r = occasion::refresh(manifest, &cfg.occasions)?;
  // Leave any lost label renaming to the naming pass.
  let labels =
    occasion::label_note(r.dropped_labels, cfg.occasions.name);
  // Print only when rows changed or labels were dropped.
  if r.changed > 0 || !labels.is_empty() {
    println!(
      "occasions: {} over {} photos · {} rows changed{}{}",
      r.occasions,
      r.photos,
      r.changed,
      occasion::offset_note(r.offset, r.agreed),
      labels
    );
  }
  Ok(())
}

/// Generate missing occasion labels after captions are available.
fn name_occasions(
  manifest: &Manifest,
  cfg: &Config,
  writer: Option<&dyn Writer>,
) -> Result<()> {
  if !cfg.occasions.name {
    return Ok(());
  }
  // Direct callers must provide a writer when occasion naming is enabled.
  let Some(writer) = writer else {
    bail!(
      "[occasions].name is on with no writer: `ingest` takes one whenever \
       that key is on"
    );
  };
  let pass =
    occasion::name(manifest, writer, cfg.model.category_min)?;
  if !pass.is_quiet() {
    println!("{}", pass.line());
  }
  Ok(())
}

/// Stamp each keeper JPEG with the names of its duplicate rows.
///
/// Run after folder placement so clusters reflect current manifest state.
fn stamp_clusters(manifest: &Manifest, cfg: &Config) -> Result<()> {
  let pass = cluster::refresh(manifest, cfg.output.identity)?;
  if !pass.is_quiet() {
    println!("{}", pass.line());
  }
  Ok(())
}

/// Why a found file needs processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
  /// Nothing to do: the row's cache key matches the file and its state is terminal.
  Skip,
  /// The row is absent or its size or mtime cache key changed.
  Cache,
  /// Retry failed work or recreate a missing output.
  Work,
  /// The row has not answered every current question.
  Reask,
}

/// Whether a row with stored answers lacks any current question.
///
/// Rows without answers are excluded rather than queued indefinitely.
fn owes_answers(r: &Record) -> bool {
  r.answers
    .as_deref()
    .and_then(Answers::from_json)
    .is_some_and(|a| !a.covers_current())
}

/// Derive processing work and its cause from the row and file metadata.
#[cfg(test)]
fn cause(row: Option<&Record>, f: &Found) -> Cause {
  cause_with_model(row, f, true)
}

/// Judge-less runs do not reopen rows for newly added questions.
fn cause_with_model(
  row: Option<&Record>,
  f: &Found,
  model_configured: bool,
) -> Cause {
  let Some(r) = row else {
    // Let content-hash reconciliation handle unseen paths.
    return Cause::Cache;
  };
  let owed = match r.status {
    // A returning source is re-keyed; a missing output is re-created.
    Status::Gone => {
      return if output_present(r) {
        Cause::Cache
      } else {
        Cause::Work
      }
    }
    // Failed rows are retried on every run.
    Status::Error => true,
    // Retry unsupported rows when this build supports their recorded format,
    // or when that format is missing or unknown.
    Status::Unsupported => {
      match r.format.as_deref().and_then(Format::parse) {
        Some(f) => f.supported(),
        None => true,
      }
    }
    // Placed rows are reopened only for missing outputs or unanswered questions.
    Status::Placed => {
      // Changed thresholds use reclassification; only new questions reopen rows.
      if model_configured && owes_answers(r) {
        return Cause::Reask;
      }
      output_missing(r)
    }
    // Recreate missing exclusion outputs without reopening the decision.
    Status::Excluded => output_missing(r),
    // Remaining statuses are terminal; the assertion catches new nonterminal ones.
    other => {
      debug_assert!(
        other.is_terminal(),
        "`cause` has no arm for {other}, and it is not terminal"
      );
      false
    }
  };
  if owed {
    return Cause::Work;
  }
  // A changed cache key triggers hash reconciliation before any reprocessing.
  if r.size != f.size || r.mtime_ns != f.mtime_ns {
    Cause::Cache
  } else {
    Cause::Skip
  }
}

/// Test-only boolean form of [`cause`].
#[cfg(test)]
fn needs_processing(row: Option<&Record>, f: &Found) -> bool {
  cause(row, f) != Cause::Skip
}

/// Operator-facing explanation of a queued file's [`Cause`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
  /// No manifest row exists at this path.
  New,
  /// The row's size or mtime changed.
  CacheKey,
  /// A placed or excluded row is missing its JPEG.
  Refill,
  /// The row lacks answers to current questions.
  Reask,
  /// A failed or unsupported row is being retried.
  Retry,
  /// A source recorded as gone has returned.
  Returned,
}

impl Reason {
  /// Every reason, in the order [`QueueMix::line`] prints them.
  const ALL: [Reason; 6] = [
    Reason::New,
    Reason::CacheKey,
    Reason::Refill,
    Reason::Reask,
    Reason::Retry,
    Reason::Returned,
  ];

  /// Stable label used in queue summaries.
  fn label(self) -> &'static str {
    match self {
      Reason::New => "no row",
      Reason::CacheKey => "cache key moved",
      Reason::Refill => "missing JPEG",
      Reason::Reask => "new question",
      Reason::Retry => "retry",
      Reason::Returned => "source returned",
    }
  }

  /// Map a processing cause to its display reason, or skip the file.
  fn of(row: Option<&Record>, why: Cause) -> Option<Reason> {
    let Some(r) = row else {
      // Without a row there is no cache key to report.
      return (why != Cause::Skip).then_some(Reason::New);
    };
    match why {
      Cause::Skip => None,
      Cause::Reask => Some(Reason::Reask),
      // A returned source is more useful than its cache-key change.
      _ if r.status == Status::Gone => Some(Reason::Returned),
      Cause::Cache => Some(Reason::CacheKey),
      Cause::Work => Some(match r.status {
        Status::Error | Status::Unsupported => Reason::Retry,
        status => {
          debug_assert!(
            Folder::of_status(status).is_some(),
            "`cause` returned Work for a {status} row, and `Reason` has \
             no arm for a status that names no folder"
          );
          Reason::Refill
        }
      }),
    }
  }
}

/// The reasons a run's queue holds what it holds, counted.
#[derive(Debug, Default)]
struct QueueMix(Vec<(Reason, usize)>);

impl QueueMix {
  fn bump(&mut self, why: Reason) {
    match self.0.iter_mut().find(|(r, _)| *r == why) {
      Some((_, n)) => *n += 1,
      None => self.0.push((why, 1)),
    }
  }

  /// Count this reason, returning zero if it was not seen.
  fn count(&self, why: Reason) -> usize {
    self
      .0
      .iter()
      .find(|(r, _)| *r == why)
      .map(|(_, n)| *n)
      .unwrap_or(0)
  }

  /// Format queue totals in stable reason order.
  fn line(&self, queued: usize) -> String {
    let parts: Vec<String> = Reason::ALL
      .iter()
      .filter(|r| self.count(**r) > 0)
      .map(|r| format!("{} {}", self.count(*r), r.label()))
      .collect();
    format!("queued {queued}: {}", parts.join(" · "))
  }
}

/// Whether `path` names a nonempty output file.
///
/// Zero-byte files are treated as missing so they can be rewritten.
pub(crate) fn output_stands(path: &Path) -> bool {
  std::fs::metadata(path).is_ok_and(|md| md.len() > 0)
}

/// Whether a row names an output that is missing or empty.
///
/// Rows without an output path return `false`.
fn output_missing(r: &Record) -> bool {
  r.out_path
    .as_deref()
    .is_some_and(|p| !output_stands(Path::new(p)))
}

/// Whether a row names an output that exists and is nonempty.
fn output_present(r: &Record) -> bool {
  r.out_path
    .as_deref()
    .is_some_and(|p| output_stands(Path::new(p)))
}

/// Reconcile a found file with a row recorded under another path.
///
/// A move requires matching content and a vacated path inside a complete scan;
/// pending provenance may also be replaced. Matching filenames break ties between
/// duplicate rows. Relocation preserves the row and its metadata instead of
/// reclassifying it as a duplicate.
fn relocate(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  sha: &str,
  mine: Option<&Record>,
) -> Result<Moved> {
  /// Whether this status never owns an output file.
  fn owns_no_output(status: Status) -> bool {
    matches!(
      status,
      Status::DupExact | Status::DupNear | Status::Unsupported
    )
  }

  let rows = ctx.manifest.rows_for_sha(sha)?;
  if rows.is_empty() {
    return Ok(Moved::No);
  }
  let output_of = claimed_output;
  // Unsettled rows move too, so a later pass can recreate their outputs.
  let settled = |r: &Record, out: &Option<PathBuf>| {
    out.is_some() || owns_no_output(r.status)
  };

  // Refresh a settled row whose path is unchanged; later passes handle other rows.
  if let Some(row) = rows.iter().find(|r| r.src_path == key) {
    let out = output_of(row);
    if !settled(row, &out) {
      return Ok(Moved::No);
    }
    ctx.manifest.relocate(key, key, f.size, f.mtime_ns)?;
    ctx.counters.rekeyed.fetch_add(1, Ordering::Relaxed);
    return Ok(Moved::Done(out));
  }

  let name = Path::new(key).file_name();
  // Prefer rows with the same filename and an existing output.
  let claim = |r: &Record| -> u8 {
    let same =
      usize::from(Path::new(&r.src_path).file_name() == name);
    let file = usize::from(output_of(r).is_some());
    (same * 2 + file) as u8
  };
  let owner = rows
    .iter()
    .filter(|r| {
      provenance::is_pending(&r.src_path)
        || (ctx
          .scanned
          .iter()
          .any(|root| Path::new(&r.src_path).starts_with(root))
          && !Path::new(&r.src_path).exists())
    })
    .max_by_key(|r| claim(r));

  let Some(owner) = owner else {
    // Handle two files that traded paths as a pair.
    return traded_places(f, ctx, key, sha, mine, &rows);
  };
  let from = owner.src_path.as_str();
  let out = output_of(owner);
  if !ctx.manifest.relocate(from, key, f.size, f.mtime_ns)? {
    // Another worker won the rename; fall through to duplicate detection.
    return Ok(Moved::No);
  }
  {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    let phash = owner
      .phash
      .as_deref()
      .and_then(|h| u64::from_str_radix(h, 16).ok());
    idx.repoint(from, key, sha, phash);
  }
  ctx.counters.renamed.fetch_add(1, Ordering::Relaxed);
  if let Some(out) = &out {
    restamp(out, key, from, ctx);
  }
  Ok(if settled(owner, &out) {
    Moved::Done(out)
  } else {
    Moved::Renamed(Box::new(owner.clone()))
  })
}

/// Return the row's output path only while its file is nonempty.
fn claimed_output(r: &Record) -> Option<PathBuf> {
  r.out_path
    .as_deref()
    .filter(|p| !p.is_empty())
    .map(Path::new)
    .filter(|p| output_stands(p))
    .map(Path::to_path_buf)
}

/// Read the walk's `(size, mtime_ns)` cache key from disk.
fn cache_key_of(path: &Path) -> Option<(i64, i64)> {
  let md = std::fs::metadata(path).ok()?;
  let ns = md
    .modified()
    .ok()
    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    .map(|d| d.as_nanos() as i64)?;
  Some((md.len() as i64, ns))
}

/// Update a relocated JPEG's embedded provenance after its source path changes.
fn restamp(out: &Path, key: &str, from: &str, ctx: &Ctx<'_>) {
  match provenance::retitle(out, key) {
    Ok(renamed) => {
      if renamed.wrote {
        ctx.counters.restamped.fetch_add(1, Ordering::Relaxed);
        // Retitling can change the packet and therefore the output size.
        if let Some(bytes) = renamed.bytes {
          if let Err(error) = ctx.manifest.set_out_bytes(key, bytes) {
            eprintln!(
              "restamped {} for {key} but could not record its \
               size: {error:#}",
              out.display()
            );
          }
        }
      }
      // Warn if retitling omitted packet fields such as captions.
      if !renamed.dropped.is_empty() {
        eprintln!(
          "retitled {} to {key} and left out {}; the file will not \
           match the manifest until it is re-encoded",
          out.display(),
          provenance::omitted(&renamed.dropped)
        );
      }
    }
    Err(error) => eprintln!(
      "renamed {from} to {key} but could not rewrite what {} says \
       about it: {error:#}; `rebuild --dry-run` will report it as \
       disagreeing until it is re-encoded",
      out.display()
    ),
  }
}

/// Reconcile two source files that traded paths.
///
/// The trade is allowed only when both rows own outputs, their recorded hashes
/// contradict the files at their paths, the other row is inside a complete scan,
/// and the other file's content matches the first row's recorded hash. Both rows
/// and the dedup index are updated in one transaction; stale-hash writes are
/// recognized as work already completed by another worker.
fn traded_places(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  sha: &str,
  mine: Option<&Record>,
  rows: &[Record],
) -> Result<Moved> {
  // This row must contradict the file currently at its path.
  let (Some(mine), Some(stored)) =
    (mine, mine.and_then(|r| r.sha256.as_deref()))
  else {
    return Ok(Moved::No);
  };
  if stored == sha {
    return Ok(Moved::No);
  }
  let Some(mine_out) = claimed_output(mine) else {
    return Ok(Moved::No);
  };

  // The other claimant must remain in a scanned root with its own output.
  let Some(other) = rows.iter().find(|r| {
    let p = Path::new(&r.src_path);
    r.src_path != key
      && ctx.scanned.iter().any(|root| p.starts_with(root))
      && p.exists()
      && claimed_output(r).is_some()
  }) else {
    return Ok(Moved::No);
  };
  let other_path = Path::new(&other.src_path);

  // Verify that the other file contains this row's recorded content.
  let Ok(bytes) = std::fs::read(other_path) else {
    return Ok(Moved::No);
  };
  if provenance::hex(&Sha256::digest(&bytes)) != stored {
    return Ok(Moved::No);
  }
  let Some((other_size, other_mtime)) = cache_key_of(other_path)
  else {
    return Ok(Moved::No);
  };

  // Recheck both hashes in the exchange transaction to avoid trading twice.
  if !ctx.manifest.exchange(
    key,
    &other.src_path,
    (f.size, f.mtime_ns),
    (other_size, other_mtime),
    stored,
    sha,
  )? {
    return already_traded(ctx, key, sha);
  }

  // Update both hash-to-path claims with the exchanged rows.
  let hash = |h: Option<&String>| {
    h.and_then(|h| u64::from_str_radix(h, 16).ok())
  };
  {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    idx.swap_paths(
      key,
      &other.src_path,
      stored,
      hash(mine.phash.as_ref()),
      sha,
      hash(other.phash.as_ref()),
    );
  }
  ctx.counters.renamed.fetch_add(2, Ordering::Relaxed);
  // Both packets name a source that has just moved, and each names the *other*
  // one's now.
  restamp(&mine_out, &other.src_path, key, ctx);
  if let Some(other_out) = claimed_output(other) {
    restamp(&other_out, key, &other.src_path, ctx);
  }
  Ok(Moved::Exchanged)
}

/// Recognize a pair exchange completed by another worker.
///
/// Return the existing output when the row now matches; otherwise report no move.
fn already_traded(
  ctx: &Ctx<'_>,
  key: &str,
  sha: &str,
) -> Result<Moved> {
  let now = ctx.manifest.get(key)?;
  let settled = now
    .as_ref()
    .filter(|r| r.sha256.as_deref() == Some(sha))
    .and_then(claimed_output);
  Ok(match settled {
    Some(out) => Moved::Done(Some(out)),
    None => Moved::No,
  })
}

/// What rule 2 did with a file.
enum Moved {
  /// Nothing provable moved: the file needs the work it was queued for.
  No,
  /// The row was fully reconciled, with any existing output preserved.
  Done(Option<PathBuf>),
  /// Two rows and their outputs were exchanged; no output is ours to delete.
  Exchanged,
  /// The row moved but still owes an output; carry its preserved decision forward.
  Renamed(Box<Record>),
}

fn process_file(f: &Found, ctx: &Ctx<'_>, cause: Cause) {
  let key = f.path.to_string_lossy().into_owned();
  if let Err(error) = try_process(f, ctx, &key, cause) {
    ctx.counters.errors.fetch_add(1, Ordering::Relaxed);
    // Remove this attempt's claims; restore stored hashes only with a live output.
    {
      let kept = ctx
        .manifest
        .get(&key)
        .ok()
        .flatten()
        .filter(|r| claimed_output(r).is_some());
      let mut idx =
        ctx.index.lock().unwrap_or_else(|e| e.into_inner());
      idx.sha.retain(|_, path| *path != key);
      idx.near.retain(|(_, path)| *path != key);
      if let Some(r) = kept {
        if let Some(sha) = r.sha256 {
          // Preserve the first live claim for these hashes.
          idx.sha.entry(sha).or_insert_with(|| key.clone());
        }
        if let Some(hex) = r
          .phash
          .as_deref()
          .and_then(|h| u64::from_str_radix(h, 16).ok())
        {
          idx.near.push((hex, key.clone()));
        }
      }
    }
    // Preserve any earlier output path when recording the failure.
    let rec = Record {
      src_path: key.clone(),
      size: f.size,
      mtime_ns: f.mtime_ns,
      status: Status::Error,
      error: Some(format!("{:#}", error)),
      ..Default::default()
    };
    if let Err(me) = ctx.manifest.mark_error(&rec) {
      eprintln!(
        "manifest write failed for {}: {me:#}",
        f.path.display()
      );
    }
    eprintln!("error processing {}: {:#}", f.path.display(), error);
  }
}

/// Process one file, preserving its previous output until replacement succeeds.
fn try_process(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  cause: Cause,
) -> Result<Option<PathBuf>> {
  let row = ctx.manifest.get(key)?;
  // Reuse an existing output name, including an empty file awaiting a refill.
  let previous = row
    .as_ref()
    .and_then(|r| r.out_path.clone())
    .filter(|p| Path::new(p).exists());
  let placed = process_one(
    f,
    ctx,
    key,
    previous.as_deref(),
    row.as_ref(),
    cause,
  )?;
  if let Some(old) = &previous {
    let stale = match &placed {
      // A replacement under another name makes the old output stale.
      Placed::Ours(out) => out.as_path() != Path::new(old),
      // Duplicates and unsupported formats also leave the old output stale.
      Placed::Nothing => true,
      // Another row now owns this output.
      Placed::NotOurs => false,
    };
    // Never delete an output still claimed by another manifest row, even if a
    // concurrent worker made this attempt look stale.
    if stale {
      let claimed = ctx
        .manifest
        .output_claimed(old, key)
        // Fail closed when manifest state cannot be read.
        .unwrap_or(true);
      if !claimed {
        let _ = std::fs::remove_file(old);
      }
    }
  }
  Ok(match placed {
    Placed::Ours(out) => Some(out),
    Placed::Nothing | Placed::NotOurs => None,
  })
}

/// Describe an attempt's output and whether an earlier JPEG may be removed.
enum Placed {
  /// This attempt produced or retained this photo's JPEG.
  Ours(PathBuf),
  /// No output was produced, such as for a duplicate or unsupported format.
  Nothing,
  /// Another row now owns the previous JPEG.
  NotOurs,
}

/// Process one file using stored decisions where possible.
///
/// `previous` is an existing output that may be reused. Relocation may replace
/// `row` with the row moved onto this path.
fn process_one(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  previous: Option<&str>,
  row: Option<&Record>,
  cause: Cause,
) -> Result<Placed> {
  let format = decode::format_for_ext(&f.path)
    .context("unrecognized photo format")?;

  // Record unsupported formats before reading or hashing the source.
  if !format.supported() {
    // Preserve existing outputs and decisions when this build lacks a decoder.
    if let Some(previous) = previous {
      return Ok(Placed::Ours(previous.into()));
    }
    let rec = Record {
      src_path: key.into(),
      size: f.size,
      mtime_ns: f.mtime_ns,
      format: Some(format.as_str().into()),
      status: Status::Unsupported,
      ..Default::default()
    };
    ctx.manifest.upsert(&rec)?;
    ctx.counters.unsupported.fetch_add(1, Ordering::Relaxed);
    return Ok(Placed::Nothing);
  }

  let bytes = match std::fs::read(&f.path) {
    Ok(bytes) => {
      ctx.sources.read_ok();
      bytes
    }
    Err(error) => {
      ctx.sources.read_failed();
      return Err(error)
        .with_context(|| format!("reading {}", f.path.display()));
    }
  };
  let sha = provenance::hex(&Sha256::digest(&bytes));

  // Content-hash relocation must precede decoding or model work.
  let renamed = if cause == Cause::Cache {
    match relocate(f, ctx, key, &sha, row)? {
      Moved::Done(out) => {
        return Ok(match out {
          Some(out) => Placed::Ours(out),
          None => Placed::Nothing,
        })
      }
      // An exchanged output belongs to the other source and must be preserved.
      Moved::Exchanged => return Ok(Placed::NotOurs),
      // A relocated row with no output still needs one written.
      Moved::Renamed(r) => Some(r),
      Moved::No => None,
    }
  } else {
    None
  };
  // Prefer the relocated row so existing decisions survive a path change.
  let answering = renamed.as_deref().or(row);

  // Refuse an exact-duplicate verdict when the file contradicts the row's recorded
  // bytes and still has an output; near duplicates remain allowed after edits.
  // With no recorded hash there is no contradiction to detect.
  let not_my_bytes: Option<&str> =
    match (previous, row.and_then(|r| r.sha256.as_deref())) {
      (Some(old), Some(stored)) if stored != sha => Some(old),
      _ => None,
    };

  // Reserve the hash under the lock and ignore self-references from reprocessing.
  let exact_of = {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    idx
      .sha
      .insert(sha.clone(), key.to_string())
      .filter(|other| other != key)
  };
  if let Some(other) = exact_of {
    if let Some(old) = not_my_bytes {
      bail!(
        "{key} holds the bytes the manifest keys at {other}, while its own row \
         still stands behind {old}: two files disagree about that name and this \
         run will not guess which photo owns it. Nothing was moved or deleted — \
         both keep their JPEGs, their answers and their rows — and every run \
         says so until the file standing at one of the two names is the one its \
         row was written from. `stats` lists it with this reason; `rebuild` \
         cannot settle it either, because a rebuilt row takes its path out of \
         that same packet."
      );
    }
    let rec = Record {
      src_path: key.into(),
      size: f.size,
      mtime_ns: f.mtime_ns,
      sha256: Some(sha),
      status: Status::DupExact,
      near_of: Some(other),
      ..Default::default()
    };
    ctx.manifest.upsert(&rec)?;
    ctx.counters.dup_exact.fetch_add(1, Ordering::Relaxed);
    return Ok(Placed::Nothing);
  }

  let decoded =
    decode::decode(&f.path, &bytes, ctx.cfg.output.long_side)?;
  // Apply the size floor before resizing to `long_side`.
  let (w, h_px) = decoded.size;
  // Share the size-floor rule and its user-facing explanation.
  let floor_note = ctx.cfg.output.floor_note(w, h_px);
  let too_small = floor_note.is_some();

  let img = decoded.image;
  let h = phash::phash(&img);
  let phash_hex = format!("{h:016x}");

  // Find near duplicates atomically; undersized photos stay out of the index.
  let near = if too_small {
    None
  } else {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    let best = idx
      .near
      .iter()
      .filter(|(_, other)| other != key)
      .map(|(p, s)| (phash::hamming(h, *p), s.clone()))
      .min_by_key(|(d, _)| *d);
    // Replace this photo's previous perceptual hash on reprocessing.
    idx.near.retain(|(_, other)| other != key);
    idx.near.push((h, key.to_string()));
    let near = best.filter(|(d, _)| {
      (*d as u64) <= ctx.cfg.dedup.near_threshold as u64
    });
    drop(idx);
    if let Some((dist, src)) = &near {
      if ctx.cfg.dedup.near == NearPolicy::Skip {
        let rec = Record {
          src_path: key.into(),
          size: f.size,
          mtime_ns: f.mtime_ns,
          sha256: Some(sha),
          phash: Some(phash_hex),
          format: Some(format.as_str().into()),
          taken_at: None,
          status: Status::DupNear,
          decision: None,
          answers: None,
          near_of: Some(src.clone()),
          near_dist: Some(*dist as i64),
          out_path: None,
          out_bytes: 0,
          error: None,
          ..Default::default()
        };
        ctx.manifest.upsert(&rec)?;
        ctx.counters.dup_near.fetch_add(1, Ordering::Relaxed);
        return Ok(Placed::Nothing);
      }
      // `NearPolicy::Keep` still places and records the near duplicate.
    }
    near
  };

  let jpeg = encode_jpeg(&img, ctx.cfg.output.quality)?;
  // Generate a refillable thumbnail for every output folder; failure is nonfatal.
  let thumb = match ctx.thumbs {
    Some(sink) if sink.live() => {
      match thumbs::encode(img, &ctx.cfg.thumbs) {
        Ok(small) => Some(small),
        Err(error) => {
          eprintln!("no thumbnail for {key}: {error:#}");
          None
        }
      }
    }
    _ => None,
  };

  let stamp = naming::stamp(
    decoded
      .exif_date
      .as_deref()
      .and_then(naming::normalize_exif),
    f.mtime_ns,
  );
  let stem = naming::output_stem(&stamp, h);
  let taken_at = naming::taken_at(&stamp);

  let mut prov = provenance::Provenance {
    fmt: Some(format.as_str().into()),
    size: Some(f.size),
    mtime_ns: Some(f.mtime_ns),
    width: Some(w as i64),
    height: Some(h_px as i64),
    sha256: Some(sha.clone()),
    phash: if too_small {
      None
    } else {
      Some(phash_hex.clone())
    },
    taken: Some(taken_at.clone()),
    identity: ctx.cfg.output.identity.identity(&f.path),
    alt: ctx.manifest.caption_of(key)?,
    ..Default::default()
  };

  // Re-render only matching content; `Reask` discards stale answers. Reusing the
  // stored folder and decision preserves hand-made exclusions.
  let stored =
    answering.filter(|r| r.sha256.as_deref() == Some(sha.as_str()));
  let hash_changed = answering.is_some_and(|r| {
    r.sha256
      .as_deref()
      .is_some_and(|old| !old.is_empty() && old != sha.as_str())
  });
  let re_render: Option<(&Record, Folder)> = match cause {
    Cause::Reask => None,
    _ => stored.and_then(|r| {
      let folder = Folder::of_status(r.status).or_else(|| {
        if r.status == Status::Error {
          ctx.folder_of_output(r)
        } else {
          None
        }
      })?;
      Some((r, folder))
    }),
  };
  let (folder, decision, answers, note) = if too_small {
    // Size-floor exclusions have no model decision or probabilities.
    (Folder::Exclude, None, None, floor_note)
  } else if let Some((r, folder)) = re_render {
    (
      folder,
      r.decision.clone(),
      r.answers.as_deref().and_then(Answers::from_json),
      None,
    )
  } else if ctx.judge.is_none()
    && answering.is_some_and(|r| {
      (r.decision.is_some() || r.answers.is_some()) && !hash_changed
    })
  {
    // A changed hash is a new photo. Otherwise, without a safe folder, a
    // stored decision cannot be distinguished from a hand veto; leave it alone.
    bail!(
      "cannot safely reprocess {key} without a decision model; \
       its existing decision will be left for a model-enabled run"
    );
  } else if let Some(judge) = ctx.judge {
    // Build the model prompt without embedded source provenance.
    let prompt = Prompt::photo(&jpeg)
      .context("asking the model about a photo")?;
    // Count requests before awaiting the reply, including timeouts.
    ctx.counters.asked.fetch_add(1, Ordering::Relaxed);
    let a = match judge.ask(&prompt) {
      Ok(a) => {
        ctx.health.answered();
        a
      }
      // Update the failure streak and propagate the model error.
      Err(e) => {
        ctx.health.went_unanswered();
        return Err(e);
      }
    };
    let d = decide::classify(&a, ctx.criteria);
    (place_for(d), Some(d.as_str().to_string()), Some(a), None)
  } else {
    // Keep without a model and mark the row for a later model-configured run.
    (
      Folder::Final,
      Some(Decision::Keep.as_str().to_string()),
      Some(Answers::default()),
      None,
    )
  };
  // Add answers now that the decision is available.
  prov.answers = answers.as_ref().map(|a| a.to_json());

  let on_disk = stamped(&jpeg, &prov, &f.path);
  // Claim the output name and stage bytes under a `.part` extension.
  let (out_path, tmp) = stage_output(
    ctx.dir_of(folder),
    previous,
    &stem,
    &on_disk,
    ctx.claimed,
  )?;
  let out_bytes = on_disk.len() as i64;

  let rec = Record {
    src_path: key.into(),
    size: f.size,
    mtime_ns: f.mtime_ns,
    sha256: Some(sha),
    // Undersized photos do not participate in perceptual deduplication.
    phash: if too_small { None } else { Some(phash_hex) },
    format: Some(format.as_str().into()),
    taken_at: Some(taken_at),
    status: folder.status(),
    decision: decision.clone(),
    answers: answers.map(|a| a.to_json()),
    near_of: near.as_ref().map(|(_, s)| s.clone()),
    near_dist: near.as_ref().map(|(d, _)| *d as i64),
    out_path: Some(out_path.to_string_lossy().into_owned()),
    out_bytes,
    error: note,
    // Leave captions unchanged during re-encoding.
    ..Default::default()
  };
  // Write the row before publishing the JPEG so interruptions leave recoverable state.
  ctx.manifest.upsert(&rec)?;
  place_output(&tmp, &out_path)?;

  // Write the thumbnail under the final output name after the JPEG is published.
  if let (Some(sink), Some(small)) = (ctx.thumbs, thumb.as_deref()) {
    sink.write(&out_path, small);
  }

  ctx.counters.wrote.fetch_add(1, Ordering::Relaxed);
  if too_small {
    ctx.counters.too_small.fetch_add(1, Ordering::Relaxed);
  }
  // Count placement by folder, keeping size-floor exclusions separate.
  match (folder, too_small) {
    (Folder::Final, _) => {
      ctx.counters.keepers.fetch_add(1, Ordering::Relaxed);
    }
    (Folder::Exclude, false) => {
      ctx.counters.exclusions.fetch_add(1, Ordering::Relaxed);
    }
    (Folder::Exclude, true) => {}
  }
  Ok(Placed::Ours(out_path))
}

/// Map a decision to its output folder.
fn place_for(decision: Decision) -> Folder {
  match decision {
    Decision::Keep => Folder::Final,
    Decision::Exclude => Folder::Exclude,
  }
}

/// Encode an image as JPEG bytes at `quality`.
pub(crate) fn encode_jpeg(
  img: &RgbImage,
  quality: u8,
) -> Result<Vec<u8>> {
  let mut buf = Vec::new();
  let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
  enc.encode_image(img).context("JPEG encoding")?;
  Ok(buf)
}

/// Add provenance to JPEG bytes without letting metadata failures block placement.
fn stamped(
  jpeg: &[u8],
  prov: &provenance::Provenance,
  src: &Path,
) -> Vec<u8> {
  let block = match prov.to_exif() {
    Ok(block) => block,
    Err(error) => {
      eprintln!(
        "no provenance in {}: {error:#}; writing the photo unstamped",
        src.display()
      );
      return jpeg.to_vec();
    }
  };
  if !block.dropped.is_empty() {
    eprintln!(
      "provenance for {} left out {}",
      src.display(),
      provenance::omitted(&block.dropped)
    );
  }
  match provenance::splice_app1(jpeg, &block.tiff) {
    Ok(stamped) => stamped,
    Err(error) => {
      eprintln!(
        "could not stamp {}: {error:#}; writing the photo unstamped",
        src.display()
      );
      jpeg.to_vec()
    }
  }
}

/// Claim an output name and stage its bytes under a `.part` extension.
fn stage_output(
  dir: &Path,
  previous: Option<&str>,
  stem: &str,
  jpeg: &[u8],
  claimed: &Mutex<HashSet<String>>,
) -> Result<(PathBuf, PathBuf)> {
  let out_path = claim_output_name(dir, stem, previous, claimed);
  let tmp = out_path.with_extension("jpg.part");
  std::fs::write(&tmp, jpeg)
    .with_context(|| format!("writing {}", tmp.display()))?;
  Ok((out_path, tmp))
}

/// Publish staged bytes after the manifest row names their destination.
fn place_output(tmp: &Path, out_path: &Path) -> Result<()> {
  std::fs::rename(tmp, out_path)
    .with_context(|| format!("placing {}", out_path.display()))?;
  Ok(())
}

/// Pick an unused output name, reusing this source's previous name when possible.
///
/// Names claimed by other workers in this run are also excluded.
fn claim_output_name(
  dir: &Path,
  stem: &str,
  previous: Option<&str>,
  claimed: &Mutex<HashSet<String>>,
) -> PathBuf {
  let mut claimed = claimed.lock().unwrap_or_else(|e| e.into_inner());
  let mut n = 1u32;
  loop {
    let name = naming::variant(stem, n);
    let path = dir.join(&name);
    let already_ours =
      previous.is_some_and(|old| old == path.as_os_str());
    if already_ours || (!claimed.contains(&name) && !path.exists()) {
      claimed.insert(name);
      return path;
    }
    n += 1;
  }
}

#[cfg(test)]
mod tests {
  /// Step 3: one library, driven end to end. In its own file because it spans the
  /// whole crate — the walk, the folders, both models and the rebuild that is the
  /// point of all of it — rather than one module.
  mod scenario;

  use super::*;
  use crate::backfill;
  use crate::config::{Paths, Workers};
  use crate::dirs::{Dirs, Folder, THUMBS};
  use crate::manifest::{Listing, Occasion, UnreadableRow};
  use crate::model::{FakeJudge, FakeWriter};
  use crate::provenance::{Identity, IdentityForm};
  use crate::rebuild::{self, Finding};
  use rusqlite::Connection;
  use std::fs::{FileTimes, OpenOptions};
  use std::time::{Duration, SystemTime, UNIX_EPOCH};

  /// Makes one temp dir per call, so no two tests can share a tree.
  static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

  /// The one flag there is now: a run that writes. Every other behaviour step 7 used
  /// to take from a flag comes out of the library and the config instead, so a test
  /// that wants one says so by changing a row or a `[model]` key rather than by
  /// naming an option — which is the whole point of the step, and it means the queue
  /// cannot be driven one way by a flag and another way by the state.
  const OFF: Options = Options { dry_run: false };
  /// The same run, priced and not run: reads everything, writes nothing.
  const DRY: Options = Options { dry_run: true };

  /// `photo-collect rebuild --dry-run`: the folders, the rows and the packets
  /// compared, and nothing written. What the `check` command was, now that one
  /// command reads the library and reports it.
  fn reported(cfg: &Config, db: &Path) -> rebuild::Report {
    rebuild::run(
      cfg,
      db,
      rebuild::Options {
        dry_run: true,
        ..Default::default()
      },
      // A report writes nothing, so it has nothing to name and nobody to ask.
      None,
    )
    .unwrap()
  }

  /// The findings a report made, narrowed to the ones a test is about. Each named
  /// helper below is that one function with a pattern on it: a dry run reports a single
  /// mixed list, and a test about one kind of disagreement wants one kind out of it.
  fn of<T>(
    report: &rebuild::Report,
    pick: impl Fn(&Finding) -> Option<T>,
  ) -> Vec<T> {
    report.findings.iter().filter_map(pick).collect()
  }

  fn moved_of(report: &rebuild::Report) -> Vec<(String, Folder)> {
    of(report, |f| match f {
      Finding::Moved { src, folder, .. } => {
        Some((src.clone(), *folder))
      }
      _ => None,
    })
  }

  fn missing_of(report: &rebuild::Report) -> Vec<String> {
    of(report, |f| match f {
      Finding::Missing { src } => Some(src.clone()),
      _ => None,
    })
  }

  fn orphans_of(report: &rebuild::Report) -> Vec<PathBuf> {
    of(report, |f| match f {
      Finding::Orphan { out } => Some(out.clone()),
      _ => None,
    })
  }

  fn disagrees_of(
    report: &rebuild::Report,
  ) -> Vec<(PathBuf, String, Vec<&'static str>)> {
    of(report, |f| match f {
      Finding::Disagrees { out, src, claims } => {
        Some((out.clone(), src.clone(), claims.clone()))
      }
      _ => None,
    })
  }

  fn unstamped_of(report: &rebuild::Report) -> Vec<PathBuf> {
    of(report, |f| match f {
      Finding::Unstamped { out } => Some(out.clone()),
      _ => None,
    })
  }

  fn unreadable_of(
    report: &rebuild::Report,
  ) -> Vec<(PathBuf, String)> {
    of(report, |f| match f {
      Finding::Unreadable { out, why } => {
        Some((out.clone(), why.clone()))
      }
      _ => None,
    })
  }

  fn unfiled_of(report: &rebuild::Report) -> Vec<(String, Folder)> {
    of(report, |f| match f {
      Finding::Unfiled { src, folder } => {
        Some((src.clone(), *folder))
      }
      _ => None,
    })
  }

  fn unread_rows_of(
    report: &rebuild::Report,
  ) -> Vec<(String, String)> {
    of(report, |f| match f {
      Finding::UnreadRow { src, status } => {
        Some((src.clone(), status.clone()))
      }
      _ => None,
    })
  }

  /// A run whose model finds every photo worth keeping — [`keep_everything`] with no
  /// flags. The tests below are about the walk, the dedup index and the encoder, and
  /// the judge is here because a photo needs an answer before it has a folder to stand
  /// in, and `run` requires a model to ask.
  fn kept(cfg: &Config, state_path: &Path) -> Result<Summary> {
    keep_everything(cfg, OFF, state_path)
  }

  fn found(size: i64, mtime: i64) -> Found {
    Found {
      path: "/x/a.jpg".into(),
      size,
      mtime_ns: mtime,
    }
  }

  fn row(status: Status, size: i64, mtime: i64) -> Record {
    Record {
      src_path: "/x/a.jpg".into(),
      size,
      mtime_ns: mtime,
      status,
      ..Default::default()
    }
  }

  #[test]
  fn new_files_are_processed() {
    assert!(needs_processing(None, &found(1, 1)));
  }

  /// The transition table in one place: every status, and what the queue makes of
  /// the file when its JPEG is there and when it is not.
  ///
  /// The shape *is* the rule, and until now it was only implied — `gone` is the
  /// one row that is never `Skip` (a source that came back is always somebody's
  /// question, and the only question left is whether the bytes did), and the rows
  /// that say `Skip` with their JPEG in place are exactly the terminal ones. That
  /// last sentence is the assertion at the bottom, read out of the table rather than
  /// written beside the enum, which is what makes the type and the machine argue
  /// instead of drift.
  ///
  /// There is no flag axis, and that is the point: an earlier version of this table
  /// had one column per flag that could reopen a decided photo, and every column was
  /// a *choice the operator had to remember to make*. Now `error` is owed in every
  /// row, and the one thing that can still send a placed photo back to the model is a
  /// gap in its own answers — which is a fact about the row rather than a column
  /// here, so it gets a test of its own
  /// (`a_placed_row_whose_answers_predate_the_questions_goes_back`).
  ///
  /// Read `excluded` next to `placed` and the row this plan turns on is visible:
  /// both have their JPEG, both are left alone; both have lost it, both are owed
  /// one. A threshold that moved is not on this table either: that is the
  /// reclassification pass, and it moves rows without the queue ever seeing them.
  #[test]
  fn the_queue_table_answers_every_status() {
    let dir = TempDir::new("cause");
    let present = dir.0.join("a.jpg");
    std::fs::write(&present, b"a jpeg").unwrap();
    let missing = dir.0.join("not-here.jpg");
    // Whether this build can decode what a row recorded as undecodable is a
    // fact about the binary rather than about the library, so the expectation
    // asks the same question `cause` asks — of the row's `format`, below —
    // instead of hard-coding one answer.
    let heic = if Format::Heic.supported() {
      Cause::Work
    } else {
      Cause::Skip
    };
    let table: Vec<(Status, Cause, Cause)> = vec![
      // A keeper that has its JPEG is finished; one that has lost it is not,
      // because outputs get moved and deleted by hand and `placed` has no other
      // way to notice.
      (Status::Placed, Cause::Skip, Cause::Work),
      (Status::DupExact, Cause::Skip, Cause::Skip),
      (Status::DupNear, Cause::Skip, Cause::Skip),
      (Status::Unsupported, heic, heic),
      // A failed target is a missing target: owed on every run, because there is
      // nothing on the row to retry *from* and no flag worth trusting somebody to
      // remember at three in the morning.
      (Status::Error, Cause::Work, Cause::Work),
      // `gone` is the row that answers about the *source*: a JPEG that survived
      // is re-keyed by a hash, and one that went missing with the source is owed
      // a re-encode whatever the cache key says.
      (Status::Gone, Cause::Cache, Cause::Work),
      // Terminal in the sense that its answer stands, and live in the sense that
      // its file is a target: `exclude/` is the record of what is out.
      (Status::Excluded, Cause::Skip, Cause::Work),
    ];

    let at = |status: Status, out: &Path| Record {
      src_path: "/x/a.jpg".into(),
      size: 1,
      mtime_ns: 1,
      status,
      // `unsupported` is the one status whose answer depends on which
      // decoders are in this binary, and the column it asks about is
      // `format`. Every other status leaves it NULL, as the run does.
      format: (status == Status::Unsupported)
        .then(|| Format::Heic.to_string()),
      // Decided, because `placed` is also being tested for the JPEG that is
      // not there, and a row with nothing on either side of it would blur the
      // two. No `answers`, which is the ordinary row's shape for the purposes
      // of this table: nothing was asked of it that it has not already said.
      decision: Some(Decision::Keep.as_str().into()),
      out_path: Some(out.to_string_lossy().into_owned()),
      ..Default::default()
    };
    for (status, with_jpeg, without) in &table {
      for (want, out, said) in [
        (with_jpeg, present.as_path(), "still"),
        (without, missing.as_path(), "no longer"),
      ] {
        let row = at(*status, out);
        assert_eq!(
          cause(Some(&row), &found(1, 1)),
          *want,
          "a {status} row whose jpeg is {said} on disk"
        );
      }
    }

    // The invariant, read out of the table above. `unsupported` is set aside on
    // purpose, and the reason is worth the sentence: in a build without the
    // decoder it skips and is still not terminal, because what repays it is a
    // different binary rather than a different run.
    let mut from_the_table: Vec<&str> = table
      .iter()
      .filter(|(status, with_jpeg, _)| {
        *status != Status::Unsupported && *with_jpeg == Cause::Skip
      })
      .map(|(s, ..)| s.as_str())
      .collect();
    let mut from_the_type: Vec<&str> = Status::ALL
      .iter()
      .filter(|s| s.is_terminal())
      .map(|s| s.as_str())
      .collect();
    // Compared sorted. Terminality is a set property, and a table reordered to read
    // better is not the queue disagreeing with the type — an assertion that fails
    // over the order would report the rule broken when only the prose moved.
    from_the_table.sort_unstable();
    from_the_type.sort_unstable();
    assert_eq!(
      from_the_table, from_the_type,
      "`is_terminal` and the queue have to agree about which photos a run \
       leaves alone: the table says {from_the_table:?}, the type says \
       {from_the_type:?}"
    );
  }

  /// The same queue read a second way: the reason a run prints, rather than the
  /// [`Cause`] its cascade acts on.
  ///
  /// The line a person decides "let it finish, or the config is wrong" from, so the
  /// mapping earns the same table as `cause` — and the table is driven by `cause`
  /// itself rather than by restated expectations, because the two are one decision
  /// read by two readers. The failure this guards is the summary and the front of
  /// the run saying different things about the same photo.
  ///
  /// Every row uses a *stale* cache key (`found(2, 2)` against a size-1, mtime-1
  /// row) so nothing lands on `Skip` and the whole mapping is visible. What each
  /// status owes, JPEG present and JPEG gone, comes from the table above; what is
  /// pinned here is the reading of it an operator gets — that a folder emptied by
  /// hand prints as `missing JPEG` rather than as the `retry` of a library nobody
  /// can finish, and that a retired row's news is `source returned` rather than
  /// `cache key moved`. Which of these actually costs a request is a fact about the
  /// content hash as much as about the reason, so it is pinned where the model is
  /// faked: `touching_a_source_re_keys_it_rather_than_re_encoding_it` and
  /// `a_deleted_exclusion_is_written_and_its_neighbour_left_alone`.
  #[test]
  fn every_queued_file_has_exactly_one_reason() {
    let dir = TempDir::new("reason");
    let present = dir.0.join("a.jpg");
    std::fs::write(&present, b"a jpeg").unwrap();
    let missing = dir.0.join("not-here.jpg");
    let heic = if Format::Heic.supported() {
      Reason::Retry
    } else {
      Reason::CacheKey
    };
    let at = |status: Status, out: &Path| Record {
      src_path: "/x/a.jpg".into(),
      size: 1,
      mtime_ns: 1,
      status,
      format: (status == Status::Unsupported)
        .then(|| Format::Heic.to_string()),
      decision: Some(Decision::Keep.as_str().into()),
      out_path: Some(out.to_string_lossy().into_owned()),
      ..Default::default()
    };
    // `(status, queued-for with its jpeg standing, queued-for with it gone)`.
    let table: Vec<(Status, Reason, Reason)> = vec![
      // A keeper that lost its file is re-rendered out of its own answers, so the
      // run pays for an encode and nothing else. A keeper whose key moved pays for
      // one `UPDATE`.
      (Status::Placed, Reason::CacheKey, Reason::Refill),
      (Status::DupExact, Reason::CacheKey, Reason::CacheKey),
      (Status::DupNear, Reason::CacheKey, Reason::CacheKey),
      (Status::Unsupported, heic, heic),
      // A failure has nothing on the row to retry from, so it is the one shape
      // that is always owed a question.
      (Status::Error, Reason::Retry, Reason::Retry),
      // `gone` reads as the source coming back whether or not its key also moved:
      // that is the news, and it is the reason checked ahead of `Cause::Cache`.
      (Status::Gone, Reason::Returned, Reason::Returned),
      // An exclusion is a folder's row like any other, and a refill reads its own
      // word off itself — a hand's veto included.
      (Status::Excluded, Reason::CacheKey, Reason::Refill),
    ];
    for (status, with, without) in &table {
      for (want, out, said) in [
        (with, present.as_path(), "standing"),
        (without, missing.as_path(), "gone"),
      ] {
        let row = at(*status, out);
        assert_eq!(
          Reason::of(Some(&row), cause(Some(&row), &found(2, 2))),
          Some(*want),
          "a {status} row with its jpeg {said} is queued for one reason"
        );
      }
    }

    // The two shapes the table cannot reach: no row at all, and no work at all.
    assert_eq!(
      Reason::of(None, Cause::Cache),
      Some(Reason::New),
      "a path nobody has read is not one whose cache key moved"
    );
    let settled = at(Status::Placed, present.as_path());
    assert_eq!(
      Reason::of(Some(&settled), cause(Some(&settled), &found(1, 1))),
      None,
      "and a file the queue has no use for has no reason"
    );
  }

  /// The line, what it leaves out, and the one word it is not allowed to overpromise.
  #[test]
  fn the_queue_line_names_only_what_happened() {
    let mut mix = QueueMix::default();
    mix.bump(Reason::New);
    mix.bump(Reason::New);
    mix.bump(Reason::Refill);
    assert_eq!(
      mix.line(3),
      "queued 3: 2 no row · 1 missing JPEG",
      "in declaration order, whatever order the walk found them, and a reason \
       the run never saw is no part of the line"
    );
    // The one label that is load-bearing for a decision somebody makes in the first
    // ten seconds. A renamed tree arrives at paths with no row, so this is the word
    // twenty thousand photos print before rule 2 has had its turn to follow them by
    // content hash — and a queue that reads as a first ingest is a queue an operator
    // stops, discarding the free re-key the cascade bought. So the word has to be
    // about what the run actually knows at that point, which is the manifest's
    // silence about a *path*, and never about whether the photo is new: the old
    // wording ("never seen") was a claim about the photo, and wrong for a rename.
    assert!(
      ["row", "path"]
        .iter()
        .any(|word| Reason::New.label().contains(word)),
      "\"{}\" speaks about the photo, which is more than a queue built before the \
       first hash can know — a renamed source prints this word too",
      Reason::New.label()
    );
    // Every label is used, so a `Reason` added to the enum cannot arrive without
    // one — and the queue size is printed rather than summed, so the parts are
    // free to leave a `Reason::of` arm unanswered and show up as the arithmetic
    // not adding up.
    for r in Reason::ALL {
      assert!(
        !r.label().is_empty(),
        "a reason with no label prints a hole in the line"
      );
    }
  }

  /// The summary line's wording, pinned end to end, and the two rules its numbers
  /// have to satisfy.
  ///
  /// `line()` is the whole interface between a run and the person watching it, and
  /// the wording is now load-bearing in a way it was not when the fields were the
  /// only spelling: `wrote` and `final` mean what the folders mean, `untouched` is
  /// a subtraction, and `dup` folded two numbers into one. A test that prints the
  /// line is the only way to notice when one of those drifts.
  ///
  /// Below the exact string, the rule the loop over the fields checks: *every
  /// number the struct holds is a number the line prints, and prints once*. That is
  /// the failure `line`'s own doc names — a counter added to `Summary` and quietly
  /// never read — with the reverse caught alongside it, since one word per idea is
  /// the line's own rule too. The cascade's three are checked against
  /// [`Summary::cascade`] for the same reason, since they print on a line of their
  /// own.
  #[test]
  fn the_summary_line_prints_every_number_the_run_has() {
    // Every value below is chosen so its digits appear nowhere else on the line,
    // which is what makes the loop under it able to fail: `contains` is satisfied by
    // a substring, so a fixture reading `asked 12 … small 12` lets a `line()` that
    // dropped `asked` pass on the strength of `small`. `exclusions: 0` was the worst
    // of these — zero is on the line whatever the code does. The partition
    // (`final + exclude + small = wrote`) and the subtraction (`scanned - queued`)
    // still hold, so the numbers look odd and the arithmetic they check does not.
    let run = Summary {
      scanned: 40063,
      queued: 971,
      asked: 26,
      gone: 4009,
      wrote: 1455,
      dup_exact: 101,
      dup_near: 3607,
      keepers: 576,
      exclusions: 830,
      too_small: 49,
      unsupported: 19,
      errors: 233,
      renamed: 41,
      rekeyed: 306,
      restamped: 7,
      ..Default::default()
    };
    assert_eq!(
      run.line(),
      "scanned 40063 · untouched 39092 · queued 971 · asked 26 · wrote 1455 \
       (final 576 · exclude 830 · small 49) · dup 3708 (exact 101 · near 3607) · \
       unsupported 19 · errors 233 · gone 4009",
      "the story in four questions: what you looked at, what you needed to \
       do, what it cost, what is different now"
    );
    assert_eq!(
      run.cascade(),
      "41 renamed · 306 re-keyed · 7 re-stamped"
    );

    // Nothing was opened, so nothing was written: the split is a partition of
    // `wrote`, and the walk's remainder is `untouched`. Both are arithmetic the
    // worker upholds by construction (`process_one` bumps the folder with the
    // write) rather than something `line()` gets to invent.
    assert_eq!(
      run.keepers + run.exclusions + run.too_small,
      run.wrote,
      "the parenthesised group is the whole of `wrote`, with nothing \
       counted twice and nothing left out"
    );
    assert_eq!(
      run.untouched(),
      run.scanned - run.queued,
      "`untouched` is the walk minus the queue, which is the only thing \
       that makes it a claim about the cache key rather than a new count"
    );

    // Every number the struct holds is a number the line prints, and prints once:
    // one word per idea is the line's own rule, so a counter printed twice is as
    // much a finding as one printed never. A counter added to `Summary` tomorrow and
    // forgotten in `line()` fails here, rather than arriving as the silence `line`'s
    // doc says it must not.
    let onces =
      |hay: &str, n: usize| hay.matches(&n.to_string()).count();
    let line = run.line();
    for n in [
      run.scanned,
      run.untouched(),
      run.queued,
      run.asked,
      run.wrote,
      run.keepers,
      run.exclusions,
      run.too_small,
      run.dup_exact,
      run.dup_near,
      run.unsupported,
      run.errors,
      run.gone,
    ] {
      assert_eq!(
        onces(&line, n),
        1,
        "{n} is not printed exactly once: {line}"
      );
    }
    let cascade = run.cascade();
    for n in [run.renamed, run.rekeyed, run.restamped] {
      assert_eq!(
        onces(&cascade, n),
        1,
        "{n} is not printed exactly once on the cascade line: {cascade}"
      );
    }

    // The one line that is not a count, and so the one that does not ride on the
    // summary above: an unreadable root has to reach the operator through the
    // same tail on every line the run prints.
    let limped = Summary {
      scanned: 100,
      skipped_roots: 2,
      ..Default::default()
    };
    assert!(
      limped.line().ends_with(" · sources skipped 2"),
      "{}",
      limped.line()
    );
    assert_eq!(
      limped.preview(),
      "scanned 100 photos · 100 untouched · 0 queued · sources skipped 2",
      "a dry run says the same words as the run it prices"
    );
    assert_eq!(
      limped.idle(7),
      "nothing queued · 100 photos untouched · sources skipped 2 · \
       7 rows this build cannot read",
      "and the idle run says how much of the library it left alone, which \
       is the difference between an empty share and a finished one"
    );
  }

  /// Only keepers form occasions, and only two statuses name a folder.
  #[test]
  fn only_placed_rows_are_groupable() {
    assert!(Status::Placed.is_groupable());
    assert_eq!(
      Status::ALL.iter().filter(|s| s.is_groupable()).count(),
      1,
      "an occasion is made of keepers, and of nothing else"
    );
  }

  #[test]
  fn unchanged_terminal_files_are_skipped() {
    for s in [Status::DupExact, Status::DupNear] {
      assert!(!needs_processing(Some(&row(s, 1, 1)), &found(1, 1)));
    }
  }

  /// A failed target is a missing target, which is what `rsync` does with one.
  /// There is no flag on this rule because there is nothing on the row to retry
  /// *from*: no folder, no decision, no answers. The point of asserting it is that
  /// an error row cannot be left in the library looking finished — `stats` prints
  /// the reason off the same row, and the next run asks again.
  #[test]
  fn an_error_row_is_asked_again_on_every_run() {
    assert!(needs_processing(
      Some(&row(Status::Error, 1, 1)),
      &found(1, 1)
    ));
  }

  #[test]
  fn changed_or_reappeared_files_are_reprocessed() {
    assert!(needs_processing(
      Some(&row(Status::Placed, 2, 1)),
      &found(1, 1)
    )); // size changed
    assert!(needs_processing(
      Some(&row(Status::Placed, 1, 2)),
      &found(1, 1)
    )); // mtime changed
    assert!(needs_processing(
      Some(&row(Status::Gone, 1, 1)),
      &found(1, 1)
    )); // reappeared
  }

  /// A `placed` row with no decision is not work. No-model keeps carry a keep
  /// word, and older undecided rows are left alone rather than re-encoded in pursuit
  /// of a question nobody owes.
  #[test]
  fn a_placed_row_with_no_decision_is_not_work() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = None;
    assert!(
      !needs_processing(Some(&placed), &found(1, 1)),
      "an undecided row is left alone, not churned"
    );
    // A decided photo stays decided, and neither is reopened without a reason
    // written on the row.
    placed.decision = Some("keep".into());
    assert!(!needs_processing(Some(&placed), &found(1, 1)));
  }

  /// The row that replaces `--re-ask`: a keeper whose stored answers do not cover
  /// the questions asked now owes the difference, and an ordinary run asks it.
  ///
  /// The three shapes on the floor of this rule are the ones that matter, and two of
  /// them are *not* work. A row with no answers at all is never queued for a missing
  /// question — the size floor excludes without asking, and a rebuilt packet that ran
  /// out of room dropped its `ans=` — so reading a NULL as "covers nothing" would put
  /// every thumbnail in the library back in the queue on every run, forever, for an
  /// answer it can never be given. And an exclusion is not reopened either: a photo
  /// that is out may be out because a person put it there, and no new question is
  /// evidence against that.
  #[test]
  fn a_placed_row_whose_answers_predate_the_questions_goes_back() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = Some("keep".into());
    // Asked under the current set: nothing is owed.
    let asked_now: String = decide::QUESTIONS
      .iter()
      .map(|q| format!("\"{}\":0.01", q.id))
      .collect::<Vec<_>>()
      .join(",");
    placed.answers = Some(format!("{{{asked_now}}}"));
    assert!(
      !needs_processing(Some(&placed), &found(1, 1)),
      "answers that cover the questions settle the matter"
    );

    // One question short of covering them — the shape a build that added a question
    // leaves every existing row in.
    placed.answers = Some("{\"blur\":0.01}".into());
    assert!(
      needs_processing(Some(&placed), &found(1, 1)),
      "a keeper asked under every question but one owes the one it was never asked"
    );

    // Never asked at all: not a debt, and not queued.
    placed.answers = None;
    assert!(
      !needs_processing(Some(&placed), &found(1, 1)),
      "a photo nobody ever asked is not chased for an answer it cannot be given"
    );

    // An exclusion is terminal even with a gap in its answers, and the reason is
    // the folder: `exclude/` holds a person's veto as well as a model's no, and a
    // new question cannot argue with either.
    let mut excluded = row(Status::Excluded, 1, 1);
    excluded.decision = Some("exclude".into());
    excluded.answers = Some("{\"blur\":0.01}".into());
    assert!(
      !needs_processing(Some(&excluded), &found(1, 1)),
      "an exclusion is not reopened by a question it never answered"
    );
  }

  /// The criteria fingerprint, and the two things it has to be.
  ///
  /// It has to *move* when a knob moves — otherwise a changed `[model]` never reaches
  /// the library, which is the whole feature — and it has to *come back* as the
  /// criteria it was written from, because the reclassification guard works by
  /// re-running yesterday's decision over today's answers. A hash would satisfy the
  /// first and be silent on the second, which is why this asserts the round trip
  /// rather than a length.
  #[test]
  fn the_criteria_are_spelled_so_they_can_be_read_back() {
    let today = Criteria::new(
      decide::DEFAULT_EXCLUDE
        .iter()
        .map(|id| id.to_string())
        .collect(),
      0.35,
    );
    let spelled = today.fingerprint();
    assert_eq!(
      Criteria::from_fingerprint(&spelled)
        .expect("readable")
        .fingerprint(),
      spelled,
      "the spelling round-trips, so a run can re-decide as the old one did"
    );
    // The same list in another order is the same criteria: nobody owes a pass over
    // thirty thousand rows for having typed the four names in a different order.
    let reordered = Criteria::new(
      ["sensitive", "blur", "screenshot", "document"]
        .iter()
        .map(|id| id.to_string())
        .collect(),
      0.35,
    );
    assert_eq!(reordered.fingerprint(), spelled);
    // The two knobs that mean something, and the question set, which is not a knob
    // but changes the answer just the same.
    assert_ne!(
      Criteria::new(vec!["blur".into()], 0.35).fingerprint(),
      spelled
    );
    assert_ne!(
      Criteria::new(today_objects(&spelled), 0.5).fingerprint(),
      spelled
    );
    // Junk is refused rather than guessed at, which is what lets a hand-edited row
    // make the pass decline instead of invent a policy.
    assert!(Criteria::from_fingerprint("exclude=blur").is_none());
    assert!(Criteria::from_fingerprint("nonsense").is_none());
  }

  /// The excluded ids out of a fingerprint, for the assertion above that only the
  /// floor moved. Reading them back rather than retyping them keeps the test about
  /// the number.
  fn today_objects(spelled: &str) -> Vec<String> {
    let field = spelled
      .split_whitespace()
      .find(|f| f.starts_with("exclude="))
      .unwrap_or("exclude=");
    field["exclude=".len()..]
      .split(',')
      .filter(|s| !s.is_empty())
      .map(str::to_string)
      .collect()
  }

  /// The guard, run over a library with every shape a hand can leave behind.
  ///
  /// `moved` is the feature: the criteria loosened, and the photo the model itself
  /// excluded comes back into `final/` for the price of a rename and one `UPDATE`,
  /// with no model called. `hands` is the guard: the rescued photo sits in `final/`
  /// over answers that say otherwise, and the pass leaves it exactly where the person
  /// put it. The two look identical to a rule that only reads `decision` — which is
  /// what the old `--re-ask` warning was, and why it had to warn instead of
  /// promising. Comparing the **folder** against what the *recorded* criteria would
  /// have produced tells them apart, and this is the number the plan asks for.
  #[test]
  fn reclassifying_moves_the_rows_the_criteria_moved_and_not_the_others(
  ) {
    let fx = Fixture::new("reclassify");
    let manifest = Manifest::open(&fx.db).unwrap();
    let dirs = Dirs {
      final_dir: fx.f.clone(),
      exclude_dir: fx.x.clone(),
    };
    // Loosened: an answer of 0.5 used to be an objection and now is not.
    let before = Criteria::new(vec!["blur".into()], 0.3);
    let after = Criteria::new(vec!["blur".into()], 0.6);
    manifest.set_meta(CRITERIA, &before.fingerprint()).unwrap();
    let answers = "{\"blur\":0.5}";

    // The model's own exclusion, sitting where the model put it.
    let moved_out = fx.x.join("20240714-143022_aaaa.jpg");
    std::fs::write(&moved_out, b"a jpeg").unwrap();
    manifest
      .upsert(&Record {
        src_path: "/x/model.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Excluded,
        decision: Some("exclude".into()),
        answers: Some(answers.into()),
        out_path: Some(moved_out.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    // The same answer, rescued by a hand: the folder read wrote `keep` over the
    // probabilities, which never moved.
    let rescued = fx.f.join("20240714-143023_bbbb.jpg");
    std::fs::write(&rescued, b"a jpeg").unwrap();
    manifest
      .upsert(&Record {
        src_path: "/x/rescued.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Placed,
        decision: Some("keep".into()),
        answers: Some(answers.into()),
        out_path: Some(rescued.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    // And the thumbnail: no answers, so nothing to re-read it under.
    manifest
      .upsert(&Record {
        src_path: "/x/thumb.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Excluded,
        decision: None,
        error: Some("too small: 40x40".into()),
        out_path: Some(
          fx.x.join("thumb.jpg").to_string_lossy().into_owned(),
        ),
        ..Default::default()
      })
      .unwrap();

    let pass =
      reclassify(&manifest, &dirs, &after, &HashMap::new(), false)
        .unwrap()
        .expect("the criteria had moved");
    assert_eq!((pass.moved, pass.hands), (1, 1), "{}", pass.line());

    // The file travelled with the row, or the next `rebuild` would have moved the
    // row straight back.
    assert!(!moved_out.exists(), "the exclusion's old path is empty");
    let now = manifest.get("/x/model.jpg").unwrap().unwrap();
    assert_eq!(now.status, Status::Placed);
    assert_eq!(now.decision.as_deref(), Some("keep"));
    assert_eq!(
      now.out_path.as_deref(),
      Some(fx.f.join("20240714-143022_aaaa.jpg").to_string_lossy().as_ref()),
      "same name, other folder: a reclassification is not a reason a file becomes \
       hard to find"
    );

    let kept = manifest.get("/x/rescued.jpg").unwrap().unwrap();
    assert_eq!(kept.status, Status::Placed, "the rescue stands");
    assert!(rescued.exists(), "and so does its file, untouched");
    assert!(
      manifest.get("/x/thumb.jpg").unwrap().is_some(),
      "a row with no answers is left out of it entirely"
    );

    // And the criteria are recorded, so the pass does not run twice — the second one
    // has nothing to report and prints nothing.
    assert_eq!(
      reclassify(&manifest, &dirs, &after, &HashMap::new(), false)
        .unwrap()
        .as_ref(),
      None,
      "the same criteria twice is not a second pass"
    );
  }

  /// The collision [`rename_into`] exists for, and the row following the photo into
  /// the name it actually landed under.
  ///
  /// Two folders holding one name is rare — the name is a capture second plus 32 bits
  /// of perceptual hash — but the destination already holding it is precisely the
  /// case the helper numbers a name to escape, and the row's `out_path` is the only
  /// place that answer is kept. Write the plain name back and three things go wrong
  /// at once: the row points at a JPEG belonging to another photo, it *believes* it
  /// holds its own (the path it names really exists, so `output_missing` calls the
  /// photo finished and no later run corrects it), and the file that really moved is
  /// left for a rebuild to find standing in a folder no row claims.
  #[test]
  fn a_reclassified_photo_takes_the_name_it_landed_under() {
    let fx = Fixture::new("reclassify-collision");
    let manifest = Manifest::open(&fx.db).unwrap();
    let dirs = Dirs {
      final_dir: fx.f.clone(),
      exclude_dir: fx.x.clone(),
    };
    let before = Criteria::new(vec!["blur".into()], 0.3);
    let after = Criteria::new(vec!["blur".into()], 0.6);
    manifest.set_meta(CRITERIA, &before.fingerprint()).unwrap();

    let name = "20240714-143022_aaaa.jpg";
    let excluded = fx.x.join(name);
    std::fs::write(&excluded, b"the excluded jpeg").unwrap();
    // The same name, already standing in the destination, from another photo.
    std::fs::write(fx.f.join(name), b"another photo").unwrap();
    manifest
      .upsert(&Record {
        src_path: "/x/model.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Excluded,
        decision: Some("exclude".into()),
        answers: Some("{\"blur\":0.5}".into()),
        out_path: Some(excluded.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    reclassify(&manifest, &dirs, &after, &HashMap::new(), false)
      .unwrap()
      .expect("the criteria had moved");

    let row = manifest.get("/x/model.jpg").unwrap().unwrap();
    let dest = PathBuf::from(row.out_path.as_deref().unwrap());
    assert_eq!(dest.parent(), Some(fx.f.as_path()));
    assert_ne!(
      dest.file_name().unwrap().to_string_lossy(),
      name,
      "numbered, because the plain name was somebody else's"
    );
    assert_eq!(
      std::fs::read(&dest).unwrap(),
      b"the excluded jpeg",
      "the row names the file it actually moved"
    );
    assert!(!excluded.exists(), "and the old folder let it go");
    assert_eq!(
      std::fs::read(fx.f.join(name)).unwrap(),
      b"another photo",
      "the photo that was standing there keeps its own file"
    );
  }

  /// A criteria change that moved no row and met no hand prints nothing.
  ///
  /// The easy way to reach it: a library of keepers and a nudged `review_lo`. The
  /// pass runs, and the line it would print ends by attributing rows to a hand that
  /// touched none of them — `criteria: 0 rows reclassified · 0 left alone (a hand
  /// decided them, and the folder keeps their word)`. Recording the criteria is the
  /// whole of what such a run owes, and it does that; the number that proves the
  /// guard ran is only worth printing when there is one.
  #[test]
  fn a_criteria_change_that_moves_nothing_says_nothing() {
    let fx = Fixture::new("criteria-noop");
    let manifest = Manifest::open(&fx.db).unwrap();
    let dirs = Dirs {
      final_dir: fx.f.clone(),
      exclude_dir: fx.x.clone(),
    };
    let stale = Criteria::new(vec!["blur".into()], 0.3);
    manifest.set_meta(CRITERIA, &stale.fingerprint()).unwrap();
    manifest
      .upsert(&Record {
        src_path: "/x/a.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Placed,
        decision: Some("keep".into()),
        answers: Some("{\"blur\":0.1}".into()),
        out_path: Some(
          fx.f.join("a.jpg").to_string_lossy().into_owned(),
        ),
        ..Default::default()
      })
      .unwrap();

    assert_eq!(
      reclassify(
        &manifest,
        &dirs,
        &Criteria::new(vec!["blur".into()], 0.9),
        &HashMap::new(),
        false
      )
      .unwrap()
      .as_ref(),
      None,
      "an answer nobody objected to is not moved by raising the floor"
    );
    assert_eq!(
      manifest.meta(CRITERIA).unwrap().unwrap(),
      Criteria::new(vec!["blur".into()], 0.9).fingerprint(),
      "and the new criteria are on record all the same"
    );
  }

  /// Both halves of the criteria line, and the reason the second one is on it.
  ///
  /// The plan asks for the number that proves the guard ran, and `moved` alone is
  /// the number that would have been printed before the guard existed: `hands` is
  /// the part that says *why* a row stayed, which is what an operator weighing a
  /// threshold change actually wants. `main` prints the line without condition, so
  /// this is the only place its wording is checked.
  #[test]
  fn the_criteria_line_prints_both_halves_of_the_guard() {
    let line = Reclassified {
      moved: 341,
      hands: 12,
    }
    .line();
    assert!(line.contains("341 rows reclassified"), "{line}");
    assert!(line.contains("12 left alone"), "{line}");
    assert!(line.contains("hand"), "{line}");
  }

  /// A run that has never recorded criteria records them and changes nothing —
  /// which is the state a `rebuild` leaves a library in, and the right answer for it
  /// rather than a hole in it. A rebuilt row's `decision` is what its *folder* said,
  /// and the folder is the record a reclassification exists to respect; what the run
  /// gives up is any drift that predates the lost database, which is a debt to the
  /// folders either way.
  #[test]
  fn a_library_with_no_recorded_criteria_is_recorded_and_left_alone()
  {
    let fx = Fixture::new("first-criteria");
    let manifest = Manifest::open(&fx.db).unwrap();
    let dirs = Dirs {
      final_dir: fx.f.clone(),
      exclude_dir: fx.x.clone(),
    };
    manifest
      .upsert(&Record {
        src_path: "/x/a.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Excluded,
        decision: Some("exclude".into()),
        answers: Some("{\"blur\":0.5}".into()),
        out_path: Some(
          fx.x.join("a.jpg").to_string_lossy().into_owned(),
        ),
        ..Default::default()
      })
      .unwrap();
    // The loosest criteria imaginable: everything on the row should want to move, if
    // the pass were willing to guess what it was decided under.
    let loose = Criteria::new(vec![], 0.99);
    assert_eq!(
      reclassify(&manifest, &dirs, &loose, &HashMap::new(), false)
        .unwrap()
        .as_ref(),
      None,
      "nothing on record means no reclassification"
    );
    assert_eq!(
      manifest.get("/x/a.jpg").unwrap().unwrap().status,
      Status::Excluded,
      "and the row is exactly where it was"
    );
    assert_eq!(
      manifest.meta(CRITERIA).unwrap().as_deref(),
      Some(loose.fingerprint().as_str()),
      "but the next run has something to compare against"
    );
  }

  /// The line that answers "did this start, and is it pointed where I meant" — so both
  /// halves are in it, including the half where a key was never set.
  #[test]
  fn the_startup_line_names_the_run_and_every_folder() {
    let cfg = Config {
      paths: Paths {
        library: None,
        sources: vec![
          PathBuf::from("/mnt/photos"),
          PathBuf::from("/Volumes/SD card"),
        ],
        final_dir: Some(PathBuf::from("/vol/lib/final")),
        exclude: None,
      },
      ..Default::default()
    };
    assert_eq!(
      announcement(&cfg, OFF),
      "ingest: /mnt/photos, /Volumes/SD card → final /vol/lib/final \
       · exclude (not set)"
    );
    // Spelled as the command was.
    assert_eq!(
      announcement(&cfg, DRY),
      "ingest --dry-run: /mnt/photos, /Volumes/SD card → final \
       /vol/lib/final · exclude (not set)"
    );
  }

  /// Without a decision model, ingest keeps the photo instead of refusing the
  /// run. The row has a folder and a keep word, but no invented probabilities:
  /// a judge-less rerun leaves it alone, and a model-configured run can re-decide it.
  #[test]
  fn a_run_without_a_model_keeps_photos() {
    let fx = Fixture::new("no-model");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.model.url = None;

    let priced = run(&cfg, DRY, &fx.db).unwrap();
    assert_eq!(priced.queued, 1);

    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(
      (summary.keepers, summary.exclusions, summary.asked),
      (1, 0, 0)
    );
    let manifest = Manifest::open(&fx.db).unwrap();
    let row = manifest.get(&key(&fx, "a.jpg")).unwrap().unwrap();
    assert_eq!(row.status, Status::Placed);
    assert_eq!(
      row.decision.as_deref(),
      Some(Decision::Keep.as_str())
    );
    assert_eq!(row.answers.as_deref(), Some("{}"));
    let out = PathBuf::from(row.out_path.expect("an output path"));
    assert_eq!(out.parent(), Some(fx.f.as_path()));
    assert!(out.exists());
    drop(manifest);

    let again = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(again.queued, 0, "no model means no re-ask loop");
  }

  #[test]
  fn no_model_preserves_a_failed_exclusion() {
    let fx = Fixture::new("no-model-preserve");
    let src = fx.s.join("a.jpg");
    make_jpeg(&src, 0);
    let bytes = std::fs::read(&src).unwrap();
    let sha = {
      use sha2::{Digest, Sha256};
      provenance::hex(&Sha256::digest(&bytes))
    };
    let md = std::fs::metadata(&src).unwrap();
    let mtime_ns = md
      .modified()
      .unwrap()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos() as i64;
    let key = src.to_string_lossy().into_owned();
    let old_out = fx.x.join("old-exclusion.jpg");
    std::fs::write(&old_out, b"old exclusion").unwrap();
    let answers = r#"{"blur":0.95}"#;
    Manifest::open(&fx.db)
      .unwrap()
      .upsert(&Record {
        src_path: key.clone(),
        size: md.len() as i64,
        mtime_ns,
        sha256: Some(sha),
        format: Some("jpeg".into()),
        status: Status::Error,
        decision: Some(Decision::Exclude.as_str().into()),
        answers: Some(answers.into()),
        out_path: Some(old_out.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    let mut cfg = fx.config();
    cfg.model.url = None;
    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 0);

    let row =
      Manifest::open(&fx.db).unwrap().get(&key).unwrap().unwrap();
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(
      row.decision.as_deref(),
      Some(Decision::Exclude.as_str())
    );
    assert_eq!(row.answers.as_deref(), Some(answers));
    let out = PathBuf::from(row.out_path.unwrap());
    assert_eq!(out.parent(), Some(fx.x.as_path()));
    assert!(out.exists());
  }

  #[test]
  fn no_model_does_not_erase_an_untraceable_decision() {
    let fx = Fixture::new("no-model-untraceable");
    let src = fx.s.join("a.jpg");
    make_jpeg(&src, 0);
    let md = std::fs::metadata(&src).unwrap();
    let mtime_ns = md
      .modified()
      .unwrap()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos() as i64;
    let key = src.to_string_lossy().into_owned();
    let old_out = fx.f.with_file_name("outside.jpg");
    std::fs::write(&old_out, b"old exclusion").unwrap();
    let answers = r#"{"blur":0.95}"#;
    Manifest::open(&fx.db)
      .unwrap()
      .upsert(&Record {
        src_path: key.clone(),
        size: md.len() as i64,
        mtime_ns,
        sha256: None,
        format: Some("jpeg".into()),
        status: Status::Error,
        decision: Some(Decision::Exclude.as_str().into()),
        answers: Some(answers.into()),
        out_path: Some(old_out.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    let mut cfg = fx.config();
    cfg.model.url = None;
    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 1);

    let row =
      Manifest::open(&fx.db).unwrap().get(&key).unwrap().unwrap();
    assert_eq!(row.status, Status::Error);
    assert_eq!(
      row.decision.as_deref(),
      Some(Decision::Exclude.as_str())
    );
    assert_eq!(row.answers.as_deref(), Some(answers));
    assert_eq!(
      row.out_path.as_deref(),
      Some(old_out.to_string_lossy().as_ref())
    );
    assert!(old_out.exists());
  }

  #[test]
  fn no_model_does_not_erase_a_vetoed_fallback() {
    let fx = Fixture::new("no-model-vetoed-fallback");
    let src = fx.s.join("a.jpg");
    make_jpeg(&src, 0);
    let bytes = std::fs::read(&src).unwrap();
    let sha = {
      use sha2::{Digest, Sha256};
      provenance::hex(&Sha256::digest(&bytes))
    };
    let md = std::fs::metadata(&src).unwrap();
    let mtime_ns = md
      .modified()
      .unwrap()
      .duration_since(UNIX_EPOCH)
      .unwrap()
      .as_nanos() as i64;
    let key = src.to_string_lossy().into_owned();
    let old_out = fx.f.with_file_name("outside.jpg");
    std::fs::write(&old_out, b"old exclusion").unwrap();
    Manifest::open(&fx.db)
      .unwrap()
      .upsert(&Record {
        src_path: key.clone(),
        size: md.len() as i64,
        mtime_ns,
        sha256: Some(sha),
        format: Some("jpeg".into()),
        status: Status::Error,
        decision: Some(Decision::Keep.as_str().into()),
        answers: Some("{}".into()),
        out_path: Some(old_out.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    let mut cfg = fx.config();
    cfg.model.url = None;
    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 1);

    let row =
      Manifest::open(&fx.db).unwrap().get(&key).unwrap().unwrap();
    assert_eq!(row.status, Status::Error);
    assert_eq!(
      row.decision.as_deref(),
      Some(Decision::Keep.as_str())
    );
    assert_eq!(row.answers.as_deref(), Some("{}"));
    assert_eq!(
      row.out_path.as_deref(),
      Some(old_out.to_string_lossy().as_ref())
    );
    assert!(old_out.exists());
  }

  #[test]
  fn an_unmodelled_keep_is_reasked_only_with_a_model() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = Some(Decision::Keep.as_str().into());
    placed.answers = Some("{}".into());
    assert_eq!(
      cause_with_model(Some(&placed), &found(1, 1), false),
      Cause::Skip
    );
    assert_eq!(
      cause_with_model(Some(&placed), &found(1, 1), true),
      Cause::Reask
    );
  }

  /// Ingest settles the occasions on the way out, so there is no second command
  /// to remember: photos placed in one afternoon become one occasion, and a
  /// duplicate is not a second moment in time.
  #[test]
  fn a_run_groups_the_photos_it_just_placed() {
    let fx = Fixture::new("occasions");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    std::fs::copy(&fx.s.join("a.jpg"), &fx.s.join("a-copy.jpg"))
      .unwrap();
    let mut cfg = fx.config();
    // Two shots are not an occasion under the default rule. The fixture is small
    // on purpose, and the threshold is config rather than a magic number.
    cfg.occasions.min_photos = 2;

    kept(&cfg, &fx.db).unwrap();

    let m = Manifest::open(&fx.db).unwrap();
    let list = m
      .occasions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap();
    assert_eq!(
      (list.placed, list.grouped, list.occasions.len()),
      (2, 2, 1),
      "the two placed photos are one occasion; the exact duplicate has no capture \
       time of its own to group by"
    );
    assert_eq!(list.occasions[0].photos, 2);

    // Dragging one out of the library is a run with nothing to *process*, which
    // is the path most likely to forget the refresh: the folders still changed,
    // and the occasion has to notice.
    move_to(&out_path_of(&fx, "b.jpg"), &fx.x);
    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.queued, 0, "nothing to re-encode here");
    let m = Manifest::open(&fx.db).unwrap();
    let list = m
      .occasions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap();
    assert_eq!(
      (list.placed, list.grouped, list.occasions.len()),
      (1, 0, 0),
      "the vetoed photo left its occasion, and one photo is not an occasion"
    );
  }

  /// `[describe].enabled` needs the model that writes, which is not the one that
  /// decides: d1-2B reads a probability off one token and has no generative head to
  /// answer with. Refused at startup, before a single photo is touched, because the
  /// alternative is one failure per keeper at the end of a long run.
  #[test]
  fn describing_without_a_description_model_is_refused_up_front() {
    let fx = Fixture::new("no-describe-model");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config(); // `[describe].url` unset, as it is by default
    cfg.describe.enabled = true;
    // A model to decide with, so this is the caption guard being reached rather
    // than the one above it. Nothing is asked: the refusal happens first.
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let err = run(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[describe].url"), "{err}");
    assert!(
      !fx.db.exists(),
      "refused before the manifest is opened, not after the work"
    );
    // The same config with the key off gets as far as the work: the refusal above is
    // about the key, not about the library. The model behind that url is not
    // listening, so the one photo comes back an error rather than a placement — which
    // is exactly how far a run with captions off gets.
    cfg.describe.enabled = false;
    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 1, "it reached a worker");
  }

  /// `[occasions].name` is the other setting that asks for a model that can write,
  /// so it is refused the same way and for the same money: a run that spends the
  /// afternoon converting and then fails eight times over the labels has cost the
  /// whole run and still not told anybody which key to edit.
  #[test]
  fn naming_without_a_writing_model_is_refused_up_front() {
    let fx = Fixture::new("no-naming-model");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    // A model to decide with, so what is being reached is this guard and not the one
    // above it. Nothing is asked: the refusal happens first.
    cfg.model.url = Some("http://127.0.0.1:1".into());
    cfg.occasions.name = true;
    let err = run(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[occasions].name"), "{err}");
    assert!(err.contains("[describe].url"), "{err}");
    assert!(
      !fx.db.exists(),
      "refused before the manifest is opened, not after the work"
    );

    // Both settings asking and neither satisfied names both: fixing one does not
    // answer the other, and an error that quotes one key sends a person to the
    // wrong section to find the second still unset.
    cfg.describe.enabled = true;
    let err = run(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[describe].enabled"), "{err}");
    assert!(err.contains("[occasions].name"), "{err}");

    // The dry run gets through, because a report writes no rows and so has no
    // occasions to label: the guard's own reason does not reach it.
    let priced = run(&cfg, DRY, &fx.db).unwrap();
    assert_eq!(
      priced.queued, 1,
      "the one photo, priced and not processed"
    );
  }

  /// The seam refuses too. [`run`] is what guards an operator's config, but a caller
  /// that drives `ingest` directly with the key on and no writer would otherwise end
  /// a run that stored no names and printed nothing about it — the exact failure
  /// this pass exists not to be. Both ways through a run are covered, because both
  /// run the after-passes: the one that worked, and the idle one.
  #[test]
  fn a_run_cannot_name_nothing_quietly() {
    let fx = Fixture::new("names-no-writer");
    for i in 0..3 {
      make_jpeg(&fx.s.join(format!("{i}.jpg")), i);
    }
    let mut cfg = fx.config();
    cfg.occasions.min_photos = 2;
    cfg.occasions.name = true;
    let err =
      keep_everything(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[occasions].name"), "{err}");

    // Same config, same key, nothing left to convert — the idle path bails for the
    // same reason rather than printing `nothing to do` over a pass that could not
    // run. (The photos are already in `final/`: this guard is at the end of a run,
    // and the run above did its placement before reaching it. `run` refuses the
    // combination up front, so an operator never sees that order.)
    let err =
      keep_everything(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[occasions].name"), "{err}");

    // The key off, the library finishes: it has three keepers and one occasion, and
    // a run that wants no names is not missing anything.
    cfg.occasions.name = false;
    let summary = keep_everything(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(
      summary.queued, 0,
      "the work was done by the run above"
    );
    assert_eq!(
      Manifest::open(&fx.db)
        .unwrap()
        .occasions(
          &Listing {
            limit: 30,
            ..Default::default()
          },
          0.5
        )
        .unwrap()
        .occasions_total,
      1,
      "three keepers, one occasion, and no name asked for"
    );
  }

  /// The dry run is how you find out what the overnight pass will cost, so it has to
  /// ask nothing of a model that is not there: no queue worked, no request sent, no
  /// row written. Both URLs below point at a port with nothing behind it on purpose —
  /// in a real run that is fatal, and here it must be invisible.
  #[test]
  fn a_dry_run_prices_the_caption_pass_without_running_it() {
    let fx = Fixture::new("describe-dry-run");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    // One keeper with no caption now, so the pass has real work to skip rather
    // than an empty queue to appear to skip.
    cfg.model.url = Some("http://127.0.0.1:1".into());
    cfg.describe.url = Some("http://127.0.0.1:1".into());
    cfg.describe.enabled = true;

    assert_eq!(run(&cfg, DRY, &fx.db).unwrap().queued, 0);
    let m = Manifest::open(&fx.db).unwrap();
    let counts = m.caption_counts().unwrap();
    assert_eq!(
      (counts.keepers, counts.described),
      (1, 0),
      "the keeper was quoted, not captioned"
    );
    drop(m);

    // Not even a missing model is an error when nothing will be run: the guard
    // exists to spare a library one failure per keeper, and a dry run makes
    // none. Pricing a job before a server exists is the point.
    cfg.model.url = None;
    run(&cfg, DRY, &fx.db).unwrap();
  }

  /// The reason `upsert` writes a list of columns instead of replacing the row,
  /// end to end: a keeper that has paid for a caption, then gets re-encoded
  /// because its source file changed. The caption rides through the rewrite. Which
  /// folder the photo belongs in is a different question, and a much cheaper one.
  #[test]
  fn a_re_encoded_keeper_keeps_its_caption() {
    let fx = Fixture::new("caption-survives");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let m = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      m.caption_counts().unwrap().keepers,
      1,
      "the model's yes is what made it a keeper"
    );
    m.set_caption(
      &key(&fx, "a.jpg"),
      "A gradient fades from blue to a deep grey.",
      None,
    )
    .unwrap();
    drop(m);

    // The source changes, so the row is live again.
    make_jpeg(&fx.s.join("a.jpg"), 1);
    let again = kept(&cfg, &fx.db).unwrap();
    assert_eq!(again.queued, 1, "a changed file is reprocessed");
    assert_eq!(again.wrote, 1);

    // Re-encoded into `final/`, the folder the keeper never needed to leave, and the
    // caption is exactly where it was.
    let m = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      m.caption_counts().unwrap().described,
      1,
      "a re-encode does not cost the generation all over again"
    );
    let (hits, _) = m.captions(&["gradient".into()], 10).unwrap();
    assert_eq!(
      hits.len(),
      1,
      "and it is still findable by what it says"
    );
  }

  /// A placed row whose output is still on disk is done; one whose output has
  /// gone missing is not, whatever the manifest remembers. This is the only thing
  /// a run can notice about a `placed` row on its own, which is why it is not a
  /// flag: outputs get moved and deleted by hand, and a cache that cannot see the
  /// disk is not a cache.
  #[test]
  fn a_placed_row_whose_output_is_gone_is_live_again() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = Some("keep".into());
    placed.out_path = Some(
      "/definitely/not/there/20101031-090053_230e1387.jpg".into(),
    );
    assert!(
      needs_processing(Some(&placed), &found(1, 1)),
      "a missing JPEG is restored, and nothing had to be asked for that"
    );
    // With the file present the same row is left alone.
    placed.out_path = None;
    assert!(!needs_processing(Some(&placed), &found(1, 1)));
  }

  /// An exclusion is terminal as a *decision* and live as a *target*, and the two
  /// halves need spelling out separately because nothing reopens the answer while
  /// everything rewrites the file.
  #[test]
  fn an_exclusion_is_re_written_but_never_re_decided() {
    let dir = TempDir::new("excluded");
    let present = dir.0.join("a.jpg");
    std::fs::write(&present, b"a jpeg").unwrap();
    let absent = dir.0.join("not-here.jpg");
    let excluded = |out: &Path| Record {
      src_path: "/x/a.jpg".into(),
      size: 1,
      mtime_ns: 1,
      status: Status::Excluded,
      decision: Some(Decision::Exclude.as_str().into()),
      out_path: Some(out.to_string_lossy().into_owned()),
      ..Default::default()
    };
    assert_eq!(
      cause(Some(&excluded(&present)), &found(1, 1)),
      Cause::Skip,
      "the folder still has the photo, so there is nothing to do"
    );
    assert_eq!(
      cause(Some(&excluded(&absent)), &found(1, 1)),
      Cause::Work,
      "an exclusion with no JPEG is owed one, and owed it without a question asked"
    );
  }

  /// The one routing rule the folders rest on: two folders, and every answer the
  /// model gives has one to go to.
  #[test]
  fn decisions_route_to_two_folders() {
    assert_eq!(place_for(Decision::Keep), Folder::Final);
    assert_eq!(place_for(Decision::Exclude), Folder::Exclude);
  }

  /// A row recorded as `unsupported` is retried once this build can read what
  /// it says it found, and left alone while it cannot.
  #[test]
  fn unsupported_files_are_retried_only_when_this_build_can_read_them(
  ) {
    let unsupported = |format: Option<&str>| Record {
      src_path: "/x/a.heic".into(),
      size: 1,
      mtime_ns: 1,
      status: Status::Unsupported,
      format: format.map(str::to_string),
      ..Default::default()
    };
    assert_eq!(
      needs_processing(
        Some(&unsupported(Some("heic"))),
        &found(1, 1)
      ),
      Format::Heic.supported()
    );
    // The same rule read off the row rather than assumed about the one feature
    // that happened to exist first: a RAW waits on `raw`, not on `heic`.
    assert_eq!(
      needs_processing(Some(&unsupported(Some("raw"))), &found(1, 1)),
      Format::Raw.supported()
    );
    // A row that predates the column being written for this status is owed a
    // try unconditionally, because the try costs nothing it would not spend
    // skipping it (`process_one` refuses before reading the file) and writes
    // the format down — so the row teaches the next run what it is.
    assert!(
      needs_processing(Some(&unsupported(None)), &found(1, 1)),
      "a row that will not say what it was is retried, not retired"
    );
  }

  /// A binary that grew *smaller* must not reach into what a better-equipped one
  /// already placed.
  ///
  /// This is the state a library is really in, not a contrivance: a build with
  /// the decoder placed a photo, and the binary now in front of it was built
  /// without — which the README tells anyone distributing the tool to do. Every
  /// placed row of that format comes back to `process_one`, JPEG still live in the
  /// folder — here because the row's answers predate the questions, which is the
  /// reason an ordinary run revisits a decided photo at all. Refusing there used to
  /// overwrite the decision, the capture time and the hashes (`upsert` replaces
  /// every column an ingest owns) and delete the JPEG with them, because
  /// returning no output is how `try_process` learns the old one is dead.
  ///
  /// The two builds differ in one column only, and it is the column the decoder
  /// is allowed to write: without the feature the placement is untouched, with
  /// it the junk bytes fail and `mark_error` records that while keeping the
  /// file, the hashes and the sentence. Both keep the photo. What no build is
  /// allowed to do is decide a photo is not a photo because this reader cannot
  /// read it.
  #[test]
  fn a_build_that_grew_smaller_leaves_a_placement_alone() {
    let mut sc = Scenario::tagged("smaller-binary");
    sc.unsupported("scan.cr2");
    let cfg = sc.config();
    let src = sc.fx.s.join("scan.cr2");
    let md = std::fs::metadata(&src).unwrap();
    let keeper = sc.fx.f.join("20240714-143022.jpg");
    make_jpeg(&keeper, 7);
    let key = src.to_string_lossy().into_owned();
    Manifest::open(&sc.fx.db)
      .unwrap()
      .upsert(&Record {
        src_path: key.clone(),
        size: md.len() as i64,
        mtime_ns: md
          .modified()
          .unwrap()
          .duration_since(UNIX_EPOCH)
          .unwrap()
          .as_nanos() as i64,
        sha256: Some("a".repeat(64)),
        phash: Some("ffff0000ffff0000".into()),
        format: Some(Format::Raw.to_string()),
        taken_at: Some("20240714-143022".into()),
        status: Status::Placed,
        decision: Some(Decision::Keep.as_str().into()),
        answers: Some(r#"{"portrait":0.9}"#.into()),
        out_path: Some(keeper.to_string_lossy().into_owned()),
        out_bytes: 1234,
        ..Default::default()
      })
      .unwrap();

    sc.run(&cfg, OFF).unwrap();

    assert!(
      keeper.exists(),
      "the keeper's JPEG outlives a binary that \
                              cannot read its source"
    );
    let row = Manifest::open(&sc.fx.db)
      .unwrap()
      .get(&key)
      .unwrap()
      .expect("the row");
    assert_eq!(
      (row.decision.as_deref(), row.phash.as_deref()),
      (Some(Decision::Keep.as_str()), Some("ffff0000ffff0000"),),
      "and so do the judgement and the hashes beside it"
    );
    assert_eq!(
      row.status,
      if Format::Raw.supported() {
        // Bytes no decoder can read, refused *by* the decoder: a real
        // failure, and the one status that is allowed to say so.
        Status::Error
      } else {
        Status::Placed
      },
      "the only column a smaller binary may not write is the one a decoder \
       earns by trying"
    );

    // The same row with its JPEG truncated to zero bytes: a lost write is a hole
    // in the file, not a reason to erase the row that still knows what the photo
    // was. This binary cannot decode the source either, so the row is the only
    // record left and the empty name it claims survives — a later build with the
    // decoder fills that name back from the row.
    std::fs::write(&keeper, b"").unwrap();
    sc.run(&cfg, OFF).unwrap();
    let row = Manifest::open(&sc.fx.db)
      .unwrap()
      .get(&key)
      .unwrap()
      .expect("the row");
    assert_eq!(
      (row.decision.as_deref(), row.phash.as_deref()),
      (Some(Decision::Keep.as_str()), Some("ffff0000ffff0000")),
      "the decision and the hashes outlive a lost write too"
    );
    assert_eq!(
      row.answers.as_deref(),
      Some(r#"{"portrait":0.9}"#),
      "and so does the model's own answer"
    );
    assert!(
      keeper.exists(),
      "and the empty name the row claims is kept, not deleted"
    );
  }

  /// A photo under the size floor is out without anyone being asked: no
  /// probabilities, the size recorded in `error`, and the JPEG in `exclude/`.
  /// The JPEG matters — it is what a human looks at before emptying the
  /// folder, and emptying it is what confirms the call.
  #[test]
  fn a_photo_under_the_size_floor_is_excluded_without_the_model() {
    let fx = Fixture::new("small");
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 0, 40);
    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    // A dead server: reaching the model for this photo would be an error, so
    // a clean exclusion proves the floor ran first.
    cfg.model.url = Some("http://127.0.0.1:1".into());

    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.too_small, 1);
    assert_eq!(summary.errors, 0, "the floor ran before the model");

    let r = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "tiny.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(r.status, Status::Excluded);
    assert_eq!(r.decision, None, "a rule is not a decision");
    assert_eq!(r.error.as_deref(), Some("too small: 40x40"));
    // No perceptual hash, or the next run's index would turn away the
    // full-size copy of the same shot as a duplicate.
    assert_eq!(r.phash, None);
    let out = PathBuf::from(r.out_path.expect("an output path"));
    assert_eq!(out.parent(), Some(fx.x.as_path()));
    assert!(out.exists());

    // Terminal: a second run does not reconsider it.
    let again = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(again.queued, 0);
    assert_eq!(std::fs::read_dir(&fx.x).unwrap().count(), 1);
  }

  /// The same shot at full size must not be written off as a duplicate of the
  /// thumbnail that was excluded first.
  #[test]
  fn an_excluded_thumbnail_does_not_claim_the_copy_at_full_size() {
    let fx = Fixture::new("tiny-then-big");
    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 0, 40);
    assert_eq!(kept(&cfg, &fx.db).unwrap().too_small, 1);

    make_jpeg_sized(&fx.s.join("big.jpg"), 0, 96);
    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.dup_near, 0, "the thumbnail is not a keeper");
    assert_eq!(summary.wrote, 1);
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
  }

  /// Low-frequency gradients: each mode projects the frame onto one direction, so
  /// distinct modes are distinct photos — and
  /// `fixture_photos_name_themselves_without_tripping_dedup` is the promise the
  /// whole fake-judge apparatus rests on, checked rather than assumed. One entry
  /// per photo a scenario can hold; `copy` spends none, so the count is of
  /// *different* photos, not of files. This list is the binding limit — the green
  /// channel has room for one more — and the panic in `fixture_jpeg` is what says
  /// so when a scenario grows past it.
  const PATTERNS: [(i32, i32); 10] = [
    (1, 0),
    (0, 1),
    (1, 1),
    (1, -1),
    (2, 1),
    (1, 2),
    (3, 1),
    (1, 3),
    (2, -1),
    (3, -2),
  ];

  /// The channel a fixture photo uses to say which photo it is, and the gap
  /// between one number and the next: green rides `GREEN_BASE + GREEN_STEP *
  /// mode`, and nothing else about the frame carries it. Twenty apart, starting
  /// below a JPEG's floor noise, is what leaves [`mode_of`] half a step of slack
  /// to read it back with — which is why the writer and the reader share these
  /// two numbers instead of each holding its own copy of the encoding.
  const GREEN_BASE: i32 = 40;
  const GREEN_STEP: i32 = 20;

  /// A JPEG identifying itself by `mode`, `side` pixels on a side.
  ///
  /// It says which photo it is twice over: in the *shape* of the pixels, which is
  /// what dedup reads, and in a constant offset on the green channel, which is
  /// what a fake judge reads.
  ///
  /// The offset being constant is what makes stamping the number free. `phash`
  /// drops the DCT's DC term, so shifting every pixel's luma by the same amount
  /// changes no photo's hash and no distance between two photos — the fixture's
  /// self-identification is invisible to the one thing about a photo the scenarios
  /// below are not testing.
  ///
  /// And a fake judge needs *some* channel: provenance comes off before a photo
  /// reaches a model, so the picture is the only way a fixture can say which photo
  /// this is. Reading it back is `mode_of`.
  fn make_jpeg(path: &Path, mode: u8) {
    make_jpeg_sized(path, mode, 96);
  }

  fn make_jpeg_sized(path: &Path, mode: u8, side: u32) {
    std::fs::write(path, fixture_jpeg(mode, side)).unwrap();
  }

  /// The bytes `make_jpeg_sized` writes, for the tests that want to assert on a
  /// fixture photo without a library around it.
  fn fixture_jpeg(mode: u8, side: u32) -> Vec<u8> {
    // Indexed, not taken modulo: two photos quietly sharing a pattern would make
    // one a duplicate of the other, and every placement in a scenario would then
    // be decided by a photo that was never asked about.
    let Some(&(a, b)) = PATTERNS.get(usize::from(mode)) else {
      panic!(
        "a scenario holds {} distinct photos and this one wanted {} — add a \
         direction to PATTERNS (green has room for \
         {} of them, so a wider encoding is the other way out) and keep \
         fixture_photos_name_themselves_without_tripping_dedup green",
        PATTERNS.len(),
        usize::from(mode) + 1,
        (255 - GREEN_BASE) / GREEN_STEP + 1,
      )
    };
    let green = GREEN_BASE + GREEN_STEP * i32::from(mode);
    // Normalised over the direction's own range, so a diagonal fills the frame as
    // fully as a horizontal one and the modes differ in shape, not in contrast.
    let (w, h) = (side as i32, side as i32);
    let (lo, hi) =
      (a.min(0) * w + b.min(0) * h, a.max(0) * w + b.max(0) * h);
    let img = RgbImage::from_fn(side, side, |x, y| {
      let v = (a * x as i32 + b * y as i32 - lo) * 255 / (hi - lo);
      image::Rgb([v as u8, green as u8, 200])
    });
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 92);
    enc.encode_image(&img).unwrap();
    buf
  }

  /// The `mode` a fixture photo was written with, read off the bytes a fake model
  /// is actually handed — the resized, re-encoded JPEG, not the file on the source
  /// drive. The other half of `make_jpeg_sized`, and the inverse of the green
  /// channel's encoding rather than a second guess at it.
  ///
  /// The mean of a thousand pixels is why a lossy round trip costs the reading
  /// nothing: one pixel's green is a rough guess at the number and a whole frame's
  /// is an exact one.
  fn mode_of(jpeg: &[u8]) -> u8 {
    let img = image::load_from_memory(jpeg)
      .expect("a model is handed a JPEG")
      .to_rgb8();
    let n = u32::from(img.width()) * u32::from(img.height());
    let mean =
      (img.pixels().map(|p| u32::from(p[1])).sum::<u32>() / n) as i32;
    // The nearest step, not the floor of it: a mean that came back a little low
    // still means the photo it was read off.
    ((mean - GREEN_BASE + GREEN_STEP / 2) / GREEN_STEP).max(0) as u8
  }

  /// What the fake judge says about one photo.
  #[derive(Clone, Copy)]
  enum Verdict {
    /// The questions named, and no others asked. Enough to place a photo:
    /// `classify` reads the excluded questions and the ones with no number.
    Say(&'static [(&'static str, f64)]),
    /// No answer at all — a 500, a stalled box, a body that will not parse. What
    /// happens to the photo then is the most expensive question in the tool:
    /// "duplicate" is terminal, so a failure that keeps its claim on the dedup
    /// index loses a whole burst for good.
    Dead,
  }

  /// A keeper: nothing the default exclusion list objects to.
  const KEEP: &[(&str, f64)] = &[("portrait", 0.9)];
  /// Inside the default band, so a human has to look.
  const UNSURE: &[(&str, f64)] = &[("blur", 0.5)];
  /// Past the band, and on the default list, so the photo is out.
  const BLUR: &[(&str, f64)] = &[("blur", 0.95)];
  const RECEIPT: &[(&str, f64)] = &[("document", 0.99)];
  /// Asked, and no probability came back. Not an unsure answer about this photo —
  /// a read that failed, which is why it asks a human whatever the band says.
  const NO_NUMBER: &[(&str, f64)] = &[("blur", f64::NAN)];

  /// A library and the decision model that judges it, so a scenario reads as a
  /// list of photos and the verdicts they get.
  ///
  /// Both halves are keyed by filename, which is the only spelling a scenario
  /// should have to use: `blur.jpg` is the one the model calls a blur. The judge
  /// recovers which photo it is being shown from the photo's own pixels
  /// (`make_jpeg_sized`), because a source path is the one thing a model never
  /// sees — and this tool is not about to leak one to make a test easier.
  struct Scenario {
    fx: Fixture,
    photos: Mutex<HashMap<String, (u8, Verdict)>>,
    /// How many photos reached the model. Some claims are about a count rather
    /// than a folder, and a floor that quietly asked anyway looks exactly like a
    /// floor that worked.
    asked: AtomicUsize,
    /// The next mode to hand out, so two photos are never the same photo.
    next: u8,
  }

  impl Scenario {
    fn new() -> Self {
      Self::tagged("decide")
    }

    /// The same library under the tag its scenario is named for. The tag is only
    /// ever the temp folder's name, but a suite this size fails in a directory a
    /// reader has to recognise.
    fn tagged(tag: &str) -> Self {
      Self {
        fx: Fixture::new(tag),
        photos: Mutex::new(HashMap::new()),
        asked: AtomicUsize::new(0),
        next: 0,
      }
    }

    /// One source photo, answered with `verdict` whenever the model is asked.
    fn photo(&mut self, name: &str, verdict: Verdict) -> &mut Self {
      self.sized(name, 96, verdict)
    }

    /// One source photo `side` pixels on a side. The size floor is judged on the
    /// original, so this is how a thumbnail gets into a scenario.
    fn sized(
      &mut self,
      name: &str,
      side: u32,
      verdict: Verdict,
    ) -> &mut Self {
      let mode = self.next;
      self.next += 1;
      make_jpeg_sized(&self.fx.s.join(name), mode, side);
      self
        .photos
        .lock()
        .unwrap()
        .insert(name.into(), (mode, verdict));
      self
    }

    /// A byte-identical copy of a photo already in the library, answered the same
    /// way. Exact duplicates are where a claim on the dedup index matters most.
    fn copy(&mut self, name: &str, of: &str) -> &mut Self {
      let (mode, verdict) =
        *self.photos.lock().unwrap().get(of).unwrap();
      std::fs::copy(self.fx.s.join(of), self.fx.s.join(name))
        .unwrap();
      self
        .photos
        .lock()
        .unwrap()
        .insert(name.into(), (mode, verdict));
      self
    }

    /// The same photo, written out a second time: a different file, the same
    /// pixels, so the content hash tells the two apart and the perceptual one
    /// cannot. That is `dup_near`, and this fixture is a `dup=0` — the edge of it.
    ///
    /// Deliberately *not* entered in the verdict table: a duplicate is never asked
    /// about, so if dedup ever failed to catch this the judge would answer for the
    /// photo it was copied from and `dup_near` would fall to zero saying so.
    ///
    /// `d=0` is worth having precisely because it is zero. A near-duplicate's whole
    /// record is one `d=` field on the keeper, and a reader that tested it as
    /// `dist != 0` instead of `dist.is_some()` would file this photo as an exact
    /// duplicate on the way back out of a JPEG that had to be re-read anyway.
    ///
    /// Same pixels, not a nudged picture, for a reason measured rather than guessed:
    /// a 96px gradient puts all its energy in one or two DCT coefficients and leaves
    /// the other sixty-two to be settled by the encoder's rounding, so *any* change to
    /// the frame — re-quantising it at another quality, shifting it, brightening it —
    /// moves the hash 10 to 18 bits, further than two unrelated fixture photos are
    /// required to be. Adding a subject to fix that makes two of the ten modes hash
    /// alike. On this generator the only stable near-duplicate is one that differs at
    /// the file level, which is a real thing that happens to real photos: the same
    /// frame exported twice, or padded by a transfer that was not told to be quiet.
    fn same_photo(&mut self, name: &str, of: &str) -> &mut Self {
      let bytes = std::fs::read(self.fx.s.join(of)).unwrap();
      let mut again = bytes.clone();
      // A well-formed JPEG comment, past the end-of-image marker where every decoder
      // stops reading: the file has to differ for the content hash's sake, and the
      // pixels must not, and this is the only place either is guaranteed. The length
      // counts itself, so `00 06` carries the four bytes after it.
      again.extend_from_slice(b"\xff\xfe\x00\x06edit");
      let (one, two) = (
        image::load_from_memory(&bytes)
          .expect("a fixture photo")
          .to_rgb8(),
        image::load_from_memory(&again)
          .expect("a second file holding a fixture photo")
          .to_rgb8(),
      );
      assert_ne!(
        again, bytes,
        "{name} is byte-identical to {of}, so rule 1 would file it as an \
         exact duplicate and this scenario would silently not be testing dedup"
      );
      assert_eq!(
        phash::phash(&one),
        phash::phash(&two),
        "{name} no longer decodes to {of}, so it is a near-duplicate of \
         nothing and the fixture above is what changed"
      );
      std::fs::write(self.fx.s.join(name), again).unwrap();
      self
    }

    /// A source this build has no decoder for: a RAW in a build without the
    /// feature, which is the default build.
    ///
    /// It is a *photo* as far as the walk is concerned — which is what naming so
    /// many RAW extensions in `decode::format_for_ext` is for — and it costs a run
    /// one row and nothing else: no read, no hash, no encode, no model call, no
    /// stop. Compile `raw` in and the same bytes reach the decoder and fail there,
    /// so the box reads the feature rather than assuming which of the two happens.
    fn unsupported(&mut self, name: &str) -> &mut Self {
      std::fs::write(
        self.fx.s.join(name),
        b"a RAW file wearing an extension",
      )
      .unwrap();
      self
    }

    /// Change what the model says about a photo already in the library, without
    /// touching the file: the way to make a re-ask mean something in a test is to
    /// move the answer, not the photo.
    fn say(
      &mut self,
      name: &str,
      answers: &'static [(&'static str, f64)],
    ) {
      let mut photos = self.photos.lock().unwrap();
      let (_, verdict) = photos.get_mut(name).expect("a known photo");
      *verdict = Verdict::Say(answers);
    }

    /// The model stops answering one photo that is already in the library: an
    /// endpoint that goes away between two runs, rather than one that never worked.
    fn die(&mut self, name: &str) -> &mut Self {
      let mut photos = self.photos.lock().unwrap();
      photos.get_mut(name).expect("a known photo").1 = Verdict::Dead;
      drop(photos);
      self
    }

    /// The config this library is configured for: two folders, one worker, and
    /// no size floor unless a test puts one back.
    fn config(&self) -> Config {
      self.fx.config()
    }

    /// A run over this library, with this scenario's judge and no description
    /// model — the ordinary case, and the one the plan says has never been
    /// executed: a decision made by a model, in a test.
    fn run(&self, cfg: &Config, opts: Options) -> Result<Summary> {
      self.judged(cfg, opts, None)
    }

    /// The same run with a description model in the room too: the caller turns
    /// `[describe].enabled` on and passes whatever the scenario wants said about
    /// whatever the pass asks.
    fn judged(
      &self,
      cfg: &Config,
      opts: Options,
      writer: Option<&dyn Writer>,
    ) -> Result<Summary> {
      // `run` validates and `ingest` trusts, which is the right split for
      // production and the wrong one for a scenario: an `exclude_categories`
      // typo matches no question, so nothing is excluded and a test blames the
      // classifier. The seam's premise is that these criteria are the ones the
      // fixture's verdicts mean, so check that here.
      cfg.validate()?;
      let judge = FakeJudge(|jpeg: &[u8]| {
        let mode = mode_of(jpeg);
        let answering = self.asked.fetch_add(1, Ordering::Relaxed);
        let verdict = self
          .photos
          .lock()
          .unwrap()
          .values()
          .find(|(m, _)| *m == mode)
          .map(|(_, v)| *v);
        match verdict {
          Some(Verdict::Say(answers)) => {
            Ok(Answers::complete(answers))
          }
          Some(Verdict::Dead) => {
            Err(anyhow!("the model refused this photo"))
          }
          None => Err(anyhow!(
            "asked about mode {mode} (photo {answering}), which is no photo \
             in this scenario"
          )),
        }
      });
      ingest(cfg, opts, &self.fx.db, Some(&judge), writer)
    }

    /// How many photos reached the model, across every run of this scenario.
    fn asked(&self) -> usize {
      self.asked.load(Ordering::Relaxed)
    }

    /// The `mode` one of this scenario's photos carries — the only identity a fake
    /// model can see.
    ///
    /// Provenance comes off before a photo reaches a model, so the pixels are the
    /// sole way a fixture can say which photo this is, and a caption that cannot name
    /// its own photo proves nothing about which file it landed in.
    ///
    /// A number rather than a name, because a name is not available: a copy and the
    /// photo it was copied from *are* the same photo, and a writer handed either file
    /// could no more tell them apart than a real model could.
    fn mode(&self, name: &str) -> u8 {
      self
        .photos
        .lock()
        .unwrap()
        .get(name)
        .unwrap_or_else(|| panic!("no photo {name} in this scenario"))
        .0
    }

    /// The manifest's row for one photo, as written.
    fn row(&self, name: &str) -> Record {
      let key = self.fx.s.join(name).to_string_lossy().into_owned();
      Manifest::open(&self.fx.db)
        .unwrap()
        .get(&key)
        .unwrap()
        .unwrap_or_else(|| panic!("no row for {name}"))
    }

    /// Which folder a photo's JPEG ended up in — the whole question this tool
    /// answers — or `none` when it wrote no file at all.
    fn landed_in(&self, name: &str) -> &'static str {
      let Some(out) = self.row(name).out_path else {
        return "none";
      };
      let parent = Path::new(&out).parent().unwrap();
      for (dir, folder) in
        [(&self.fx.f, "final"), (&self.fx.x, "exclude")]
      {
        if parent == dir.as_path() {
          return folder;
        }
      }
      panic!("{} is in neither of the two folders", out);
    }
  }

  /// Whether the manifest holds any row for a photo.
  ///
  /// A question the stopped run raises: "left alone" has to mean *not even recorded
  /// as seen*, or a run that stopped early has been writing claims about photos it
  /// never opened. `Scenario::row` panics on a missing row, which is right for every
  /// other test and wrong for this one.
  fn has_row(sc: &Scenario, name: &str) -> bool {
    let key = sc.fx.s.join(name).to_string_lossy().into_owned();
    Manifest::open(&sc.fx.db)
      .unwrap()
      .get(&key)
      .unwrap()
      .is_some()
  }

  /// What a folder holds, sorted: what an operator sees when they open it.
  fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
      .unwrap()
      .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
      .collect();
    names.sort();
    names
  }

  /// The promise the fake judge is built on, in both directions: a photo's pixels
  /// still say which photo they are after the resize and the re-encode a model is
  /// handed, and no two fixture modes are the same photo to dedup.
  ///
  /// The second half is the one worth keeping. If two modes hashed alike, a
  /// scenario's `dup_near` counter would be a fixture artefact and every placement
  /// below would be decided by a photo that was never asked about.
  #[test]
  fn fixture_photos_name_themselves_without_tripping_dedup() {
    let mut hashes: Vec<(u8, u64)> = Vec::new();
    for mode in 0..PATTERNS.len() as u8 {
      let jpeg = fixture_jpeg(mode, 96);
      assert_eq!(
        mode_of(&jpeg),
        mode,
        "a fixture photo has to tell a fake model which photo it is"
      );
      // The judge is handed the resized JPEG, not the 96px original.
      let resized = fixture_jpeg(mode, 32);
      assert_eq!(
        mode_of(&resized),
        mode,
        "and still at the size it sees"
      );
      let img = image::load_from_memory(&jpeg).unwrap().to_rgb8();
      hashes.push((mode, phash::phash(&img)));
    }
    for (a, ah) in &hashes {
      for (b, bh) in &hashes {
        if a < b {
          assert!(
            phash::hamming(*ah, *bh) > 6,
            "modes {a} and {b} are closer than the default near threshold, so a \
             scenario with both would file one as a duplicate of the other"
          );
        }
      }
    }
  }

  /// The claim this tool is built on, executed at last: sixteen probabilities go
  /// in and a folder comes out. A keeper and three exclusions — two of them clear
  /// objections, one a wobble — in one run, judged by one model. There is no
  /// third pile for the wobble: an unsure answer is an answer, and the folder it
  /// goes to says so.
  #[test]
  fn an_answer_is_what_puts_a_photo_in_a_folder() {
    let mut sc = Scenario::new();
    sc.photo("portrait.jpg", Verdict::Say(KEEP));
    sc.photo("wobbly.jpg", Verdict::Say(UNSURE));
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    sc.photo("receipt.jpg", Verdict::Say(RECEIPT));
    let cfg = sc.config();

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      (summary.wrote, summary.keepers, summary.exclusions),
      (4, 1, 3)
    );
    assert_eq!(
      sc.asked(),
      4,
      "every photo that reached a folder was asked"
    );
    assert_eq!(sc.landed_in("portrait.jpg"), "final");
    assert_eq!(sc.landed_in("wobbly.jpg"), "exclude");
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    assert_eq!(sc.landed_in("receipt.jpg"), "exclude");
    // One file per photo, in the pile the folders are for: the folders are what a
    // human reads, so a stray file is as wrong as a missing one.
    assert_eq!(listing(&sc.fx.f).len(), 1);
    assert_eq!(listing(&sc.fx.x).len(), 3);

    // And the row agrees with the folder. An exclusion is terminal the moment it is
    // written, so it is a status of its own and not merely `placed` with a decision
    // on it. The probabilities behind that word are the rest of the record: nothing
    // beside the row, or beside the file, explains an exclusion in prose any more.
    let row = sc.row("blur.jpg");
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("exclude"));
    assert!(
      row.answers.as_deref().is_some_and(|a| a.contains("blur")),
      "the question behind the word is stored with it: {:?}",
      row.answers
    );
  }

  /// `exclude_categories = []` is a setting and not a typo for "throw everything
  /// out": nothing leaves on the strength of what a photo *is*. The size floor is
  /// not a decision, so it is not on the list either, and it still applies.
  #[test]
  fn an_empty_exclusion_list_throws_nothing_out_on_content() {
    let mut sc = Scenario::new();
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    sc.sized("thumb.jpg", 40, Verdict::Say(KEEP));
    let mut cfg = sc.config();
    cfg.model.exclude_categories = vec![];
    cfg.output.min_long_side = 64;

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      (summary.exclusions, summary.too_small, summary.wrote),
      (0, 1, 2),
      "`exclude` counts the model's decisions and nothing excluded this; the one \
       photo out of the library is the thumbnail, and it is counted as the rule \
       that threw it out"
    );
    assert_eq!(
      sc.landed_in("blur.jpg"),
      "final",
      "a blur nobody objected to is a photo"
    );
    assert_eq!(sc.landed_in("thumb.jpg"), "exclude");
    let row = sc.row("blur.jpg");
    assert_eq!(row.status, Status::Placed);
    assert_eq!(row.decision.as_deref(), Some("keep"));
    // The thumbnail was excluded by a rule, and says so in the rule's own words
    // rather than as a decision the model made.
    let thumb = sc.row("thumb.jpg");
    assert_eq!(thumb.status, Status::Excluded);
    assert_eq!(thumb.decision, None, "a rule is not a decision");
    assert_eq!(thumb.error.as_deref(), Some("too small: 40x40"));
  }

  /// A question the model failed to answer is not a low score. Both are answers
  /// about the read rather than the photo, and the manifest keeps the *absence* as
  /// a `null`, because an exclusion nobody can explain is an exclusion nobody can
  /// safely leave out.
  #[test]
  fn a_question_answered_with_no_probability_is_not_a_low_score() {
    let mut sc = Scenario::new();
    sc.photo("unreadable.jpg", Verdict::Say(NO_NUMBER));
    sc.photo("sharp.jpg", Verdict::Say(&[("blur", 0.05)]));
    let cfg = sc.config();

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      (summary.keepers, summary.exclusions),
      (1, 1),
      "no number is not a confident no"
    );
    assert_eq!(sc.landed_in("unreadable.jpg"), "exclude");
    assert_eq!(sc.landed_in("sharp.jpg"), "final");

    let failed = sc.row("unreadable.jpg").answers.expect("asked");
    assert!(
      failed.contains("\"blur\":null"),
      "the row keeps the absence instead of dropping the question: {failed}"
    );
    assert!(
      !sc.row("sharp.jpg").answers.unwrap().contains("null"),
      "a low score is a number like any other, and reads back as one"
    );
  }

  /// The folders outrank the model, and the record says who spoke. A person
  /// drags a photo out of `exclude/` and into `final/`: an ordinary run reads the
  /// folder, and leaves the model's probabilities where they are — which is the
  /// only way a later reader can tell an overrule from an agreement.
  #[test]
  fn a_hand_move_outlasts_the_model_that_put_it_in_a_folder() {
    let mut sc = Scenario::new();
    sc.photo("may.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(sc.landed_in("may.jpg"), "exclude");

    // What a person does with a file manager, and the run that reads it.
    let out = PathBuf::from(sc.row("may.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.f);
    sc.run(&cfg, OFF).unwrap();

    let kept = sc.row("may.jpg");
    assert_eq!(sc.landed_in("may.jpg"), "final");
    assert_eq!(kept.decision.as_deref(), Some("keep"));
    let answers = kept.answers.expect("the model was asked");
    assert!(
      answers.contains("\"blur\":0.95"),
      "the model's word survives the overrule, so the two can be shown \
       apart: {answers}"
    );
    // Nothing was re-encoded to settle it either: the file the run moved is the
    // file the row points at, which is the whole reason accepting a pile is free.
    assert_eq!(
      sc.run(&cfg, OFF).unwrap().queued,
      0,
      "an accepted photo is finished work, not a row waiting to be re-made"
    );
  }

  /// Two photos, one answer, one config change — and the folders they end up in are
  /// different, which is the whole of the guard.
  ///
  /// `blur.jpg` is where the model put it and the criteria loosened, so it comes in.
  /// `may.jpg` carries the *same probabilities* and is standing in `final/` because a
  /// person dragged it there, and it stays. Nothing is asked of a model about either:
  /// the answers are on the rows, and the only question left is who put the file where
  /// it is — which is what comparing the folder against the **recorded** criteria
  /// answers, and the reason this replaced a flag that could only warn.
  #[test]
  fn loosening_the_criteria_lets_the_model_in_and_the_hand_alone() {
    let mut sc = Scenario::new();
    sc.photo("may.jpg", Verdict::Say(BLUR));
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    for name in ["may.jpg", "blur.jpg"] {
      assert_eq!(sc.landed_in(name), "exclude", "{name} as asked");
    }

    // One of them rescued, and settled by an ordinary run.
    let out = PathBuf::from(sc.row("may.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.f);
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(sc.landed_in("may.jpg"), "final");
    let asked = sc.asked();

    // Nothing objected to any more.
    let mut loose = sc.config();
    loose.model.review_lo = 0.99;
    sc.run(&loose, OFF).unwrap();

    assert_eq!(
      sc.landed_in("blur.jpg"),
      "final",
      "the model's own exclusion comes back in on the arithmetic alone"
    );
    assert_eq!(
      sc.landed_in("may.jpg"),
      "final",
      "and the rescue is not moved, because the folder already says what the new \
       criteria say — the pass had to tell the two apart, not just leave both"
    );
    assert_eq!(sc.asked(), asked, "and neither cost a model call");

    // The other direction, and the honest limit of the rule. Tightening past both
    // photos moves both out — including the rescue. The loosening run had already put
    // that folder and the recorded criteria in agreement, so nothing was left marking
    // the row as a hand's: the disagreement the guard protects had been settled by the
    // policy, which is exactly what the operator asked for. A hand is a move, not a
    // pin.
    let mut strict = sc.config();
    strict.model.review_lo = 0.1;
    sc.run(&strict, OFF).unwrap();
    for name in ["may.jpg", "blur.jpg"] {
      assert_eq!(
        sc.landed_in(name),
        "exclude",
        "{name} under the tighter floor: the arithmetic says out, and by now \
         nothing marks it as a hand's"
      );
    }

    // The same drag, made again. Now the folder is what disagrees with the recorded
    // criteria, so the guard holds with no memory of the first rescue at all — which
    // is the claim worth making: it is the folders that carry a person's word, and not
    // a flag or a counter that happens to be set.
    let out = PathBuf::from(sc.row("may.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.f);
    sc.run(&strict, OFF).unwrap();
    assert_eq!(
      sc.landed_in("may.jpg"),
      "final",
      "a rescue over criteria that still object outlasts the run after it"
    );
    assert_eq!(
      sc.landed_in("blur.jpg"),
      "exclude",
      "and the photo nobody argued with still goes where its numbers say"
    );
    assert_eq!(
      sc.asked(),
      asked,
      "none of the four runs above reached a model"
    );
  }

  /// A question the library was never asked is the one thing that still sends a
  /// placed photo back to the model, and it costs one question rather than a
  /// library-wide re-ask.
  #[test]
  fn a_question_nobody_was_asked_about_goes_back_to_the_model() {
    let mut sc = Scenario::new();
    sc.photo("keeper.jpg", Verdict::Say(KEEP));
    sc.photo("other.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(sc.asked(), 2);
    assert_eq!(
      sc.run(&cfg, OFF).unwrap().queued,
      0,
      "answers that cover the questions settle every row"
    );

    // A build that asks one more question: the rows written before it do not cover
    // it. Simulated by rewriting one row's answers in the shape an older set left —
    // the keeper only, so the count below says which row was revisited.
    let m = Manifest::open(&sc.fx.db).unwrap();
    let mut stale = sc.row("keeper.jpg");
    stale.answers = Some("{\"portrait\":0.9}".into());
    m.upsert(&stale).unwrap();
    drop(m);

    sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      sc.asked() - 2,
      1,
      "the row with the gap, and only it: `other.jpg` is terminal and stays that way"
    );
    assert!(
      Answers::from_json(sc.row("keeper.jpg").answers.as_deref().unwrap())
        .expect("readable")
        .covers_current(),
      "and the answer it wrote covers the questions, so no run asks again"
    );
  }

  /// The size floor runs before the model, and a count is the only way to know it:
  /// a floor that quietly asked anyway looks, from the folders, exactly like a
  /// floor that worked.
  #[test]
  fn a_photo_under_the_size_floor_never_reaches_the_judge() {
    let mut sc = Scenario::new();
    sc.sized("thumb.jpg", 40, Verdict::Say(KEEP));
    sc.photo("real.jpg", Verdict::Say(KEEP));
    let mut cfg = sc.config();
    cfg.output.min_long_side = 64;

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!((summary.too_small, summary.keepers), (1, 1));
    assert_eq!(
      sc.asked(),
      1,
      "the thumbnail is excluded before a request is built for it"
    );
  }

  /// A judge that cannot answer must give back its claim on the dedup index:
  /// "duplicate" is terminal, so a failure that keeps it files the rest of a burst
  /// as duplicates of a photo that was never placed. Two byte-identical files and
  /// a model that refuses both is the only way to watch the claim be given back.
  #[test]
  fn a_judge_that_fails_gives_back_its_claim_on_the_index() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Dead);
    sc.copy("b.jpg", "a.jpg");
    let cfg = sc.config();

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!(summary.errors, 2, "both were asked and both failed");
    assert_eq!(
      summary.dup_exact, 0,
      "the second was not filed as a duplicate of a photo that was never placed"
    );
    assert_eq!(summary.wrote, 0);
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.x).len()),
      (0, 0),
      "a failure writes nothing anywhere, which is what makes it retryable"
    );
    for name in ["a.jpg", "b.jpg"] {
      let row = sc.row(name);
      assert_eq!(row.status, Status::Error);
      assert!(
        row.out_path.is_none(),
        "{name} has no half-written claim on a folder to leave behind"
      );
    }
    assert_eq!(
      sc.asked(),
      2,
      "and neither was skipped as a duplicate"
    );
  }

  /// Retrying one of those is what the error row is for, and it needs no saying: the
  /// next run asks again and the photo gets placed for real. Nothing had to be
  /// cleaned up first, because the failed run left nothing to clean up.
  #[test]
  fn a_judge_that_starts_answering_finishes_the_job() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Dead);
    let cfg = sc.config();
    assert_eq!(sc.run(&cfg, OFF).unwrap().errors, 1);

    sc.say("a.jpg", KEEP);
    let retried = sc.run(&cfg, OFF).unwrap();
    assert_eq!(retried.wrote, 1);
    assert_eq!(sc.landed_in("a.jpg"), "final");
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.x).len()),
      (1, 0),
      "the one photo, in the one folder, with nothing left over"
    );
  }

  /// A model that answers nothing is not a library full of failures; it is an
  /// endpoint that is not there, and the run should find that out in eight photos
  /// rather than thirty thousand.
  ///
  /// What the stop is for is the queue it never walks. One photo costs three
  /// attempts and the sleeps between them, and since a failed row is now retried on
  /// every run, an unattended ingest against a wrong `[model].url` is days of
  /// requests producing nothing — and the same days again tomorrow.
  #[test]
  fn a_model_that_never_answers_stops_after_eight_photos() {
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Dead);
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      run.errors,
      describe::ABORT_AFTER,
      "eight photos asked, then the run stopped rather than working through the \
       library"
    );
    assert_eq!(
      run.stopped,
      Some(2),
      "and the two it never started are reported as still owed"
    );
    assert_eq!(
      sc.asked(),
      describe::ABORT_AFTER,
      "the number on the rows is the number of requests: it asked about nothing \
       it did not record"
    );
    // Left alone means left alone: not failed, not seen, not a row at all. The
    // next run against a live server starts them from nothing, which is the whole
    // reason stopping early is free rather than a run that has to be finished off.
    for name in ["p01.jpg", "p02.jpg"] {
      assert!(
        !has_row(&sc, name),
        "{name} was never opened, so it has no row claiming it failed"
      );
    }
    for name in ["p03.jpg", "p10.jpg"] {
      assert_eq!(
        sc.row(name).status,
        Status::Error,
        "{name} was asked"
      );
    }
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.x).len()),
      (0, 0),
      "and a stopped run leaves no files behind, so there is nothing to tidy \
       before the next one"
    );
  }

  /// A streak that arrives with the queue already drained is not a stop.
  ///
  /// Eight photos, every one refused: the streak is real, the endpoint is certainly
  /// down, and the failures are worth the `errors` they print — but no photo was
  /// left unstarted, so the sentence explaining how many are still owed and the two
  /// passes skipped because of it would both describe a hole this run did not make.
  /// One worker keeps the count exact, which is what makes this a hard assertion
  /// rather than the arithmetic the four-worker case has to settle for.
  #[test]
  fn a_streak_that_ends_the_queue_is_not_a_stop() {
    let mut sc = Scenario::new();
    for n in 1..=describe::ABORT_AFTER {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Dead);
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      run.errors,
      describe::ABORT_AFTER,
      "every photo was asked about, and refused"
    );
    assert_eq!(
      sc.asked(),
      describe::ABORT_AFTER,
      "the whole queue, because there was nothing else in it"
    );
    assert_eq!(
      run.stopped, None,
      "and nothing waits for the next run, so nothing says it does"
    );
  }

  /// A share that goes away mid-run is one fact about the mount, not one error per
  /// photo left on the queue.
  ///
  /// The read is the first thing `process_one` touches; after it fails the model is
  /// never asked and no file is written. Without a breaker the run would walk the
  /// rest of the queue marking every row `error` and printing a line for each, which
  /// buys nothing — the share is still gone — and leaves an error row per photo to
  /// be retried tomorrow. This is the same rule as the model's: eight in a row stops
  /// the queue, the rest are never opened, and the next run resumes from nothing.
  #[test]
  #[cfg(unix)]
  fn a_share_that_stops_reading_stops_the_run_after_eight_photos() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Say(KEEP));
    }
    for n in 1..=10 {
      let path = sc.fx.s.join(format!("p{n:02}.jpg"));
      std::fs::set_permissions(&path, Permissions::from_mode(0o000))
        .unwrap();
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();
    // Put the modes back before the asserts, so a failed one cannot leave an
    // unreadable tree for `TempDir` to trip over.
    for n in 1..=10 {
      let path = sc.fx.s.join(format!("p{n:02}.jpg"));
      std::fs::set_permissions(&path, Permissions::from_mode(0o600))
        .unwrap();
    }

    assert_eq!(
      run.errors, SOURCE_ABORT_AFTER,
      "eight unreadable sources in a row is the stop"
    );
    assert_eq!(
      run.stopped,
      Some(2),
      "and the two it never started are reported as still owed"
    );
    assert!(
      run.stop_by_source,
      "the line has to name the mounts, not the model"
    );
    assert_eq!(
      sc.asked(),
      0,
      "no unreadable photo reached the model"
    );
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.x).len()),
      (0, 0),
      "and a read that failed wrote nothing"
    );
    // The queue is the walk's sorted list taken from the back: p10 … p03 were
    // tried, p02 and p01 were never started.
    for name in ["p01.jpg", "p02.jpg"] {
      assert!(
        !has_row(&sc, name),
        "{name} was never opened, so it has no row saying it failed"
      );
    }
    for name in ["p03.jpg", "p10.jpg"] {
      assert_eq!(
        sc.row(name).status,
        Status::Error,
        "{name} was tried"
      );
    }
  }

  /// The other half of the source rule: read failures that are not consecutive do
  /// not add up to a missing share. A readable photo resets the streak, so a disk
  /// with a handful of unreadable files still gets its queue finished.
  #[test]
  #[cfg(unix)]
  fn source_read_failures_that_are_not_consecutive_do_not_stop_the_run(
  ) {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Say(KEEP));
    }
    // Queue order is p10 … p01; odd-numbered photos are the unreadable ones, so
    // every failure is followed or preceded by one that reads.
    for n in (1..=10).step_by(2) {
      let path = sc.fx.s.join(format!("p{n:02}.jpg"));
      std::fs::set_permissions(&path, Permissions::from_mode(0o000))
        .unwrap();
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();
    for n in (1..=10).step_by(2) {
      let path = sc.fx.s.join(format!("p{n:02}.jpg"));
      std::fs::set_permissions(&path, Permissions::from_mode(0o600))
        .unwrap();
    }

    assert_eq!(
      run.errors, 5,
      "five files genuinely could not be read"
    );
    assert_eq!(
      run.stopped, None,
      "and the run asked about every photo"
    );
    assert!(!run.stop_by_source);
    assert_eq!(run.wrote, 5, "the five readable photos were placed");
    assert_eq!(
      sc.asked(),
      5,
      "the five readable photos reached the model"
    );
  }

  /// The source stop's own line: it names the mounts and the name to check, because
  /// that is the thing to go and fix, and it is the one place the distinction from
  /// a model stop is read.
  #[test]
  fn a_stopped_source_run_names_the_mounts() {
    let line = Summary {
      stopped: Some(7),
      stop_by_source: true,
      ..Default::default()
    }
    .stopped_line()
    .expect("a stopped run");
    assert!(
      line
        .contains(&format!("{} photos in a row", SOURCE_ABORT_AFTER)),
      "{line}"
    );
    assert!(line.contains("[paths].sources"), "{line}");
    assert!(!line.contains("[model].url"), "{line}");
  }

  /// A row whose JPEG is still named but has lost its bytes is owed a rendering,
  /// not treated as settled.
  ///
  /// This is the state a crash leaves after the rename and the row write both
  /// returned success and the filesystem lost the data: `out_path` exists, so an
  /// `exists()` test says the photo is fine while it is 0 bytes. The re-render comes
  /// out of the row — folder, decision and answers are all still there — so the
  /// model is not asked again, and it writes back over the same name rather than
  /// pushing the photo to `-2` because the empty file held the name.
  #[test]
  fn an_empty_claimed_jpeg_is_made_again_in_place() {
    let mut sc = Scenario::new();
    sc.photo("keep.jpg", Verdict::Say(KEEP));
    sc.photo("drop.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    let first = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      (first.wrote, first.keepers, first.exclusions),
      (2, 1, 1),
      "one keeper and one exclusion to truncate"
    );

    let mut named = Vec::new();
    for name in ["keep.jpg", "drop.jpg"] {
      let out = sc.row(name).out_path.expect("placed");
      std::fs::write(&out, b"").unwrap();
      named.push((name, out));
    }

    let asked = sc.asked();
    let again = sc.run(&cfg, OFF).unwrap();

    assert_eq!(again.wrote, 2, "both empty files were re-rendered");
    assert_eq!(
      again.errors, 0,
      "an empty file is not an error any more"
    );
    assert_eq!(
      sc.asked(),
      asked,
      "the answers were on the row, so no model was asked"
    );
    for (name, out) in &named {
      assert_eq!(
        sc.row(name).out_path.as_deref(),
        Some(out.as_str()),
        "{name} kept the name its row already claimed"
      );
      assert!(
        std::fs::metadata(out).unwrap().len() > 0,
        "{name} was written back over the empty file"
      );
    }
    assert_eq!(
      listing(&sc.fx.f).len(),
      1,
      "no `-2` was made in final/"
    );
    assert_eq!(
      listing(&sc.fx.x).len(),
      1,
      "no `-2` was made in exclude/"
    );
  }

  /// The row lands before the JPEG takes its name, and this is what that buys: a
  /// manifest write that fails leaves no file a folder lists.
  ///
  /// Simulated with a trigger that refuses every insert into `photos`, which is the
  /// exact failure the order exists for. The bytes are staged in a `.part` file and
  /// nothing under `.jpg` is standing; once the trigger is lifted the next run fills
  /// the hole from scratch. In the old order the rename ran first, so this run
  /// would have left a finished-looking JPEG with no row and the next one would
  /// have pushed the photo to `-2`.
  #[test]
  fn a_failed_row_write_leaves_no_jpeg_in_the_folder() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();
    // Create the schema, then make every insert into `photos` fail.
    drop(Manifest::open(&sc.fx.db).unwrap());
    let conn = Connection::open(&sc.fx.db).unwrap();
    conn.execute_batch(
      "CREATE TRIGGER refuse_photo_insert BEFORE INSERT ON photos \
       BEGIN SELECT RAISE(ABORT, 'simulated manifest write failure'); END;",
    )
    .unwrap();
    drop(conn);

    let failed = sc.run(&cfg, OFF).unwrap();
    assert_eq!(failed.wrote, 0);
    assert_eq!(
      failed.errors, 1,
      "the failed row write is the one error"
    );
    let listed = listing(&sc.fx.f);
    assert!(
      !listed.iter().any(|n| n.ends_with(".jpg")),
      "no JPEG may be listed without a row claiming it: {listed:?}"
    );
    assert!(
      listed.iter().any(|n| n.ends_with(".jpg.part")),
      "the bytes should be staged and swept, not published: {listed:?}"
    );

    let conn = Connection::open(&sc.fx.db).unwrap();
    conn
      .execute_batch("DROP TRIGGER refuse_photo_insert")
      .unwrap();
    drop(conn);

    let again = sc.run(&cfg, OFF).unwrap();
    assert_eq!(again.wrote, 1, "the next run fills the hole");
    assert_eq!(listing(&sc.fx.f).len(), 1);
    assert!(listing(&sc.fx.f)[0].ends_with(".jpg"));
  }

  /// The case a rule that any early success disarms cannot see: a model that
  /// answers all morning and stops answering at photo nine.
  ///
  /// This is why the count is a streak. An endpoint that dies partway through — an
  /// OOM, a rebooted box, a share that went to sleep under the weights — has
  /// already succeeded, so "nothing has succeeded" is false for the rest of the run
  /// and every remaining photo pays three attempts and the sleeps. Since a photo
  /// essentially cannot refuse this request, eight in a row is about the endpoint no
  /// matter how well the first hour went.
  #[test]
  fn a_model_that_dies_halfway_stops_too() {
    let mut sc = Scenario::new();
    // The queue is the walk's sorted list taken from the back, so this is the
    // first photo handled and the nine below it are the ones that follow.
    sc.photo("zz-first.jpg", Verdict::Say(KEEP));
    for n in 1..=9 {
      sc.photo(&format!("d{n:02}.jpg"), Verdict::Dead);
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      run.wrote, 1,
      "the one photo answered before the model went away"
    );
    assert_eq!(
      run.errors,
      describe::ABORT_AFTER,
      "and eight in a row after it is the stop, whatever went before"
    );
    assert_eq!(
      run.stopped,
      Some(1),
      "the last photo was never opened"
    );
    assert_eq!(
      sc.asked(),
      describe::ABORT_AFTER + 1,
      "the keeper plus the eight: the run did not walk the rest of the queue"
    );
  }

  /// The other half of the rule, and the one that keeps it honest: failures that
  /// are *not* consecutive do not add up to a dead endpoint. Every answer resets
  /// the count, so a run that keeps getting through — even between failures, even
  /// after more than eight of them in total — finishes its queue.
  ///
  /// Written so the two rules disagree: eight failures counted in total, which a
  /// counter that only counted would have stopped on, and never more than four in a
  /// row.
  #[test]
  fn failures_that_are_not_consecutive_do_not_stop_the_run() {
    let mut sc = Scenario::new();
    // Taken from the back, the queue runs p10 … p01, and the keepers sit at p10
    // and p05: four failures, an answer, four failures.
    for n in 1..=10 {
      let verdict = if matches!(n, 5 | 10) {
        Verdict::Say(KEEP)
      } else {
        Verdict::Dead
      };
      sc.photo(&format!("p{n:02}.jpg"), verdict);
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      run.errors,
      8,
      "eight failures — enough to stop a run that counted failures rather than a \
       streak of them"
    );
    assert_eq!(
      run.stopped, None,
      "and the run asked about every photo it queued"
    );
    assert_eq!(sc.asked(), 10, "all ten, none left behind");
    assert_eq!(run.wrote, 2, "the two that were answered");
  }

  /// A photo that never reaches a model leaves the count alone, and that is the
  /// whole difference between this and a tally of the queue.
  ///
  /// A queue of refills — every photo re-rendered out of its own row, no request
  /// sent — is the shape that would fool a rule reading the queue instead of the
  /// endpoint. Read as successes it would hide a dead server forever; read as
  /// failures it would stop a run that was asking nothing at all. Neither happens,
  /// because the count moves only where a photo was actually handed to a model.
  #[test]
  fn a_run_that_asks_nothing_never_stops() {
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Say(KEEP));
    }
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();

    // The folders emptied by hand, and the endpoint dead for the run that notices.
    // Every one of these is owed a JPEG — and a owed JPEG is rendered out of the
    // row, so this run sends no request whatever.
    for n in 1..=10 {
      let name = format!("p{n:02}.jpg");
      let out = sc.row(&name).out_path.expect("placed");
      std::fs::remove_file(out).unwrap();
      sc.die(&name);
    }

    let run = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      run.wrote, 10,
      "the whole library re-rendered out of its own rows"
    );
    assert_eq!(
      run.errors, 0,
      "nothing failed, because nothing was asked"
    );
    assert_eq!(
      run.stopped, None,
      "ten photos with a dead model and no stop: the run asked nothing, so it has \
       nothing to report about the endpoint"
    );
    assert_eq!(
      sc.asked(),
      10,
      "the ten photos of the first run, and none of the second"
    );
  }

  /// The shared count is *shared*, which is the only thing a multi-worker scenario
  /// can prove and the one thing a single-worker one never can.
  ///
  /// Ten photos and four workers: a counter that each worker kept for itself would
  /// want eight failures apiece — thirty-two asks, more photos than a scenario can
  /// hold, since the fixture's distinct images top out at ten — so a per-thread
  /// version of this rule would walk all ten and never stop. What a shared counter
  /// makes observable is that the run asks about *fewer* than ten, and that is the
  /// only consequence the fixture can show: the queue is barely longer than
  /// `ABORT_AFTER + workers`, so the bound on the overshoot and the number of photos
  /// available are nearly the same number.
  ///
  /// Hence arithmetic rather than a fixed count. A worker can stand between its check
  /// and its pop at the moment the eighth failure lands, so the photos left unstarted
  /// are 0, 1 or 2 by timing; what may not move is that the reported stop and that
  /// leftover are the same fact, and that eight failures is what it took.
  #[test]
  fn the_stopped_count_is_shared_across_workers() {
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Dead);
    }
    let mut cfg = sc.config();
    cfg.workers.count = Some(4);

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      sc.asked(),
      run.errors,
      "every ask failed, so the two counts are the same number"
    );
    assert!(
      run.errors >= describe::ABORT_AFTER,
      "eight in a row is what it takes: {}",
      run.errors
    );
    assert!(
      run.errors <= describe::ABORT_AFTER + 3,
      "and at most one more photo per worker: {}",
      run.errors
    );
    // Four workers with ten photos: every one of them can be in flight before the
    // eighth failure lands, and a run that asked about the whole queue finished, so
    // it reports no stop at all. See the note on [`Summary::stopped`].
    let left = 10usize - run.errors;
    assert_eq!(
      run.stopped,
      (left > 0).then_some(left),
      "a stop is reported exactly when the streak left photos unstarted"
    );
  }

  /// The line a stopped run leaves under its summary, and the fact that only a
  /// stopped run leaves one.
  ///
  /// `main` prints this behind an `if let` and exits non-zero on the same `Option`,
  /// so nothing else in the suite touches the wording — and the wording is the whole
  /// interface for the rule: how many photos are still owed, which keys to go and
  /// check, and what else was skipped along with them. A run that stopped and said
  /// something vague is a run whose operator reads the log for a clue it already had.
  #[test]
  fn a_stopped_run_names_the_count_and_the_key() {
    let line = Summary {
      stopped: Some(34096),
      ..Default::default()
    }
    .stopped_line()
    .expect("a stopped run");
    assert!(
      line.contains(&format!(
        "{} photos in a row",
        describe::ABORT_AFTER
      )),
      "{line}"
    );
    // The number that is still owed, which is the reason to run it again.
    assert!(line.contains("34096"), "{line}");
    // Both keys, because either one on its own is a server that answers nothing:
    // the address is what answers, the name is what it answers to.
    assert!(line.contains("[model].url"), "{line}");
    assert!(line.contains("[model].name"), "{line}");
    // And the two passes skipped with it, so a library that is still uncaptioned
    // tomorrow is not a second mystery to chase.
    assert!(line.contains("captions"), "{line}");
    assert!(line.contains("occasion names"), "{line}");

    // Every other run says nothing: an ordinary run's last line is its summary.
    assert_eq!(Summary::default().stopped_line(), None);
  }

  /// Refused photos write no output and are retried on the next run.
  #[test]
  fn a_refused_photo_writes_nothing_and_is_asked_again() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Dead);
    sc.photo("b.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();

    let first = sc.run(&cfg, OFF).unwrap();
    assert_eq!((first.errors, first.wrote), (1, 1));
    assert_eq!(sc.landed_in("a.jpg"), "none");
    assert_eq!(listing(&sc.fx.f).len(), 1);
    assert_eq!(sc.asked(), 2, "the keeper and the refusal");

    // The refusal is still a to-do item, and there is no flag about it: a failed
    // target is a missing target. The retry asks again and still writes nothing.
    let again = sc.run(&cfg, OFF).unwrap();
    assert_eq!(again.errors, 1, "asked again, and failed again");
    assert_eq!(
      again.queued, 1,
      "the keeper is finished; the refusal is not"
    );
    assert_eq!(
      listing(&sc.fx.f).len(),
      1,
      "and the second run wrote no file for it either"
    );
    assert_eq!(
      sc.asked(),
      3,
      "only the refusal reached the model twice"
    );
  }

  /// The answers are written into the JPEG as well as the row, and a re-ask moves
  /// both. That is the whole point of the packet: it is what `rebuild` reads back
  /// when the manifest is gone, so a stale packet is a stale library.
  #[test]
  fn answers_reach_the_jpeg_and_a_re_ask_moves_them() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();

    let packet = |sc: &Scenario| {
      let out = sc.row("a.jpg").out_path.expect("placed");
      provenance::from_exif(&std::fs::read(out).unwrap())
        .unwrap()
        .expect("a keeper is stamped")
        .answers
        .expect("and carries the answers it was decided on")
    };
    let first = packet(&sc);
    assert!(first.contains("portrait"), "{first}");
    assert_eq!(
      first,
      sc.row("a.jpg").answers.expect("the row says it too"),
      "the file and the row agree, or one of them is a lie"
    );

    // The same library, and a model that has changed its mind about one photo.
    sc.say("a.jpg", BLUR);
    let again = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      again.queued, 0,
      "a decided photo is not reopened by an ordinary run, however the model's mind \
       would have changed"
    );

    // What does reopen it is a row whose answers predate the questions — the shape a
    // build that asked a different set leaves behind.
    let m = Manifest::open(&sc.fx.db).unwrap();
    let mut stale = sc.row("a.jpg");
    stale.answers = Some("{\"portrait\":0.9}".into());
    m.upsert(&stale).unwrap();
    drop(m);
    let asked = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      asked.queued, 1,
      "a question nobody answered is what sends a keeper back"
    );
    assert_eq!(sc.landed_in("a.jpg"), "exclude");
    let second = packet(&sc);
    // The answers it wrote are overwritten, not appended to: `portrait` is still a
    // key, because a complete answer answers every question, but the number it
    // carries is the new one. Asserted by the absence of the old verdict rather than
    // the presence of the new spelling, which would tie the test to whichever key
    // happens to sort last.
    assert!(second.contains("\"blur\":0.95"), "{second}");
    assert!(
      !second.contains("\"portrait\":0.9"),
      "the stale verdict is gone, not kept beside the fresh one: {second}"
    );
    assert_eq!(
      second,
      sc.row("a.jpg").answers.expect("in the row as well"),
      "and the two still agree afterwards"
    );
  }

  /// The second model, through the same seam: a keeper gets the sentence the
  /// writer wrote, in its row and in its JPEG, and a photo the decision threw out
  /// is never described at all — which is the whole reason the pass runs after
  /// triage rather than during it.
  ///
  /// The caption is named off the photo's own pixels, so the one under test is
  /// provably the sentence written about *this* keeper: a pass that mixed two
  /// files up would still put a plausible sentence somewhere.
  #[test]
  fn a_caption_lands_on_the_keeper_and_nowhere_else() {
    let mut sc = Scenario::new();
    sc.photo("keeper.jpg", Verdict::Say(KEEP));
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    let mut cfg = sc.config();
    cfg.describe.workers = 1;
    cfg.describe.enabled = true;

    let writer = FakeWriter::new(|_, prompt| {
      let jpeg = prompt.jpeg().expect(
        "a caption is written about a photo, not a paragraph",
      );
      let mode = mode_of(jpeg);
      Ok(format!("ALT: caption number {mode}\nLANDMARK: none"))
    });
    sc.judged(&cfg, OFF, Some(&writer)).unwrap();

    let keeper = sc.row("keeper.jpg");
    assert_eq!(
      writer.asked(),
      1,
      "the photo in `exclude/` was not described, and was not even asked about"
    );

    // In the file, merged with the packet that was already there: the merge is
    // what keeps the most expensive fact in a library readable without the tool,
    // and the rule is that adding a caption costs nothing that was already in it.
    let out = keeper.out_path.expect("a keeper has a JPEG");
    let packet = provenance::from_exif(&std::fs::read(&out).unwrap())
      .unwrap()
      .expect("a keeper is stamped");
    assert_eq!(packet.alt.as_deref(), Some("caption number 0"));
    assert_eq!(
      packet.answers, keeper.answers,
      "the decision the caption was written on top of is still in the file"
    );

    // And on the row, which is what the next caption pass resumes from — the
    // column is the marker, so a pass that wrote the file and not the row would
    // show up here as a keeper still waiting to be described. Landmarks are a
    // column rather than a packet field, and the prompt's `none` is a decline and
    // not a claim, so nothing in the library names a place.
    let m = Manifest::open(&sc.fx.db).unwrap();
    let counts = m.caption_counts().unwrap();
    assert_eq!(
      (counts.keepers, counts.described, counts.landmarks),
      (1, 1, 0)
    );
    assert!(
      m.caption_targets(false).unwrap().is_empty(),
      "the keeper is finished, so an overnight pass has nothing left to ask"
    );
  }

  #[test]
  fn a_failed_recaption_is_retried() {
    let mut sc = Scenario::tagged("caption-retry");
    sc.photo("a.jpg", Verdict::Say(KEEP));
    let mut cfg = sc.config();
    cfg.describe.enabled = true;

    let initial = FakeWriter::new(|_, _| {
      Ok("ALT: initial caption\nLANDMARK: none".to_string())
    });
    sc.judged(&cfg, OFF, Some(&initial)).unwrap();

    let manifest = Manifest::open(&sc.fx.db).unwrap();
    manifest.set_meta(CAPTION_PROMPT, "old prompt").unwrap();
    drop(manifest);

    let failing =
      FakeWriter::new(|_, _| Err(anyhow!("caption failed")));
    sc.judged(&cfg, OFF, Some(&failing)).unwrap();
    assert_eq!(
      Manifest::open(&sc.fx.db)
        .unwrap()
        .meta(CAPTION_PROMPT)
        .unwrap()
        .as_deref(),
      Some("old prompt"),
      "a partial pass must not make the old caption look current"
    );

    let retry = FakeWriter::new(|_, _| {
      Ok("ALT: replacement caption\nLANDMARK: none".to_string())
    });
    sc.judged(&cfg, OFF, Some(&retry)).unwrap();
    assert_eq!(retry.asked(), 1, "the failed keeper was asked again");
    let key = sc.fx.s.join("a.jpg").to_string_lossy().into_owned();
    assert_eq!(
      Manifest::open(&sc.fx.db)
        .unwrap()
        .caption_of(&key)
        .unwrap()
        .as_deref(),
      Some("replacement caption")
    );
  }

  /// The one ordering in step 5 that is not free: a label is made of the
  /// sentences under it, so the naming pass runs *after* the caption pass.
  ///
  /// Swap the two and nothing fails loudly — the pass still asks one question per
  /// afternoon and stores an answer — but the answer is built off "Notes written
  /// on the photos: none", and a thin label is a label: nothing overwrites a name
  /// that stands, so a first run with both settings on would spend a guess made
  /// from two category names on every afternoon of the library it was about to
  /// have the words for. `Names::bare` counts those; this is what keeps the count
  /// near zero.
  ///
  /// One fake answers both kinds of ask, because that is what one run is: a
  /// caption off the photo shown to it, a label out of the brief. The brief is
  /// kept rather than asserted from inside the closure so the failure prints what
  /// the model was actually handed.
  #[test]
  fn a_label_is_named_off_the_captions_of_its_own_run() {
    let mut sc = Scenario::tagged("name-after-captions");
    sc.photo("a.jpg", Verdict::Say(KEEP));
    sc.photo("b.jpg", Verdict::Say(KEEP));
    let mut cfg = sc.config();
    cfg.occasions.min_photos = 2;
    cfg.occasions.name = true;
    cfg.describe.workers = 1;
    cfg.describe.enabled = true;

    let briefs = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = briefs.clone();
    let writer =
      FakeWriter::new(move |_, prompt| match prompt.jpeg() {
        Some(jpeg) => Ok(format!(
          "ALT: caption number {}\nLANDMARK: none",
          mode_of(jpeg)
        )),
        None => {
          seen.lock().unwrap().push(prompt.instruction().into());
          Ok("NAME: two keepers, same afternoon".into())
        }
      });
    sc.judged(&cfg, OFF, Some(&writer)).unwrap();

    assert_eq!(
      writer.asked(),
      3,
      "two captions and one label, and no photo asked twice"
    );
    let briefs = briefs.lock().unwrap();
    assert_eq!(briefs.len(), 1, "two keepers make one afternoon");
    for mode in 0..2 {
      assert!(
        briefs[0].contains(&format!("caption number {mode}")),
        "the label is made of the captions this same run wrote: {}",
        briefs[0]
      );
    }
    assert!(
      !briefs[0].contains("nobody has described these yet"),
      "…and not out of the sentence an occasion with no captions gets: {}",
      briefs[0]
    );

    // And the label landed on the afternoon rather than on a photograph.
    let occasions = Manifest::open(&sc.fx.db)
      .unwrap()
      .occasions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap()
      .occasions;
    assert_eq!(
      occasions[0].name.as_deref(),
      Some("two keepers, same afternoon"),
      "the occasion is what got named"
    );
  }

  struct TempDir(PathBuf);
  impl TempDir {
    fn new(name: &str) -> Self {
      // Unique per call rather than per name: tests run in parallel, and two of
      // them asking for the same tag would share a tree that the first one to
      // finish deletes out from under the other.
      let p = std::env::temp_dir().join(format!(
        "pc-e2e-{}-{}-{}",
        std::process::id(),
        name,
        NEXT_TEMP.fetch_add(1, Ordering::SeqCst)
      ));
      let _ = std::fs::remove_dir_all(&p);
      std::fs::create_dir_all(&p).unwrap();
      Self(p)
    }
  }
  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  #[test]
  fn end_to_end_places_resizes_and_dedupes() {
    let src = TempDir::new("src");
    let fin = TempDir::new("fin");
    let exc = TempDir::new("exc");
    let state = TempDir::new("state");

    let s = src.0.join("s");
    let f = fin.0.join("f");
    let x = exc.0.join("x");
    std::fs::create_dir_all(&s).unwrap();

    make_jpeg(&s.join("a.jpg"), 0);
    make_jpeg(&s.join("b.jpg"), 0); // byte-identical to a.jpg -> dup_exact
    make_jpeg(&s.join("c.jpg"), 1); // distinct -> placed

    let mut cfg = Config {
      paths: Paths {
        library: None,
        sources: vec![s.clone()],
        final_dir: Some(f.clone()),
        exclude: Some(x.clone()),
      },
      ..Default::default()
    };
    cfg.output.long_side = 32; // force a resize from 96px
    cfg.output.min_long_side = 0; // test images are smaller than any sane floor
    let db = state.0.join("db.sqlite3");

    // The dry run must not populate the output dirs.
    std::fs::create_dir_all(&f).unwrap();
    std::fs::create_dir_all(&x).unwrap();

    // Dry run touches nothing.
    let dry = run(&cfg, DRY, &db).unwrap();
    assert_eq!(dry.scanned, 3);
    assert_eq!(dry.queued, 3);
    assert_eq!(dry.wrote, 0);
    assert!(std::fs::read_dir(&f).unwrap().next().is_none());

    let summary = kept(&cfg, &db).unwrap();
    assert_eq!(summary.scanned, 3);
    assert_eq!(summary.wrote, 2, "a (or b) and c should be placed");
    assert_eq!(
      summary.dup_exact, 1,
      "the byte-identical copy is skipped"
    );

    // Both keepers are in `final/` and `exclude/` is empty: the fake model minded
    // about nothing here, and a photo is only ever *out* because something said so.
    let placed: Vec<_> = std::fs::read_dir(&f)
      .unwrap()
      .map(|e| e.unwrap().path())
      .collect();
    assert_eq!(placed.len(), 2);
    assert!(
      std::fs::read_dir(&x).unwrap().next().is_none(),
      "nothing was objected to, so nothing went out"
    );

    // Each output is resized so its long side is 32.
    for p in &placed {
      let bytes = std::fs::read(p).unwrap();
      let img = image::load_from_memory(&bytes).unwrap();
      assert_eq!(
        img.width().max(img.height()),
        32,
        "long side should be 32 for {}",
        p.display()
      );
    }

    // Re-running is a no-op: nothing new to process.
    let again = kept(&cfg, &db).unwrap();
    assert_eq!(again.queued, 0, "second run should find nothing new");

    // Manifest reflects the outcome.
    let m = Manifest::open(&db).unwrap();
    assert_eq!(
      m.stats(0.5)
        .unwrap()
        .by_status
        .iter()
        .filter(|(k, _)| k == Status::Placed.as_str())
        .map(|(_, v)| *v)
        .sum::<i64>(),
      2
    );
    // Written bytes are counted, not the originals behind them.
    assert!(m.stats(0.5).unwrap().placed_out_bytes > 0);
  }

  struct Fixture {
    s: PathBuf,
    f: PathBuf,
    x: PathBuf,
    db: PathBuf,
    // Held so the folders survive the test body.
    _dirs: (TempDir, TempDir, TempDir, TempDir),
  }

  impl Fixture {
    fn new(tag: &str) -> Self {
      let src = TempDir::new(&format!("{tag}-src"));
      let fin = TempDir::new(&format!("{tag}-fin"));
      let exc = TempDir::new(&format!("{tag}-exc"));
      let state = TempDir::new(&format!("{tag}-state"));
      let s = src.0.join("s");
      let f = fin.0.join("f");
      let x = exc.0.join("x");
      for d in [&s, &f, &x] {
        std::fs::create_dir_all(d).unwrap();
      }
      Self {
        // `run` canonicalizes the source, and `Dirs::resolve` canonicalizes the two
        // output folders; a fixture that compares paths has to spell them the same
        // way. On macOS `/var` is a symlink to `/private/var`, so a fixture that
        // canonicalized only the sources looks at two different spellings of one
        // folder.
        s: std::fs::canonicalize(&s).unwrap(),
        f: std::fs::canonicalize(&f).unwrap(),
        x: std::fs::canonicalize(&x).unwrap(),
        db: state.0.join("db.sqlite3"),
        _dirs: (src, fin, exc, state),
      }
    }

    /// The same library with the two output folders *not* created: the state of a
    /// config file `init` has just written, which is the first thing anybody points
    /// `ingest` at.
    ///
    /// Every other fixture makes both folders, which is precisely why a run that
    /// refused to start without them passed the whole suite: the guard that proves a
    /// destination takes bytes reports a folder that is merely absent the same way it
    /// reports one that refuses them, and no fixture had an absent folder to prove it.
    fn without_folders(tag: &str) -> Self {
      let src = TempDir::new(&format!("{tag}-src"));
      let fin = TempDir::new(&format!("{tag}-fin"));
      let exc = TempDir::new(&format!("{tag}-exc"));
      let state = TempDir::new(&format!("{tag}-state"));
      let s = src.0.join("s");
      std::fs::create_dir_all(&s).unwrap();
      Self {
        s: std::fs::canonicalize(&s).unwrap(),
        f: fin.0.join("f"),
        x: exc.0.join("x"),
        db: state.0.join("db.sqlite3"),
        _dirs: (src, fin, exc, state),
      }
    }

    fn config(&self) -> Config {
      let mut cfg = Config {
        paths: Paths {
          library: None,
          sources: vec![self.s.clone()],
          final_dir: Some(self.f.clone()),
          exclude: Some(self.x.clone()),
        },
        // One worker: the order files are handled in stops depending on
        // thread timing.
        workers: Workers { count: Some(1) },
        ..Default::default()
      };
      cfg.output.long_side = 32;
      // Fixtures are 96px square, which is under any real size floor.
      cfg.output.min_long_side = 0;
      cfg
    }
  }

  /// A second source root, canonicalized the way `run` does it so rows can be
  /// looked up by the path they were keyed with.
  fn extra_root(tag: &str) -> (PathBuf, TempDir) {
    let dir = TempDir::new(tag);
    let s = dir.0.join("s");
    std::fs::create_dir_all(&s).unwrap();
    (std::fs::canonicalize(&s).unwrap(), dir)
  }

  /// Several roots are one library: the dedup index is shared, so a photo
  /// that lives on two drives is a duplicate, not two keepers.
  #[test]
  fn several_roots_are_walked_as_one_library() {
    let fx = Fixture::new("multi-root");
    let (s2, _keep) = extra_root("multi-root-extra");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&s2.join("a-copy.jpg"), 0); // the same shot, on the other drive
    make_jpeg(&s2.join("b.jpg"), 1);

    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), s2.clone()];

    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.scanned, 3);
    assert_eq!(
      summary.dup_exact, 1,
      "the copy on the other drive is the same photo"
    );
    assert_eq!(summary.wrote, 2);
  }

  /// Naming a root and a folder inside it must not walk the inner one twice:
  /// the second pass would file every photo as a duplicate of itself.
  #[test]
  fn a_root_nested_in_another_is_walked_once() {
    let fx = Fixture::new("nested-root");
    let sub = fx.s.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&sub.join("b.jpg"), 1);

    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), sub, fx.s.clone()];

    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.scanned, 2, "each photo is discovered once");
    assert_eq!(summary.dup_exact, 0);
    assert_eq!(summary.wrote, 2);
  }

  /// One unmounted drive must not look like a mass deletion, and must not
  /// stop the drives that are there from being ingested.
  #[test]
  fn a_missing_root_is_skipped_and_its_rows_left_alone() {
    let fx = Fixture::new("missing-root");
    let (s2, keep) = extra_root("missing-root-extra");
    make_jpeg(&s2.join("a.jpg"), 0);

    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), s2.clone()];
    assert_eq!(kept(&cfg, &fx.db).unwrap().wrote, 1);

    // The second drive goes away mid-life; the first keeps working.
    drop(keep);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      summary.wrote, 1,
      "the drive that is there is still processed"
    );
    assert_eq!(
      summary.gone, 0,
      "an unmounted share is not a deletion"
    );
    assert_eq!(summary.skipped_roots, 1);
  }

  /// The nastier version of a missing drive: the mountpoint still exists and
  /// still reads cleanly, so the scan is "complete" and the only evidence is
  /// that the root is empty. That must not retire its rows either.
  #[test]
  fn an_empty_root_does_not_retire_its_rows() {
    let fx = Fixture::new("empty-root");
    let (s2, _keep) = extra_root("empty-root-extra");
    make_jpeg(&s2.join("a.jpg"), 0);

    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), s2.clone()];
    assert_eq!(kept(&cfg, &fx.db).unwrap().wrote, 1);

    // Unmounted: the folder is still there, with nothing in it.
    std::fs::remove_file(s2.join("a.jpg")).unwrap();
    make_jpeg(&fx.s.join("b.jpg"), 1); // something new on the root that is there

    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.wrote, 1);
    assert_eq!(summary.gone, 0, "an empty root is not a deletion");
    assert_eq!(summary.skipped_roots, 1);
  }

  /// A photo that fails must give back its slot in the dedup index. If it
  /// keeps it, every later copy is recorded as a duplicate of a photo that was
  /// never placed — and "duplicate" is terminal, so a burst lost its first
  /// frame to one bad inference and then quietly lost the rest forever.
  #[test]
  fn a_failed_photo_does_not_swallow_the_photos_like_it() {
    let fx = Fixture::new("swallow");
    // Two byte-identical files that cannot be decoded, so both fail after
    // their content hash has already been reserved.
    std::fs::write(fx.s.join("a.jpg"), b"truncated download")
      .unwrap();
    std::fs::write(fx.s.join("b.jpg"), b"truncated download")
      .unwrap();
    let mut cfg = fx.config();
    cfg.model.url = Some("http://127.0.0.1:1".into());

    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 2, "both should be retried and fail");
    assert_eq!(
      summary.dup_exact, 0,
      "b must not be filed as a duplicate of a failure"
    );
    assert_eq!(summary.wrote, 0);
    assert!(std::fs::read_dir(&fx.f).unwrap().next().is_none());
    assert!(std::fs::read_dir(&fx.x).unwrap().next().is_none(),);
  }

  /// A rerun that fails must not take away the JPEG the previous run placed.
  #[test]
  fn a_failed_rerun_keeps_the_previous_output() {
    let fx = Fixture::new("keepy");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();

    let m = Manifest::open(&fx.db).unwrap();
    let out = m
      .get(&fx.s.join("a.jpg").to_string_lossy())
      .unwrap()
      .expect("row for a.jpg")
      .out_path
      .expect("a.jpg was placed");
    assert!(Path::new(&out).exists());

    // Different bytes, so the file looks changed and gets reprocessed...
    std::fs::write(fx.s.join("a.jpg"), b"truncated download")
      .unwrap();
    let mut cfg = fx.config();
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let summary = run(&cfg, OFF, &fx.db).unwrap();

    assert_eq!(
      summary.errors, 1,
      "the changed file should be retried"
    );
    assert!(
      Path::new(&out).exists(),
      "a failed rerun deleted the JPEG we already had: {out}"
    );
    // And the row still points at it, so it is not orphaned.
    let row = m
      .get(&fx.s.join("a.jpg").to_string_lossy())
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Error);
    assert_eq!(row.out_path.as_deref(), Some(out.as_str()));
  }

  /// A photo the model refuses to answer about writes nothing, and the next run
  /// asks it again. There is no third folder to hold the corpse.
  #[test]
  fn a_photo_the_model_refuses_is_retried_and_writes_nothing() {
    let fx = Fixture::new("refused");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.model.url = Some("http://127.0.0.1:1".into()); // nothing listens there

    let failed = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(failed.errors, 1);
    let m = Manifest::open(&fx.db).unwrap();
    let key = fx.s.join("a.jpg").to_string_lossy().into_owned();
    let row = m.get(&key).unwrap().expect("row for a.jpg");
    assert_eq!(row.status, Status::Error);
    assert!(
      row.out_path.is_none(),
      "nothing was written, so nothing is owned"
    );
    for dir in [&fx.f, &fx.x] {
      assert!(
        std::fs::read_dir(dir).unwrap().next().is_none(),
        "a refusal leaves no file in {}",
        dir.display()
      );
    }
    // The reason survives, because `stats` reads it off the row.
    assert_eq!(m.failures().unwrap().len(), 1);

    // The next run asks again — there is no flag about it — and this time places it.
    let retried = keep_everything(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(retried.wrote, 1);
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
  }

  /// A placed photo whose JPEG was deleted or moved by hand is invisible to
  /// the manifest: "placed" is terminal, so without statting the output the
  /// file is gone for good and every run cheerfully reports nothing to do.
  #[test]
  fn a_vanished_output_is_placed_again() {
    let fx = Fixture::new("vanish");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    assert_eq!(kept(&fx.config(), &fx.db).unwrap().wrote, 1);

    let m = Manifest::open(&fx.db).unwrap();
    let key = fx.s.join("a.jpg").to_string_lossy().into_owned();
    let out = m.get(&key).unwrap().unwrap().out_path.unwrap();
    std::fs::remove_file(&out).unwrap();

    let again = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      again.queued, 1,
      "the row is live again now that the file is gone"
    );
    assert_eq!(again.wrote, 1);
    assert!(
      Path::new(&out).exists(),
      "the name it owns is reused: {out}"
    );
  }

  /// The key a row is filed under.
  fn key(fx: &Fixture, name: &str) -> String {
    fx.s.join(name).to_string_lossy().into_owned()
  }

  /// Pretend this photo was answered by an older build: the row keeps everything
  /// except its probabilities, which go back to the sparse shape a smaller question
  /// set left.
  ///
  /// A decided photo reaching the model is what `--re-ask` used to arrange on
  /// demand, and the only thing that does it now is a gap between the answers on the
  /// row and the questions in this build — so every test that wants a placed photo
  /// asked about again needs this rather than a flag.
  fn asked_under_an_older_set(fx: &Fixture, name: &str) {
    let m = Manifest::open(&fx.db).unwrap();
    let mut row = m.get(&key(fx, name)).unwrap().expect("row");
    row.answers = Some("{\"blur\":0.01}".into());
    m.upsert(&row).unwrap();
  }

  /// Move a file's clock without touching its bytes: what a restore that preserved
  /// nothing, a `cp` without `-p`, or a share that re-exported a folder leaves behind.
  fn touch(path: &Path, secs: u64) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file
      .set_times(
        FileTimes::new()
          .set_modified(UNIX_EPOCH + Duration::from_secs(secs)),
      )
      .unwrap();
  }

  /// Rule 1: a source whose mtime moved is re-keyed, not re-encoded.
  ///
  /// The whole of the plan's cheapness claim, and the one that would be silently lost
  /// by a rule that fired on `Work` as well as on `Cache` — which is also why
  /// `Cause::Reask` is the one cause that ignores a matching hash: when it is the
  /// *record* that is in doubt, an answer for the old question set is no answer.
  #[test]
  fn touching_a_source_re_keys_it_rather_than_re_encoding_it() {
    let fx = Fixture::new("touched");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let first = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      first.asked, 1,
      "the counter moves when a photo really is asked, so the zero below \
       means something"
    );
    let out = out_path_of(&fx, "a.jpg");
    let bytes = std::fs::read(&out).unwrap();

    touch(&fx.s.join("a.jpg"), 1_700_000_000);
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(
      again.queued, 1,
      "the cache key did move, so it was looked at"
    );
    assert_eq!(
      again.wrote, 0,
      "and the content hash answered for it"
    );
    assert_eq!(
      again.asked, 0,
      "and the same is true of the expensive half: a photo re-met by hash \
       is not a photo re-decided"
    );
    assert_eq!(
      again.dup_exact, 0,
      "which is not the same as being a duplicate"
    );
    assert_eq!(again.rekeyed, 1, "{}", again.queued);
    assert_eq!(
      std::fs::read(&out).unwrap(),
      bytes,
      "the keeper is the same bytes it was, name and all"
    );
    assert_eq!(
      Manifest::open(&fx.db)
        .unwrap()
        .get(&key(&fx, "a.jpg"))
        .unwrap()
        .unwrap()
        .mtime_ns,
      1_700_000_000 * 1_000_000_000,
      "and the row now matches the file, so the next run does not look again"
    );
    assert_eq!(kept(&fx.config(), &fx.db).unwrap().queued, 0);
  }

  /// A moved cache key *and* a missing JPEG: the ordinary shape of a tidied-up library
  /// on a re-exported share, where every mtime moved and a few files were already
  /// cleared out of `exclude/`.
  ///
  /// Worth pinning separately from a plain refill because the two halves could each be
  /// right and still leave the library unable to finish: the missing file makes the run
  /// queue the photo, the moved key makes it look like new bytes, and only the content
  /// hash says otherwise — so the refill has to answer out of the row *and* write the
  /// fresh `(size, mtime)` on its way past, or the next run queues the same photo again
  /// forever. Hence the `todo: 0` at the end, which is the whole point of the test.
  ///
  /// Note it is `Work` that routes here, not `Cache`: a folder row that owes a JPEG is
  /// queued for that reason alone, whatever its cache key says, and `cause` returns
  /// before the key is ever consulted.
  #[test]
  fn a_touched_source_with_a_missing_jpeg_is_refilled_without_a_question(
  ) {
    let mut sc = Scenario::new();
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    let asked = sc.asked();

    touch(&sc.fx.s.join("blur.jpg"), 1_700_000_000);
    std::fs::remove_file(
      sc.row("blur.jpg").out_path.expect("its JPEG"),
    )
    .unwrap();
    let again = sc.run(&cfg, OFF).unwrap();

    assert_eq!(again.wrote, 1, "the missing target was made");
    assert_eq!(
      (again.keepers, again.exclusions),
      (0, 1),
      "as the exclusion the row already said it was"
    );
    assert_eq!(
      sc.asked() - asked,
      0,
      "and the answer came out of the row, not the model"
    );
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    let row = sc.row("blur.jpg");
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("exclude"));
    assert_eq!(
      row.mtime_ns,
      1_700_000_000 * 1_000_000_000,
      "and the cache key was refreshed on the way, so the next run looks at nothing"
    );
    assert_eq!(sc.run(&cfg, OFF).unwrap().queued, 0);
  }

  /// Rule 2: a renamed parent directory is a rename, not a loss.
  ///
  /// Before the cascade this was the silent one. The source arrived at a new path with
  /// the same bytes, the dedup index answered to the row under the *old* path, the
  /// photo was filed `dup_exact` of it, `mark_gone` then retired that row — and the
  /// JPEG in the output folder was left owned by a `gone` row: missing from `stats`,
  /// `occasions` and `grep`, visible in a rebuild only as a file nobody claims, and
  /// out of reach of every later run — a duplicate row is terminal, so nothing would
  /// have asked about it again.
  #[test]
  fn a_renamed_parent_directory_renames_the_row() {
    let fx = Fixture::new("renamed");
    let before_dir = fx.s.join("example-event-a");
    std::fs::create_dir_all(&before_dir).unwrap();
    make_jpeg(&before_dir.join("a.jpg"), 0);
    std::fs::copy(
      before_dir.join("a.jpg"),
      before_dir.join("a-copy.jpg"),
    )
    .unwrap();
    kept(&fx.config(), &fx.db).unwrap();

    let old = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .expect("row");
    let out = out_path_of(&fx, "example-event-a/a.jpg");

    // The folder is renamed. Nothing about the photo changed; only the string the
    // row is keyed by stopped existing.
    let after_dir = fx.s.join("example-event-b");
    std::fs::rename(&before_dir, &after_dir).unwrap();
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(
      again.renamed, 2,
      "the keeper moved, and so did the copy that shared its bytes"
    );
    assert_eq!(again.wrote, 0, "and no JPEG was written for either");
    assert_eq!(
      again.dup_exact, 0,
      "neither was filed as a duplicate of its own about-to-be-gone row"
    );
    assert_eq!(again.gone, 0, "and nothing was recorded as lost");

    let m = Manifest::open(&fx.db).unwrap();
    assert!(m
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .is_none());
    let moved = m
      .get(&key(&fx, "example-event-b/a.jpg"))
      .unwrap()
      .expect("the same row, under the new path");
    assert_eq!(moved.out_path.as_deref(), Some(out.as_str()));
    assert_eq!(moved.sha256, old.sha256);
    assert_eq!(moved.taken_at, old.taken_at);

    // The tie the content hash cannot break on its own: two rows carry one sha, and
    // each of the two files took the row that was called the same thing. Without the
    // name in it, the walk would hand the keeper's row — and the JPEG behind it — to
    // whichever of the two it reached first.
    let copy = m
      .get(&key(&fx, "example-event-b/a-copy.jpg"))
      .unwrap()
      .expect("the duplicate's row followed its own file");
    assert_eq!(copy.status, Status::DupExact);
    assert!(
      copy.out_path.is_none(),
      "a duplicate has no file of its own"
    );
    assert_eq!(
      copy.near_of.as_deref(),
      Some(
        key(&fx, "example-event-b/a.jpg").as_str()
      ),
      "and it names the keeper by the keeper's new path"
    );

    // The packet says where the photo comes from now — in the form the file was
    // already written in, which is v3 step 2's rule and not this pass's to bend.
    assert_eq!(again.restamped, 1);
    let in_file =
      provenance::from_exif(&std::fs::read(&out).unwrap())
        .unwrap()
        .expect("the keeper carries a packet");
    assert_eq!(
      in_file.identity,
      Identity::Plain(key(
        &fx,
        "example-event-b/a.jpg"
      )),
      "the whole path, in the file, with nothing to resolve"
    );
    // And the cluster still stands: the duplicate's `near_of` followed the rename, so
    // the pass finds its keeper instead of reporting the pair as ownerless.
    let pass = cluster::refresh(&m, IdentityForm::Plain).unwrap();
    assert_eq!(pass.orphaned, 0, "{}", pass.line());

    // The sentence the operator gets for free: after the run that renamed everything,
    // the read has nothing to complain about.
    let report = reported(&fx.config(), &fx.db);
    assert!(report.is_settled(), "{report:#?}");
  }

  /// A moved photo that owes a JPEG still follows its source, and then gets the
  /// file it owes.
  ///
  /// This is the third route to the outcome rule 2 exists to remove, and the one an
  /// earlier version of the rule left open by insisting a row be *finished* before it
  /// could be moved: a row that owns no JPEG had nothing to show and stayed put, while
  /// the dedup index answered for its bytes with that very row — so the photo was filed
  /// `dup_exact` of a row `mark_gone` retired a moment later, and duplicate rows are
  /// terminal.
  ///
  /// Reaching that shape is now a matter of deleting a JPEG, which is what the
  /// second half of this test is for as well: a folder's row with no file is a row
  /// owed one, and the run that finds it re-renders it rather than asking anybody. So
  /// the row is put back into the shape an older question set left too — the one thing
  /// that sends it to a model — and with that model unreachable it becomes a
  /// *failure* with no file, the other shape of the same hole. Note that even that row
  /// follows its source.
  ///
  /// The rename is not the whole answer here: the photo has no file and must get one.
  /// So the row moves, keeps what it knows, and the pass carries on.
  #[test]
  fn a_moved_failure_moves_and_is_then_repaired() {
    let fx = Fixture::new("moved-error");
    let before = fx.s.join("example-event-a");
    std::fs::create_dir_all(&before).unwrap();
    make_jpeg(&before.join("a.jpg"), 0);

    // Placed once, so the row has a content hash — which is what the dedup index
    // would otherwise answer with, against the row under the old path.
    let mut cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let out = out_path_of(&fx, "example-event-a/a.jpg");
    let sha = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .unwrap()
      .sha256
      .expect("a placed photo has a sha");

    // A hand deletes the JPEG and the model is unreachable *while the photo is being
    // asked about again*: an ordinary run re-renders the row's own answer and never
    // reaches a model at all, which is what a stored answer is for. So the row is put
    // back into the shape an older question set left, and that is what sends it back.
    // The row is now an `error` with no file to show for itself, which is the shape
    // that used to be left where its source was.
    asked_under_an_older_set(&fx, "example-event-a/a.jpg");
    std::fs::remove_file(&out).unwrap();
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let failed = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(failed.errors, 1);
    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .expect("the failed row");
    assert_eq!(row.status, Status::Error);
    assert!(
      !row
        .out_path
        .as_deref()
        .is_some_and(|p| Path::new(p).exists()),
      "the row owns nothing: {row:?}"
    );

    // The folder is renamed. The failed row owns no JPEG, and that is no longer a
    // reason to leave it where its source is not.
    std::fs::rename(&before, fx.s.join("example-event-d"))
      .unwrap();
    let fixed = fx.config();
    let again = kept(&fixed, &fx.db).unwrap();

    assert_eq!(
      again.dup_exact, 0,
      "not filed as a duplicate of a row this run retires"
    );
    assert_eq!(again.gone, 0, "and that row is not retired at all");
    assert_eq!(
      again.renamed, 1,
      "the failed row followed its source"
    );
    assert_eq!(
      again.wrote, 1,
      "and the photo it stands for got the JPEG it owed"
    );

    let m = Manifest::open(&fx.db).unwrap();
    assert!(m
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .is_none());
    let after = "example-event-d/a.jpg";
    let moved = m
      .get(&key(&fx, after))
      .unwrap()
      .expect("the row, moved and repaired");
    assert_eq!(moved.status, Status::Placed);
    assert_eq!(
      moved.sha256.as_deref(),
      Some(sha.as_str()),
      "and it is recognisably the same photo"
    );
    let written = moved.out_path.expect("a JPEG at last");
    assert!(Path::new(&written).exists(), "{written}");
    // The `rebuild --dry-run` the operator would run next has nothing to say: the
    // row is under the source's new path, and the JPEG it owns is on disk with a
    // packet inside it written from that source.
    let report = reported(&fx.config(), &fx.db);
    assert!(report.is_settled(), "{report:#?}");
  }

  /// A rename is not a re-decision, even when the row that moved has no JPEG and the
  /// path the file turned up under had no row at all.
  ///
  /// This is the one place the two rows a renamed folder leaves behind can be mixed
  /// up: the file arrives under a path the manifest has never seen, so its own row is
  /// empty, and the row that holds the answer only becomes that path's partway down
  /// [`process_one`] — after the row to re-render from has already been read. Getting
  /// it wrong asks the model about a photo whose folder settled months ago, and the
  /// answer is a folder. A hand's veto therefore walks out of `exclude/` and into
  /// `final/` on a run that never said it had decided anything.
  #[test]
  fn a_renamed_veto_is_refilled_in_the_folder_a_hand_left_it_in() {
    let fx = Fixture::new("renamed-veto");
    let before = fx.s.join("example-event-a");
    std::fs::create_dir_all(&before).unwrap();
    make_jpeg(&before.join("a.jpg"), 0);
    let cfg = fx.config();

    kept(&cfg, &fx.db).unwrap();
    move_to(
      &out_path_of(&fx, "example-event-a/a.jpg"),
      &fx.x,
    );
    kept(&cfg, &fx.db).unwrap();
    let a = key(&fx, "example-event-a/a.jpg");
    let veto = Manifest::open(&fx.db)
      .unwrap()
      .get(&a)
      .unwrap()
      .expect("the veto, read off the folder");
    assert_eq!(veto.status, Status::Excluded);
    assert_eq!(
      veto.decision.as_deref(),
      Some("keep"),
      "the disagreement that says a hand spoke"
    );

    // Reclaim the space, then rename the folder the source lives in. One run now
    // owes this photo a JPEG *and* has to work out which row owes it.
    std::fs::remove_file(veto.out_path.expect("the veto's JPEG"))
      .unwrap();
    std::fs::rename(&before, fx.s.join("example-event-d"))
      .unwrap();
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(again.renamed, 1, "the row followed its source");
    assert_eq!(again.wrote, 1, "and the JPEG it owed was written");
    assert_eq!(
      (again.keepers, again.exclusions),
      (0, 1),
      "written as the exclusion it already was, not as a fresh answer"
    );

    let after = "example-event-d/a.jpg";
    let m = Manifest::open(&fx.db).unwrap();
    let moved =
      m.get(&key(&fx, after)).unwrap().expect("the moved row");
    assert_eq!(moved.status, Status::Excluded);
    assert_eq!(
      moved.decision.as_deref(),
      Some("keep"),
      "the hand's word travelled with the row"
    );
    let written = PathBuf::from(
      moved.out_path.as_deref().expect("a JPEG at last"),
    );
    assert_eq!(
      written.parent(),
      Some(fx.x.as_path()),
      "`exclude/`, where the hand left it — a run that asked the model \
       instead of reading the row would have filed this in `final/`"
    );
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 0);
    assert!(reported(&fx.config(), &fx.db).is_settled());
  }

  /// The other direction on the same rule: a path the run cannot vouch for is not
  /// evidence of a move.
  ///
  /// A root that is unmounted, or that exists with nothing mounted on it, holds every
  /// path in it "missing" as far as this run can see. Renaming rows on that reading
  /// would move a library's records to wherever the last copy of a photo happened to
  /// be found, so an unread scan takes the proof away and the file is simply
  /// processed, the way it was before this step existed. And note what the run must
  /// *not* do either: the quiet root's row stays where it was, because the same
  /// silence that forbids the rename forbids retiring it.
  #[test]
  fn a_root_that_was_never_read_is_no_evidence_of_a_move() {
    let fx = Fixture::new("rename-blind");
    let (share, _keep) = extra_root("rename-blind-share");
    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), share.clone()];
    make_jpeg(&share.join("a.jpg"), 0);
    kept(&cfg, &fx.db).unwrap();

    // The share goes quiet — the mountpoint is there and nothing is on it — and the
    // same bytes turn up under the drive that is mounted.
    let bytes = std::fs::read(share.join("a.jpg")).unwrap();
    std::fs::remove_file(share.join("a.jpg")).unwrap();
    std::fs::write(fx.s.join("a.jpg"), &bytes).unwrap();

    let again = kept(&cfg, &fx.db).unwrap();
    assert_eq!(again.renamed, 0, "an unread root proves nothing");
    assert_eq!(again.gone, 0, "and it retires nothing either");
    assert_eq!(
      again.wrote + again.dup_exact,
      1,
      "the file is processed, which is what it was before rule 2 existed"
    );
    let m = Manifest::open(&fx.db).unwrap();
    let kept = m
      .get(&format!("{}/a.jpg", share.display()))
      .unwrap()
      .expect("the row under the quiet share is untouched");
    assert_eq!(kept.status, Status::Placed);
    assert!(m
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .is_some_and(|r| r.status == Status::DupExact
        || r.status == Status::Placed));
  }

  /// Where a photo's JPEG is right now, per the manifest.
  fn out_path_of(fx: &Fixture, name: &str) -> String {
    Manifest::open(&fx.db)
      .unwrap()
      .get(&key(fx, name))
      .unwrap()
      .expect("row")
      .out_path
      .expect("placed")
  }

  /// What a human does with a file manager.
  fn move_to(from: &str, dir: &Path) {
    let name = Path::new(from).file_name().unwrap();
    std::fs::rename(from, dir.join(name)).unwrap();
  }

  /// Moving a JPEG between folders is how a human overrides the model, and it
  /// has to settle *before* the run decides what needs doing: a row whose file
  /// moved looks exactly like a missing output, so getting the order wrong
  /// writes the photo a second time into the folder the row still names.
  #[test]
  fn folder_moves_drive_the_manifest() {
    let fx = Fixture::new("moves");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    assert_eq!(kept(&fx.config(), &fx.db).unwrap().wrote, 2);

    // One keeper dragged out of the library by a hand.
    move_to(&out_path_of(&fx, "b.jpg"), &fx.x);

    let again = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      again.queued, 0,
      "triaged photos must not be processed again"
    );
    assert_eq!(again.wrote, 0);

    let m = Manifest::open(&fx.db).unwrap();
    let accepted = m.get(&key(&fx, "a.jpg")).unwrap().unwrap();
    assert_eq!(accepted.status, Status::Placed);
    assert_eq!(
      accepted.decision.as_deref(),
      Some("keep"),
      "final/ means accepted"
    );
    let vetoed = m.get(&key(&fx, "b.jpg")).unwrap().unwrap();
    assert_eq!(vetoed.status, Status::Excluded);
    assert_eq!(
      vetoed.decision.as_deref(),
      Some("keep"),
      "the folder says where the photo lives now; `decision` still says who \
       spoke, which is all that tells a veto apart from an exclusion"
    );

    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(&fx.x).unwrap().count(), 1);
  }

  /// Every folder is a gesture, and the gestures are reversible: a keeper can be
  /// sent out of the library, and an exclusion undone by moving the file back
  /// where it came from. What no move changes is who spoke — `decision` keeps the
  /// last word the model said, which is the only way a later reader can tell a
  /// veto from an agreement.
  #[test]
  fn folder_moves_are_reversible() {
    let fx = Fixture::new("reverse");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();
    let a = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();

    // A keeper sent out of the library…
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    kept(&fx.config(), &fx.db).unwrap();
    let vetoed = m.get(&a).unwrap().unwrap();
    assert_eq!(vetoed.status, Status::Excluded);
    assert_eq!(
      vetoed.decision.as_deref(),
      Some("keep"),
      "out of the library, and the manifest still says who decided it"
    );

    // …and back again.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.f);
    kept(&fx.config(), &fx.db).unwrap();
    let undone = m.get(&a).unwrap().unwrap();
    assert_eq!(undone.status, Status::Placed);
    assert_eq!(undone.decision.as_deref(), Some("keep"));
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(&fx.x).unwrap().count(), 0);
  }

  /// Step 2's flip, in one folder: `exclude/` is the record of what is out, so
  /// emptying it is not a decision anybody made — it is a library missing two
  /// files. The next run writes them again, with the words and the probabilities
  /// the rows already hold, and asks the model nothing at all.
  ///
  /// One of the two exclusions is a hand's, so the refill cannot be a re-decision:
  /// a veto's row carries `keep` under an `excluded` status, and the only way to
  /// tell the two exclusions apart afterwards is that neither word moved.
  #[test]
  fn an_emptied_exclude_folder_comes_back_without_a_single_question()
  {
    let mut sc = Scenario::new();
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    sc.photo("sharp.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    // A hand vetoes the keeper, so both folders' rows are exclusions now.
    let out = PathBuf::from(sc.row("sharp.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.x);
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(listing(&sc.fx.x).len(), 2);
    assert_eq!(listing(&sc.fx.f).len(), 0);
    let asked = sc.asked();
    let names = listing(&sc.fx.x);

    // What a person does to reclaim space, and the run that reads it back.
    for name in &names {
      std::fs::remove_file(sc.fx.x.join(name)).unwrap();
    }
    let again = sc.run(&cfg, OFF).unwrap();

    assert_eq!(again.wrote, 2, "both files are targets again");
    assert_eq!(
      sc.asked() - asked,
      0,
      "and the answers came out of the rows, which is the whole point"
    );
    assert_eq!(
      listing(&sc.fx.x),
      names,
      "the same two photos, in the same folder"
    );
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    assert_eq!(sc.landed_in("sharp.jpg"), "exclude");
    let veto = sc.row("sharp.jpg");
    assert_eq!(
      veto.decision.as_deref(),
      Some("keep"),
      "a hand's answer is not re-derived from the probabilities behind it"
    );
    assert_eq!(
      sc.row("blur.jpg").decision.as_deref(),
      Some("exclude")
    );
    assert_eq!(
      sc.run(&cfg, OFF).unwrap().queued,
      0,
      "and the library is finished again, not waiting for another pass"
    );
  }

  /// The same flip with no model in the room, and one folder emptied while the
  /// other keeps its file: only what is missing is written, and the keeper is
  /// neither touched nor re-asked.
  #[test]
  fn a_deleted_exclusion_is_written_and_its_neighbour_left_alone() {
    let fx = Fixture::new("exclude-gone");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let first = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(first.asked, 2, "two photos, two questions");
    // A veto, and the run that reads it off the folder.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    let vetoed = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      vetoed.asked, 0,
      "a JPEG dragged into `exclude/` is an answer, and costs no request"
    );
    let a = key(&fx, "a.jpg");
    assert_eq!(
      Manifest::open(&fx.db)
        .unwrap()
        .get(&a)
        .unwrap()
        .unwrap()
        .status,
      Status::Excluded
    );
    let b_out = out_path_of(&fx, "b.jpg");
    let b_bytes = std::fs::read(&b_out).unwrap();

    std::fs::remove_file(out_path_of(&fx, "a.jpg")).unwrap();
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(
      again.wrote, 1,
      "one file was missing, so one was made"
    );
    assert_eq!(
      again.asked, 0,
      "and it was written out of the row. `wrote` counts a re-render and a \
       fresh decision alike, so this is the only number on the line that says \
       which"
    );
    let row =
      Manifest::open(&fx.db).unwrap().get(&a).unwrap().unwrap();
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("keep"));
    assert!(
      Path::new(&row.out_path.clone().unwrap()).exists(),
      "the exclusion is a file again"
    );
    assert!(std::fs::read_dir(&fx.f).unwrap().next().is_some());
    assert_eq!(
      std::fs::read(&b_out).unwrap(),
      b_bytes,
      "the keeper that was standing was not rewritten"
    );
  }

  /// A read reports what the folders say: the moves `ingest` would apply, the files it
  /// would re-create, and the files with no row behind them. And it writes nothing.
  ///
  /// The re-create list holds one file from each folder, because that is the claim
  /// step 2 is built on: both folders are records, so a hole in either is owed a
  /// target, and an exclusion is not "somebody emptied the folder on purpose".
  #[test]
  fn a_read_reports_what_the_folders_say() {
    let fx = Fixture::new("read");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    make_jpeg(&fx.s.join("c.jpg"), 2);
    kept(&fx.config(), &fx.db).unwrap();

    let clean = reported(&fx.config(), &fx.db);
    assert!(
      clean.is_settled(),
      "a fresh library has nothing to report"
    );

    // A veto, settled, so `a` is an exclusion with a file before the deleting starts.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    kept(&fx.config(), &fx.db).unwrap();

    // A file put in by hand that no row stands behind, one JPEG gone from each of the
    // two folders, and a third drag this read must report rather than settle.
    make_jpeg(&fx.f.join("stray.jpg"), 1); // no row: hand-copied in
    std::fs::remove_file(out_path_of(&fx, "a.jpg")).unwrap();
    std::fs::remove_file(out_path_of(&fx, "b.jpg")).unwrap();
    move_to(&out_path_of(&fx, "c.jpg"), &fx.x);

    let report = reported(&fx.config(), &fx.db);
    let mut missing = missing_of(&report);
    missing.sort();
    assert_eq!(
      missing,
      vec![key(&fx, "a.jpg"), key(&fx, "b.jpg")],
      "one hole in each folder, and the read is owed one finding apiece"
    );
    assert_eq!(
      moved_of(&report),
      vec![(key(&fx, "c.jpg"), Folder::Exclude)],
      "and the gesture that is still waiting is the third photo, not the \
       settled veto"
    );
    // The hand-copied JPEG is not an orphan: it was read, and what it said was *no
    // packet*. `orphan` is the word for a file that named a source no row stands
    // behind, and this one named nothing — so the finding says what the file said
    // rather than what the listing could only guess.
    assert_eq!(unstamped_of(&report), vec![fx.f.join("stray.jpg")]);
    assert!(orphans_of(&report).is_empty(), "{:#?}", report.findings);
    // Reading the folders must not have changed any row.
    let a = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(
      a.decision.as_deref(),
      Some("keep"),
      "a report applies nothing: the folder is vetoed, the row is untouched"
    );
  }

  /// The comparison a filename cannot make. A keeper's name carries the capture
  /// second and 32 bits of the perceptual hash, so a file swapped in by hand has
  /// to be a photo that still hashes close enough to deserve the name it was
  /// given; `sha=` is what says whether it came from the source the row hashed,
  /// and that is a claim the name can never carry.
  #[test]
  fn a_read_flags_a_file_that_disagrees_with_its_row() {
    let fx = Fixture::new("read-sha");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    kept(&fx.config(), &fx.db).unwrap();

    let clean = reported(&fx.config(), &fx.db);
    assert_eq!(
      clean.agreed, 2,
      "both keepers say what their rows say"
    );
    assert!(disagrees_of(&clean).is_empty());
    let recorded = row_sha(&fx, "a.jpg");

    // One packet rewritten to claim somebody else's bytes: the same name and the
    // same pixels, and a claim about its source the row can disprove.
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    let (lied, _) =
      provenance::restamp(&std::fs::read(&a).unwrap(), |p| {
        p.sha256 = Some("0".repeat(64))
      })
      .unwrap();
    std::fs::write(&a, &lied).unwrap();

    let report = reported(&fx.config(), &fx.db);
    let against = disagrees_of(&report);
    assert_eq!(against.len(), 1, "{:?}", against);
    assert_eq!(against[0].0, a);
    assert_eq!(against[0].1, key(&fx, "a.jpg"));
    assert_eq!(against[0].2, vec!["sha"]);
    assert_eq!(report.agreed, 1, "the other keeper still agrees");
    assert!(
      moved_of(&report).is_empty() && missing_of(&report).is_empty(),
      "the folders themselves have nothing to complain about"
    );
    assert_eq!(
      row_sha(&fx, "a.jpg"),
      recorded,
      "a read reports and never corrects"
    );
  }

  /// A gesture a file manager renumbered is a photo the report still asks about.
  ///
  /// The cheap pass opens a file whose name no row claims for one reason: to find the
  /// row it belongs to, by `sha=`. Having bought that read it has to *use* it. Skipping
  /// the comparison left a hidden photo — the one photo the pass went looking for — as
  /// the one photo nothing was asked of, and quietly under-counted `agreed`, which is
  /// the number that claims the sweep read the library rather than skipping past it.
  ///
  /// `sha=` is left truthful here on purpose: it is what finds the row. `phash=` is the
  /// lie, and it is the other claim the *old name* used to vouch for, which is exactly
  /// what a rename takes away.
  #[test]
  fn a_renamed_file_is_still_asked_where_it_came_from() {
    let fx = Fixture::new("read-renamed");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    kept(&fx.config(), &fx.db).unwrap();

    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    let (lied, _) =
      provenance::restamp(&std::fs::read(&a).unwrap(), |p| {
        p.phash = Some("f".repeat(16))
      })
      .unwrap();
    std::fs::write(&a, &lied).unwrap();

    // Both moved into `exclude/` under a *new* name, which is what a file manager
    // makes of a collision and what `photo-frame`'s hide is: the photo moves, and the
    // basename stops being how anyone finds its row.
    std::fs::rename(&a, fx.x.join("a (1).jpg")).unwrap();
    std::fs::rename(
      PathBuf::from(out_path_of(&fx, "b.jpg")),
      fx.x.join("b (1).jpg"),
    )
    .unwrap();

    let report = reported(&fx.config(), &fx.db);
    assert_eq!(
      moved_of(&report),
      vec![
        (key(&fx, "a.jpg"), Folder::Exclude),
        (key(&fx, "b.jpg"), Folder::Exclude),
      ],
      "both found by content rather than by name: {:?}",
      report.findings
    );
    let against = disagrees_of(&report);
    assert_eq!(against.len(), 1, "{:?}", against);
    assert_eq!(against[0].0, fx.x.join("a (1).jpg"));
    assert_eq!(
      against[0].2,
      vec!["phash"],
      "the renamed file was asked the same question a named one is"
    );
    assert_eq!(
      report.agreed, 1,
      "and the honest renamed file counts as read: a gesture found by content \
       is not a file the sweep skipped"
    );
  }

  /// The sha the ingest recorded for one source.
  fn row_sha(fx: &Fixture, name: &str) -> String {
    Manifest::open(&fx.db)
      .unwrap()
      .get(&key(fx, name))
      .unwrap()
      .unwrap()
      .sha256
      .expect("a placed row carries the sha of its source")
  }

  /// Which form a file is written in is told by the keys inside it and never by
  /// what config says now, so a read takes a `name`-mode keeper against the row
  /// in `name` form even in a library whose config has since moved to `plain`.
  /// Reading the file under the form it does not use would report every file in
  /// the library as swapped.
  #[test]
  fn a_read_takes_a_file_in_the_form_the_file_is_in() {
    let fx = Fixture::new("read-identity");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();

    let mut cfg = fx.config();
    cfg.output.identity = IdentityForm::Plain;
    let report = reported(&cfg, &fx.db);
    assert!(
      disagrees_of(&report).is_empty(),
      "the config moved on and the file did not, which is the design"
    );
    assert_eq!(report.agreed, 1);

    // And the same file *is* a finding when its identity really is someone
    // else's: a caption pass merges a packet, so this is what a merged-in claim
    // from the wrong source looks like.
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    let (lied, _) =
      provenance::restamp(&std::fs::read(&a).unwrap(), |p| {
        p.identity = Identity::Plain("/somewhere/else/a.jpg".into())
      })
      .unwrap();
    std::fs::write(&a, &lied).unwrap();
    let report = reported(&cfg, &fx.db);
    let against = disagrees_of(&report);
    assert_eq!(against.len(), 1);
    assert_eq!(against[0].2, vec!["source"]);
  }

  /// A file with no packet and a file that could not be read are different
  /// findings, and neither is the other: `Absent` is evidence about a photo, and
  /// `Unreadable` is evidence about the read.
  #[test]
  fn a_read_tells_an_unstamped_file_from_one_it_could_not_read() {
    let fx = Fixture::new("read-states");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    kept(&fx.config(), &fx.db).unwrap();

    // `a`: a real JPEG, ours by name and stamped by nobody.
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    make_jpeg(&a, 0);
    // `b`: bytes that are not a JPEG at all.
    let b = PathBuf::from(out_path_of(&fx, "b.jpg"));
    std::fs::write(&b, b"a text file wearing a photo's name")
      .unwrap();

    let report = reported(&fx.config(), &fx.db);
    assert_eq!(
      unstamped_of(&report),
      vec![a],
      "no packet, and the file said so"
    );
    let unread = unreadable_of(&report);
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].0, b);
    assert!(
      !unread[0].1.is_empty(),
      "the reason is what the operator acts on"
    );
    assert!(disagrees_of(&report).is_empty());
    assert_eq!(report.agreed, 0);
  }

  /// A failure that wrote nothing gives a rebuild nothing to compare. The source is
  /// untouched, the reason is on the row, and an error is a to-do item rather than a
  /// status a folder can hold — so the photo is absent from the report for the same
  /// reason it is absent from the library.
  #[test]
  fn a_failed_photo_with_no_file_gives_check_nothing_to_compare() {
    let fx = Fixture::new("read-error");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    // A server that is not there: the conversion succeeds and only the decision
    // fails, which used to be the case that left both a bare row and a stamped
    // JPEG in a third folder for a rebuild to have to make excuses about.
    cfg.model.url = Some("http://127.0.0.1:1".into());

    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 1);
    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Error);
    assert!(
      row.sha256.is_none() && row.phash.is_none() && row.out_path.is_none(),
      "the row knows the failure and nothing else a file could also claim"
    );

    let report = reported(&cfg, &fx.db);
    assert!(report.is_settled(), "{report:#?}");
    assert_eq!(
      report.agreed, 0,
      "and nothing was asked, because there was no file to ask"
    );
  }

  /// The other shape of a failure, and the one with a file to disagree with: a run
  /// that re-asks a placed photo and cannot reach the model leaves the JPEG a previous
  /// run placed standing in `final/` under a row that calls the photo unfinished.
  ///
  /// Both halves are the design — a transient failure must not cost a photo, and a
  /// run that failed to ask must not re-decide one — so the read settles nothing
  /// here. What it may not do is report *agreement*: `ls final/` says keeper, the row
  /// says failure, and that pair is exactly the sentence the report exists to read
  /// out.
  #[test]
  fn a_failed_re_ask_reports_the_file_its_row_left_behind() {
    let fx = Fixture::new("read-unfiled");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let out = PathBuf::from(out_path_of(&fx, "a.jpg"));

    asked_under_an_older_set(&fx, "a.jpg");
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let failed = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(failed.errors, 1);
    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Error);
    assert!(out.exists(), "the photo an earlier run placed is kept");
    assert_eq!(
      row.out_path.as_deref(),
      Some(out.to_string_lossy().as_ref()),
      "and the row still owns it, which is what lets a later success clear it"
    );

    let report = reported(&cfg, &fx.db);
    assert_eq!(
      unfiled_of(&report),
      vec![(key(&fx, "a.jpg"), Folder::Final)],
      "the file says keeper and the row does not"
    );
    assert!(
      moved_of(&report).is_empty() && missing_of(&report).is_empty(),
      "and it is neither a gesture to apply nor a target to re-create: \
       {:#?}",
      report.findings
    );
    assert!(
      disagrees_of(&report).is_empty(),
      "and not a disagreement either — the file and the row agree about the photo"
    );

    // The remedy, and the only one: the next run asks again about the failed row and
    // settles it without moving the photo.
    let settled = keep_everything(&fx.config(), OFF, &fx.db).unwrap();
    assert_eq!(settled.wrote, 1);
    assert!(reported(&fx.config(), &fx.db).is_settled());
  }

  /// A `gone` row's JPEG, if it outlived the source, is a keeper no live row is
  /// standing behind: the read already calls it what it is, and neither asks the
  /// file nor counts it as looked at.
  #[test]
  fn a_retired_rows_jpeg_is_left_out_of_the_read() {
    let fx = Fixture::new("read-gone");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));

    // What the source walking off the library does: the row is retired, the
    // output is left where it is.
    std::fs::remove_file(fx.s.join("a.jpg")).unwrap();
    let manifest = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      manifest.mark_gone(&fx.s.to_string_lossy(), &[]).unwrap(),
      1
    );
    assert!(a.exists(), "retiring a row never deletes its JPEG");

    let report = reported(&fx.config(), &fx.db);
    assert!(disagrees_of(&report).is_empty());
    assert!(unstamped_of(&report).is_empty());
    assert!(unreadable_of(&report).is_empty());
    assert!(
      unfiled_of(&report).is_empty(),
      "a retired row's JPEG is a keeper whose source left, which adds up; \
       calling it a finding would print one line per photo on an unmounted \
       share: {:?}",
      report.findings
    );
    assert_eq!(
      report.agreed, 0,
      "nothing was asked, and `agreed` says how many files were"
    );
  }

  /// The read pulls files off one cursor, so what the threads hand back comes back
  /// ordered by timing; the sort at the end is what makes the same library print the
  /// same findings twice, which is the only way a report in a cron job is worth
  /// diffing against yesterday's.
  #[test]
  fn the_findings_come_back_in_one_order_whatever_the_threads_did() {
    let fx = Fixture::new("read-order");
    // Three keepers to put in an order. The generator only draws two distinct
    // pictures, so `[dedup].near = "keep"` is what lets a third source be placed
    // rather than filed as a burst member: this wants rows claiming files, not a
    // dedup exercise.
    let mut cfg = fx.config();
    cfg.dedup.near = NearPolicy::Keep;
    make_jpeg_sized(&fx.s.join("a.jpg"), 0, 96);
    make_jpeg_sized(&fx.s.join("b.jpg"), 1, 96);
    make_jpeg_sized(&fx.s.join("c.jpg"), 1, 100);
    kept(&cfg, &fx.db).unwrap();
    for name in ["a.jpg", "b.jpg", "c.jpg"] {
      let path = PathBuf::from(out_path_of(&fx, name));
      let (lied, _) =
        provenance::restamp(&std::fs::read(&path).unwrap(), |p| {
          p.sha256 = Some("0".repeat(64))
        })
        .unwrap();
      std::fs::write(&path, &lied).unwrap();
    }

    cfg.workers.count = Some(8);
    let once = reported(&cfg, &fx.db);
    let lines: Vec<String> =
      once.findings.iter().map(Finding::line).collect();
    let mut sorted = lines.clone();
    sorted.sort();
    assert_eq!(lines.len(), 3);
    assert_eq!(
      lines, sorted,
      "the same three findings, in an order that does not depend on the threads"
    );
    // And the same twice over: a list that changed order between runs is a list
    // nobody diffs.
    assert_eq!(
      reported(&cfg, &fx.db)
        .findings
        .iter()
        .map(Finding::line)
        .collect::<Vec<_>>(),
      lines
    );
  }

  /// A read names a row whose `status` this build cannot read, and reads the
  /// library as though it were not there.
  ///
  /// That second half is the finding's whole point, and it is what a defaulted
  /// status would have thrown away: an unreadable row read as `placed` would be
  /// weighed by `stats`, grouped by `occasions`, and — because the folders would
  /// then have an opinion to reconcile — *moved*. A row nobody can read is left
  /// for a human, and the one place a human looks is the report.
  #[test]
  fn a_read_names_a_row_whose_status_it_cannot_read() {
    let fx = Fixture::new("unreadable-row");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let unreadable = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();
    m.set_raw_status(&unreadable, "shelved");
    drop(m);

    let report = reported(&cfg, &fx.db);
    let rows = unread_rows_of(&report);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, unreadable);
    assert_eq!(rows[0].1, "shelved");
    assert!(!report.is_settled(), "a finding is a finding");
    // Nothing was moved, and nothing was claimed: the read has no row to hang
    // either answer on.
    assert!(moved_of(&report).is_empty());
    assert!(missing_of(&report).is_empty());
    // The row's own file is reported as unclaimed, which is the same truth seen
    // from the folders — and it is a true orphan here: the packet *did* name a
    // source, and the row that named it is the one nobody could read.
    assert_eq!(orphans_of(&report).len(), 1);
  }

  /// The other half of leaving such a row alone: the run still runs.
  ///
  /// Reading the row *fails*, so a `?` anywhere in the queue's construction turns
  /// one stale value into an ingest that processes nothing — every healthy photo
  /// abandoned beside the row nobody can parse, and no way to add a photo to the
  /// library until a human reaches for `sqlite3`. So the run steps over the one
  /// file, says how many it stepped over, and does the rest of the afternoon's
  /// work: the photo that arrives afterwards is the one actually at stake here.
  #[test]
  fn an_ordinary_run_leaves_an_unreadable_row_alone_and_keeps_working(
  ) {
    let fx = Fixture::new("unreadable-run");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let unreadable = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();
    m.set_raw_status(&unreadable, "shelved");
    drop(m);
    make_jpeg(&fx.s.join("c.jpg"), 2);

    let summary = kept(&cfg, &fx.db).unwrap();
    let m = Manifest::open(&fx.db).unwrap();
    assert!(
      m.get(&key(&fx, "c.jpg")).unwrap().is_some(),
      "the run got on with the photos it can read"
    );
    // Still `shelved`, because it was never queued: an unreadable row read as
    // "no row" would be reprocessed, and a reprocess is a fresh status written
    // over an old one — a reclassification made out of a parse failure.
    assert_eq!(
      m.unreadable_rows().unwrap(),
      vec![UnreadableRow {
        src_path: unreadable.clone(),
        status: "shelved".into()
      }]
    );
    // Counted as scanned, because the walk did see the file: a run that forgot
    // it would be one row away from recording a kept photo as gone.
    assert_eq!(summary.scanned, 3);
    assert_eq!(summary.gone, 0);
    // And the file was not re-created behind the row's back: three photos, one
    // JPEG each. A fourth would be the run answering a question only the row
    // holds the answer to.
    let jpegs: usize = [&fx.f, &fx.x]
      .iter()
      .map(|dir| std::fs::read_dir(dir).unwrap().count())
      .sum();
    assert_eq!(
      jpegs, 3,
      "one JPEG per photo, the unreadable one included"
    );
  }

  #[test]
  fn two_photos_cannot_claim_the_same_output_name() {
    let dir = TempDir::new("claim");
    let claimed = Mutex::new(HashSet::new());
    let stem = "20240714-143022_a1b2c3d4";

    let first = claim_output_name(&dir.0, stem, None, &claimed);
    std::fs::write(&first, b"x").unwrap();
    let second = claim_output_name(&dir.0, stem, None, &claimed);
    assert_ne!(first, second, "the first name is taken");
    assert_eq!(
      second.file_name().unwrap().to_string_lossy(),
      "20240714-143022_a1b2c3d4-2.jpg"
    );
    // A photo that is reprocessing itself reuses the name it already owns.
    let reused = claim_output_name(
      &dir.0,
      stem,
      Some(&first.to_string_lossy()),
      &claimed,
    );
    assert_eq!(reused, first);
  }

  /// The point of v3 step 1, end to end: the JPEG a run leaves in a folder says the
  /// same thing about its source as the row does, so the manifest is a copy of what
  /// the files say rather than the only place the facts live.
  #[test]
  fn a_placed_jpeg_carries_the_provenance_the_row_claims() {
    let fx = Fixture::new("stamped");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();

    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    let on_disk = std::fs::read(out_path_of(&fx, "a.jpg")).unwrap();
    let prov = provenance::from_exif(&on_disk)
      .unwrap()
      .expect("the output carries a packet");
    assert_eq!(prov.sha256.as_deref(), row.sha256.as_deref());
    assert_eq!(prov.phash.as_deref(), row.phash.as_deref());
    assert_eq!(prov.taken.as_deref(), row.taken_at.as_deref());
    assert_eq!(prov.size, Some(row.size));
    assert_eq!(prov.mtime_ns, Some(row.mtime_ns));
    assert_eq!(prov.fmt.as_deref(), Some("jpeg"));
    // The packet's answers are the row's, verbatim: one fact with two readers,
    // which is what lets a rebuild classify a photo it never asked about.
    assert_eq!(prov.answers.as_deref(), row.answers.as_deref());
    // The default form: the whole source path, spelled with the canonical spelling
    // `roots()` produced — the same string `row.src_path` is, which is the whole
    // point of writing it out.
    assert_eq!(
      prov.identity,
      Identity::Plain(key(&fx, "a.jpg")),
      "the file names the source the row is keyed by, and needs nothing \
       else to do it"
    );
  }

  /// What the JPEG says about where it came from, read back off disk.
  fn prov_of(fx: &Fixture, name: &str) -> provenance::Provenance {
    let bytes = std::fs::read(out_path_of(fx, name)).unwrap();
    provenance::from_exif(&bytes)
      .unwrap()
      .expect("the output carries a packet")
  }

  /// What the config names is what `exiftool` shows, and nothing more: one form
  /// per file, chosen when the file is written.
  ///
  /// The `sha=` is asserted across both forms too, because that is the field that
  /// makes the other optional — two files written under two different ideas of
  /// identity are still provably the same photo.
  #[test]
  fn each_identity_form_reaches_the_jpeg_written_under_it() {
    let mut sha = None;
    for form in [IdentityForm::Plain, IdentityForm::None] {
      let fx = Fixture::new(&format!("identity-{}", form.as_str()));
      make_jpeg(&fx.s.join("DSC_0412.jpg"), 0);
      let mut cfg = fx.config();
      cfg.output.identity = form;
      kept(&cfg, &fx.db).unwrap();

      let prov = prov_of(&fx, "DSC_0412.jpg");
      let expected = match form {
        IdentityForm::Plain => Identity::Plain(
          fx.s.join("DSC_0412.jpg").to_string_lossy().into_owned(),
        ),
        IdentityForm::None => Identity::Content,
      };
      assert_eq!(prov.identity, expected, "`{}` mode", form.as_str());
      // Content is recorded whichever form the identity took, which is what
      // makes those forms a convenience rather than a record: two files
      // written under two different ideas of identity are the same photo.
      let this = prov.sha256.expect("`sha=` is always on");
      match sha.clone() {
        None => sha = Some(this),
        Some(first) => {
          assert_eq!(first, this, "two forms, one photo")
        }
      }
    }
  }

  /// A root spelled two ways is one root, and one path written in the file.
  ///
  /// `roots()` canonicalizes once and the walk builds every path underneath that
  /// spelling, so `--source /tmp/x/s/./../s` keys the same rows and stamps the
  /// same `src=` as the plain spelling. Re-canonicalizing a path instead of
  /// trusting `roots()` is how two runs end up disagreeing about where a photo
  /// came from on macOS, where `/var` and `/private/var` are one folder with two
  /// spellings — and with the path in the clear rather than digested, that
  /// disagreement is now visible in `exiftool` rather than hidden inside a digest
  /// that silently stops matching.
  #[test]
  fn a_root_spelled_two_ways_keys_one_row_and_stamps_one_path() {
    let fx = Fixture::new("identity-spelling");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.paths.sources =
      vec![fx.s.join(".").join("..").join(fx.s.file_name().unwrap())];
    kept(&cfg, &fx.db).unwrap();

    // The row is keyed canonically — which is what `key` above has always
    // assumed — and the file agrees with the row rather than with the flag.
    assert!(Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .is_some());
    assert_eq!(
      prov_of(&fx, "a.jpg").identity,
      Identity::Plain(key(&fx, "a.jpg"))
    );
  }

  /// Both places a folder is written get stamped, and a re-rendered exclusion is
  /// the case worth pinning: the packet comes back out of the row rather than out
  /// of a model, so a refill has to leave a file no different from the one a hand
  /// deleted — same identity, same hashes, same answers, and the same word.
  #[test]
  fn a_refilled_exclusion_is_stamped_as_the_file_it_replaced() {
    let fx = Fixture::new("stamped-refill");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    // A veto read off the folder, so the row carries `keep` under `excluded` and
    // a re-render that re-derived the word from the probabilities would be visible.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    kept(&cfg, &fx.db).unwrap();
    let before = std::fs::read(out_path_of(&fx, "a.jpg")).unwrap();
    let prov_before = provenance::from_exif(&before)
      .unwrap()
      .expect("a vetoed photo keeps its packet");

    std::fs::remove_file(out_path_of(&fx, "a.jpg")).unwrap();
    assert_eq!(kept(&cfg, &fx.db).unwrap().wrote, 1);

    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("keep"));
    let after =
      std::fs::read(row.out_path.expect("the folder was refilled"))
        .unwrap();
    let prov_after = provenance::from_exif(&after)
      .unwrap()
      .expect("and stamped like any other file");
    assert_eq!(
      prov_after.identity, prov_before.identity,
      "the same photo, from the same source"
    );
    assert_eq!(prov_after.sha256, prov_before.sha256);
    assert_eq!(prov_after.phash, prov_before.phash);
    assert_eq!(
      prov_after.answers, prov_before.answers,
      "and the model's probabilities are the ones it wrote the first time, \
       not a fresh reading of them"
    );
    // The source's own hash is in the file, which is what makes the next run
    // recognise the photo without reading it again.
    let mut hasher = Sha256::new();
    hasher.update(&std::fs::read(fx.s.join("a.jpg")).unwrap());
    let source = provenance::hex(&hasher.finalize());
    assert_eq!(prov_after.sha256.as_deref(), Some(source.as_str()));
    assert!(reported(&cfg, &fx.db).is_settled());
  }

  /// The two rows a source and a byte-identical copy produce, in whichever order
  /// the workers reached them: one JPEG, and the duplicate folded into it.
  fn keeper_and_dup(fx: &Fixture) -> (Record, Record) {
    let m = Manifest::open(&fx.db).unwrap();
    let a = m.get(&key(fx, "a.jpg")).unwrap().expect("a row");
    let b = m.get(&key(fx, "b.jpg")).unwrap().expect("b row");
    let exact = a.status == Status::DupExact;
    let (keeper, dup) = if exact { (b, a) } else { (a, b) };
    assert_eq!(keeper.status, Status::Placed);
    assert_eq!(dup.status, Status::DupExact);
    (keeper, dup)
  }

  /// What a JPEG on disk says about the sources folded into it.
  fn names_in(out: &str) -> Vec<String> {
    provenance::from_exif(&std::fs::read(out).unwrap())
      .unwrap()
      .expect("the output carries a packet")
      .dup
  }

  /// Step 4 end to end: the JPEG a run leaves in a folder also names the copies it
  /// stands in for. A duplicate has no file, so without this its whole origin is lost
  /// the moment the manifest is, and "read the JPEGs" would leak a tenth of the
  /// library back into every run.
  #[test]
  fn a_keeper_names_the_copy_folded_into_it() {
    let fx = Fixture::new("cluster");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("b.jpg")).unwrap();

    kept(&fx.config(), &fx.db).unwrap();

    let (keeper, dup) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    let names = names_in(&out);
    assert_eq!(names.len(), 1, "one copy, one name");
    assert!(
      names[0].starts_with(dup.sha256.as_deref().unwrap()),
      "the sha leads, because it is what still matches after a rename: {}",
      names[0]
    );
    assert!(
      names[0].ends_with(&format!(";src={}", dup.src_path)),
      "the whole source path, spelled as `plain` writes it: {}",
      names[0]
    );
  }

  /// A keeper whose JPEG was deleted by hand comes back as the keeper, not as a
  /// duplicate of its own copy.
  ///
  /// This is the second outcome v3 step 6 removes, and the easier of the two to hit by
  /// accident. `load_hashes` used to key a sha by *whichever row it read last*, and
  /// duplicate rows carry a sha too — so the re-created photo could come back filed
  /// `dup_exact` of one of its own copies, a row with no file, with the two rows
  /// pointing at each other, nobody standing behind the cluster, and the photo gone
  /// from the output folders for good. `rows_for_sha` answers with the rows that have
  /// a JPEG on disk before it answers with any that do not, so the bytes are
  /// recognised as needing a keeper and get one: the cluster survives its keeper, and
  /// the pass writes the names straight back into the file that replaced it.
  #[test]
  fn a_keeper_deleted_by_hand_comes_back_owning_its_cluster() {
    let fx = Fixture::new("cluster-orphaned");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("b.jpg")).unwrap();
    kept(&fx.config(), &fx.db).unwrap();

    let (keeper, _) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    std::fs::remove_file(&out).unwrap();
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(
      again.wrote, 1,
      "the photo is re-placed rather than filed against its own copy"
    );
    assert_eq!(
      again.dup_exact, 0,
      "and no second row is written for a source that did not change"
    );

    let m = Manifest::open(&fx.db).unwrap();
    let (keeper, dup) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the new keeper's JPEG");
    assert!(
      Path::new(&out).exists(),
      "the cluster has a live file behind it again"
    );
    assert_eq!(
      m.get(&dup.src_path)
        .unwrap()
        .expect("the duplicate's row")
        .near_of
        .as_deref(),
      Some(keeper.src_path.as_str()),
      "and the surviving link still names the row that owns the file"
    );
    // The list the run wrote, read back out of the file: a keeper that came back
    // from nothing still names the source it stands for — the half of v3 step 4
    // that has to survive a keeper being lost. Named the way `plain` writes it: the
    // sha leads, so a rename still matches, and the path is the whole path.
    let names = names_in(&out);
    let sha = dup.sha256.expect("the duplicate's sha");
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(
      names[0].starts_with(&sha)
        && names[0].ends_with(&format!(";src={}", dup.src_path)),
      "the keeper names the copy folded into it: {}",
      names[0]
    );
  }

  /// The pass runs on every run, so an unchanged library has to come out of it
  /// untouched — not merely unchanged in meaning, unchanged in bytes. This is that
  /// claim end to end, from the source walk through to the splice.
  #[test]
  fn a_second_run_rewrites_no_keeper_just_to_say_the_same_thing() {
    let fx = Fixture::new("cluster-quiet");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("b.jpg")).unwrap();
    kept(&fx.config(), &fx.db).unwrap();

    let (keeper, _) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    let before = std::fs::read(&out).unwrap();

    let again = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(again.queued, 0, "nothing to process");
    assert_eq!(
      std::fs::read(&out).unwrap(),
      before,
      "and nothing rewritten to say what it already said"
    );
  }

  /// What step 2 made the rule and step 3 left standing: an exclusion whose JPEG is
  /// gone is a missing *target*, so the next run writes it again out of the row — and
  /// the reason the row holds is the floor's own words, unchanged, because re-rendering
  /// a decision does not re-make it.
  #[test]
  fn an_emptied_exclude_folder_is_refilled_by_the_same_rule() {
    let fx = Fixture::new("exclude-emptied");
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 0, 40);
    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    kept(&cfg, &fx.db).unwrap();

    for entry in std::fs::read_dir(&fx.x).unwrap().flatten() {
      std::fs::remove_file(entry.path()).unwrap();
    }
    let again = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      again.too_small, 1,
      "the folder was refilled, by the same rule"
    );
    assert_eq!(listing(&fx.x).len(), 1);

    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "tiny.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(
      row.error.as_deref(),
      Some("too small: 40x40"),
      "and the row still says what put it out, out of its own mouth rather than \
       out of a file beside the folder"
    );
  }

  /// `--dry-run` promises to touch nothing, so it cannot also require somewhere to
  /// write: pricing a run against a destination that is read-only today is a thing
  /// worth being able to do. Every folder is sealed here — the two output folders as
  /// well as their parent — because a run's writability probe is the only guard that
  /// could object, and it is the one thing a dry run is exempt from.
  #[test]
  #[cfg(unix)]
  fn a_dry_run_needs_nowhere_to_write() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("read-only-lib");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let sealed = [&fx.f, &fx.x, fx.x.parent().unwrap()];
    for dir in sealed {
      std::fs::set_permissions(dir, Permissions::from_mode(0o500))
        .unwrap();
    }

    let outcome = run(&fx.config(), DRY, &fx.db);
    // Restored before the assert, so a failed assert does not leave a folder
    // `TempDir` cannot delete behind for the next test run to trip over.
    for dir in sealed {
      std::fs::set_permissions(dir, Permissions::from_mode(0o700))
        .unwrap();
    }

    let summary = outcome.unwrap();
    assert_eq!((summary.scanned, summary.queued), (1, 1));
  }

  /// The other half of that pair: a real run finds out in the first second.
  ///
  /// Nothing else on the way catches a read-only destination. `create_dir_all` —
  /// what [`Dirs::prepare`] does — succeeds against a folder that exists and cannot
  /// be written to, which is exactly what a read-only mount point is, and a run that
  /// only fails at [`stage_output`] still asks the model about every photo in the
  /// library to end up with a summary line made of failures. Refusing before the
  /// manifest is opened is the whole claim, so it is asserted with the database.
  #[test]
  #[cfg(unix)]
  fn a_run_refuses_a_folder_it_cannot_place_photos_in() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("read-only-dest");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::set_permissions(&fx.x, Permissions::from_mode(0o500))
      .unwrap();

    let outcome = kept(&fx.config(), &fx.db);
    // Restored before the asserts below, for the same reason as above.
    std::fs::set_permissions(&fx.x, Permissions::from_mode(0o700))
      .unwrap();

    let msg = format!(
      "{:#}",
      outcome
        .err()
        .expect("a folder that cannot receive a JPEG stops the run")
    );
    assert!(msg.contains("cannot be written to"), "{msg}");
    assert!(msg.contains(&fx.x.display().to_string()), "{msg}");
    assert!(
      !fx.db.exists(),
      "refused before the manifest is opened, not midway: {msg}"
    );
  }

  /// The case the read-only guard must *not* catch: a destination that is simply not
  /// there yet, which is every library before its first run.
  ///
  /// A folder that does not exist and a folder that refuses bytes are one `errno` to
  /// a probe and two different pieces of advice to a person. Creating is
  /// [`Dirs::prepare`]'s job and has been all along — the run below ends with both
  /// folders standing and a keeper in one of them — so what is actually being pinned
  /// here is the order of the two: create, then prove. Every other fixture makes both
  /// folders in its constructor, so the suite could not see this either way, and the
  /// first thing an operator does with `init`'s config was the one thing that failed.
  ///
  /// The folders are named two deep on purpose. A first run also has to make a parent
  /// that is missing, not merely the leaf.
  #[test]
  fn a_first_run_makes_the_folders_it_needs() {
    let fx = Fixture::without_folders("first-run");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    assert!(!fx.f.exists() && !fx.x.exists());

    let summary = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(summary.keepers, 1, "and nothing about a folder");
    for dir in [&fx.f, &fx.x] {
      assert!(dir.is_dir(), "{dir:?} should have been made");
    }
    assert_eq!(
      std::fs::read_dir(&fx.f)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "jpg"))
        .count(),
      1,
      "the keeper lands in the folder it just grew"
    );
  }

  // Thumbnails. One group rather than one test per rule scattered through the file,
  // because the rules are about a folder the rest of the suite never looks at: see
  // [`crate::thumbs`] for why each of them exists.

  /// Where this library's thumbnails belong.
  ///
  /// `expect`, because every fixture here leaves `[thumbs].on` at its default — and a
  /// test cannot claim a folder is empty without being able to say where it is.
  fn thumbs_dir(cfg: &Config) -> PathBuf {
    Dirs::resolve(cfg)
      .unwrap()
      .thumbs_dir(cfg)
      .expect("[thumbs].on is the default")
  }

  /// What `thumbs/` holds: every name beside the moment it was last written.
  ///
  /// The *pair* is the point. A name on its own cannot tell a thumbnail left alone from
  /// one re-encoded with a fresh mtime, and "nothing re-encoded the wall" is what three
  /// of these tests claim — so each winds the clocks back with [`touch`] first and then
  /// asserts the same list comes out.
  fn thumbs_listing(cfg: &Config) -> Vec<(String, SystemTime)> {
    let mut out: Vec<(String, SystemTime)> =
      std::fs::read_dir(thumbs_dir(cfg))
        .unwrap_or_else(|e| panic!("reading thumbnails: {e}"))
        .flatten()
        .map(|entry| {
          let when = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
          (entry.file_name().to_string_lossy().into_owned(), when)
        })
        .collect();
    out.sort();
    out
  }

  /// A date in 2017, for winding a thumbnail's clock back.
  fn wound() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_500_000_000)
  }

  /// The same listing with every clock set to [`wound`], so "unchanged" below means
  /// *never opened* rather than *rewritten to something that looks the same*.
  fn wound_thumbs(cfg: &Config) -> Vec<(String, SystemTime)> {
    let dir = thumbs_dir(cfg);
    for name in thumbs_listing(cfg).into_iter().map(|(n, _)| n) {
      touch(&dir.join(name), 1_500_000_000);
    }
    let listed = thumbs_listing(cfg);
    assert!(
      listed.iter().all(|(_, when)| *when == wound()),
      "the clocks did not move back, so nothing below proves anything"
    );
    listed
  }

  /// A keeper arrives with a small JPEG beside the library, under its own name.
  ///
  /// Two claims, both of them the contract with the frame: the thumbnail exists, and it
  /// is named after the *keeper* and not after the source — so a rename here carries
  /// there, and a program holding a folder listing needs nothing else to find one.
  #[test]
  fn a_keeper_arrives_with_a_thumbnail_named_after_it() {
    let fx = Fixture::new("thumb-new");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    assert_eq!(kept(&cfg, &fx.db).unwrap().keepers, 2);

    let mut expected = Vec::new();
    for src in ["a.jpg", "b.jpg"] {
      let keeper = PathBuf::from(out_path_of(&fx, src));
      let name =
        keeper.file_name().unwrap().to_string_lossy().into_owned();
      assert_ne!(
        name, src,
        "{src} keeps its own name, so this proves nothing"
      );
      let thumb = thumbs_dir(&cfg).join(&name);
      assert!(
        thumb.exists(),
        "{} owes {src} a thumbnail",
        thumb.display()
      );
      expected.push(name);
    }
    expected.sort();
    let listed: Vec<String> =
      thumbs_listing(&cfg).into_iter().map(|(n, _)| n).collect();
    assert_eq!(
      listed, expected,
      "one thumbnail per keeper, and nothing else in the folder"
    );
  }

  /// An exclusion gets a tile too.
  ///
  /// A tile belongs to the photograph, not to the verdict, so the write side makes one
  /// for every photo in the library and the pass that fills holes looks in both folders.
  /// Which folder a photo stands in is what the frame reads before it will send a tile
  /// to a client — it is not a statement about whether the cache holds one. The old rule
  /// here ("an exclusion does not get one") had the cache standing in for a decision;
  /// the decision lives in the folder, and the cache does not answer it.
  #[test]
  fn an_exclusion_gets_a_thumbnail() {
    let fx = Fixture::new("thumb-out");
    make_jpeg(&fx.s.join("keep.jpg"), 0);
    make_jpeg(&fx.s.join("blur.jpg"), 1);
    let cfg = fx.config();
    let judge = FakeJudge(|jpeg: &[u8]| {
      Ok(Answers::complete(&[(
        "blur",
        if mode_of(jpeg) == 1 { 0.95 } else { 0.02 },
      )]))
    });
    let ran = ingest(&cfg, OFF, &fx.db, Some(&judge), None).unwrap();
    assert_eq!(
      (ran.keepers, ran.exclusions),
      (1, 1),
      "one photo in and one photo out"
    );
    let listed = thumbs_listing(&cfg);
    assert_eq!(
      listed.len(),
      2,
      "one tile per photo, in whichever folder the photo landed"
    );
    let keeper_name = PathBuf::from(out_path_of(&fx, "keep.jpg"))
      .file_name()
      .unwrap()
      .to_string_lossy()
      .into_owned();
    assert!(
      listed.iter().any(|(n, _)| n == &keeper_name),
      "the keeper's tile is the one a wall of keepers draws"
    );

    // The exclusion's tile is a hole like any other, and the pass that fills holes
    // fills it: the listing it walks covers `exclude/` as well as `final/`.
    let excluded = listed
      .iter()
      .find(|(n, _)| n != &keeper_name)
      .map(|(n, _)| n.clone())
      .expect("two tiles, two photos");
    std::fs::remove_file(thumbs_dir(&cfg).join(&excluded)).unwrap();
    kept(&cfg, &fx.db).unwrap();
    assert!(
      thumbs_dir(&cfg).join(&excluded).exists(),
      "a tile deleted beside an exclusion is made again"
    );
  }

  /// A hole is filled, and then nothing is made ever again.
  ///
  /// Three runs, and the third is the point. Delete a thumbnail and the next run
  /// notices and makes one at `[thumbs].long_side`; the two after that leave the folder
  /// exactly as they found it, which is the line that proves the pass is not
  /// re-encoding the library on its way past it.
  #[test]
  fn a_deleted_thumbnail_is_made_and_the_next_run_makes_none() {
    let fx = Fixture::new("thumb-hole");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let mut cfg = fx.config();
    // 16 rather than the default 640: the fixtures are 96px and `[output].long_side`
    // is 32, so a default-sized thumbnail could only be an upscale — and the rule here
    // is a shrink. The shape of one is pinned at its real size in `thumbs::tests`.
    cfg.thumbs.long_side = 16;
    let dir = thumbs_dir(&cfg);
    kept(&cfg, &fx.db).unwrap();
    let both = thumbs_listing(&cfg);
    assert_eq!(both.len(), 2);

    // One goes away — a hand, a `rm`, a folder half-copied to a new drive.
    let gone = both[0].0.clone();
    let kept_name = both[1].0.clone();
    std::fs::remove_file(dir.join(&gone)).unwrap();
    // The other one's clock is now a fact the next three runs have to keep.
    touch(&dir.join(&kept_name), 1_500_000_000);

    let again = kept(&cfg, &fx.db).unwrap();
    assert_eq!(again.queued, 0, "the keeper was never owed anything");
    assert!(dir.join(&gone).exists(), "the thumbnail was");
    let made = image::open(dir.join(&gone)).unwrap();
    assert_eq!(
      made.width().max(made.height()),
      16,
      "fitted to [thumbs].long_side"
    );
    let survivor = thumbs_listing(&cfg)
      .into_iter()
      .find(|(n, _)| *n == kept_name)
      .expect("the untouched thumbnail");
    assert_eq!(
      survivor.1,
      wound(),
      "filling one hole did not re-encode its neighbour"
    );

    let settled = thumbs_listing(&cfg);
    assert_eq!(settled.len(), 2);
    for _ in 0..2 {
      assert_eq!(kept(&cfg, &fx.db).unwrap().queued, 0);
      assert_eq!(
        thumbs_listing(&cfg),
        settled,
        "a settled wall is not re-encoded by the pass that looks after it"
      );
    }
  }

  /// A keeper that will not decode costs its own tile, not the wall.
  ///
  /// The failure a [`crate::thumbs::Sink`] gives up on belongs to the *folder*: a
  /// share that went read-only answers the same way for the next forty thousand
  /// keepers, which is what earns one printed line and a stopped pass. A keeper that
  /// will not decode says nothing of the kind about the folder beside it — a JPEG
  /// nobody finished copying off a dying drive, a hand that dragged a raw file in and
  /// renamed it — and routed through the same arm it would have ended the pass and
  /// printed a line blaming a folder guilty of nothing. `stats` already treats an
  /// unreadable photo as one row's problem, and so does this.
  ///
  /// The fixtures run one worker, so the queue is worked in name order and this is
  /// deterministic: the unreadable keeper is the first one out of the queue, and the
  /// keeper still behind it is the proof that the pool kept going.
  #[test]
  fn a_keeper_that_will_not_decode_costs_only_itself() {
    let fx = Fixture::new("thumb-badkeeper");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let mut cfg = fx.config();
    cfg.thumbs.long_side = 16;
    kept(&cfg, &fx.db).unwrap();
    let dir = thumbs_dir(&cfg);
    std::fs::remove_dir_all(&dir).unwrap();

    // The keeper this pass will reach first, taken off the same list the pass uses
    // rather than off a guess at the naming.
    let dirs = Dirs::resolve(&cfg).unwrap();
    let first = dirs
      .jpegs()
      .into_iter()
      .filter(|(folder, _)| *folder == Folder::Final)
      .map(|(_, keeper)| keeper)
      .next()
      .expect("two keepers in final/");
    let name =
      first.file_name().unwrap().to_string_lossy().into_owned();
    std::fs::write(
      &first,
      b"half a JPEG, off a drive nobody finished",
    )
    .unwrap();

    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      1,
      "one unreadable keeper is a hole, not a reason to stop the pass"
    );
    assert!(
      !dir.join(&name).exists(),
      "the keeper that would not decode is left a hole rather than a half file"
    );
    assert_eq!(
      thumbs_listing(&cfg).len(),
      1,
      "its neighbour's thumbnail, and nothing else in the folder — no `.part` \
       either, since a keeper that fails the decode never reaches the write"
    );

    // And the hole is not permanent, and soured nothing that followed it: put a
    // readable photo back under the same name and the next pass fills it, because a
    // hole is the only state a thumbnail keeps.
    std::fs::write(&first, fixture_jpeg(2, 96)).unwrap();
    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      1,
      "a keeper fixed on disk is a hole the next run fills"
    );
    assert!(dir.join(&name).exists());
  }

  /// A folder that refuses a thumbnail is said once, stops, and takes nothing down
  /// with it.
  ///
  /// This is the branch the whole [`crate::thumbs::Sink`] exists for, so it is worth
  /// having a test, and the portable way to ask for a folder that will not take a
  /// write is a plain file standing where the folder belongs — a read-only folder is
  /// not portable, because root reads the mode bits as a suggestion. Everything the
  /// refusal touches is a cache, which is the claim below: the pass returns `Ok`
  /// rather than failing a run that could otherwise go on deciding photos, no row and
  /// no keeper moves, and the run after it asks again as if nothing had happened.
  #[test]
  fn a_folder_that_refuses_thumbnails_is_said_once_and_stops() {
    let fx = Fixture::new("thumb-refusal");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let dir = thumbs_dir(&cfg);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(
      &dir,
      b"somebody put a file where the wall belongs",
    )
    .unwrap();

    let dirs = Dirs::resolve(&cfg).unwrap();
    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      0,
      "nothing was made — and the pass said so rather than failing the run"
    );
    assert!(
      dir.is_file(),
      "the file is where it was; the pass makes a folder, it does not clear \
       somebody's way to make one"
    );

    // A library that cannot be given thumbnails is still a library: nothing is
    // re-queued on the strength of a folder that was never in the manifest, and no
    // keeper is rewritten to pay for a cache it does not owe.
    let hid = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      (hid.wrote, hid.keepers, hid.queued),
      (0, 0, 0),
      "a cache that cannot be written costs two photographs nothing"
    );

    // Out of the way, and the ordinary run fills both holes with no further ceremony:
    // the refusal left no state behind, because a cache has none to leave.
    std::fs::remove_file(&dir).unwrap();
    let settled = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      (settled.wrote, settled.keepers, settled.queued),
      (0, 0, 0),
      "and it filled them without processing a single photo"
    );
    assert_eq!(
      thumbs_listing(&cfg).len(),
      2,
      "the run after a folder that refused is just a run with two holes in it"
    );
  }

  /// `--dry-run` prices the thumbnails like it prices the captions, and touches
  /// nothing: no folder, no file, no `.part`.
  ///
  /// This is the line an operator needs before turning `[thumbs].on` on over a library
  /// they have already ingested — `thumbs: 41220 to make` is the difference between an
  /// afternoon planned and an afternoon wondering why the run is quiet.
  #[test]
  fn a_dry_run_prices_the_thumbnails_it_would_make() {
    let fx = Fixture::new("thumb-dry");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    // Empty the folder the way a first run over an existing library meets it: keepers
    // there, thumbnails nowhere.
    std::fs::remove_dir_all(thumbs_dir(&cfg)).unwrap();

    let dirs = Dirs::resolve(&cfg).unwrap();
    assert_eq!(
      thumbs::fill(&dirs, &cfg, true).unwrap(),
      2,
      "two keepers, two holes"
    );
    assert!(
      !thumbs_dir(&cfg).exists(),
      "a run that writes nothing creates nothing, folder included"
    );
    assert_eq!(
      thumbs::fill(&dirs, &cfg, true).unwrap(),
      2,
      "pricing twice costs twice the same, because nothing moved"
    );
    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      2,
      "the real run is the one that writes"
    );
    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      0,
      "…and the run after it makes nothing, which is the promise"
    );
  }

  /// A packet rewrite is not a pixel change, and the wall has to be able to say so.
  ///
  /// `backfill` opens every keeper in `final/` and writes it back with one more
  /// probability in its packet — the case the plan calls load-bearing for *where the
  /// thumbnail hangs*. Hung off [`crate::provenance::write_stamped`] this pass would
  /// re-encode the whole wall to add one number, and `describe` and `cluster` would do
  /// it for a sentence and for a duplicate list. Hung off the encode, none of the three
  /// can reach a thumbnail at all, and the clocks below are the proof.
  #[test]
  fn rewriting_a_packet_leaves_the_thumbnails_alone() {
    let fx = Fixture::new("thumb-packet");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    // Both keepers now predate the question set, which is what the pass queues.
    asked_under_an_older_set(&fx, "a.jpg");
    asked_under_an_older_set(&fx, "b.jpg");
    let before = wound_thumbs(&cfg);
    assert_eq!(before.len(), 2);

    let judge = FakeJudge(|_jpeg: &[u8]| {
      Ok(Answers::complete(&[("blur", 0.02)]))
    });
    let report = backfill::run(
      &Manifest::open(&fx.db).unwrap(),
      &judge,
      decide::find("golden_hour").expect("golden_hour is a question"),
      &Vec::new(),
      1,
      false,
    )
    .unwrap();
    assert_eq!(
      report.answered, 2,
      "both keepers' JPEGs were rewritten"
    );
    assert_eq!(
      thumbs_listing(&cfg),
      before,
      "…and not one thumbnail was re-encoded with them"
    );
  }

  /// A keeper that leaves the library keeps its thumbnail.
  ///
  /// It is now a picture of a photo nobody draws, and deleting it would be work for a
  /// file nobody reads — while leaving it is the whole reason a rescue is free: drag
  /// the keeper back and its thumbnail is already right, because the bytes never
  /// changed. `stats` may count the orphans one day; nothing here should act on them.
  #[test]
  fn a_keeper_that_leaves_the_library_keeps_its_thumbnail() {
    let fx = Fixture::new("thumb-orphan");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let keeper = PathBuf::from(out_path_of(&fx, "a.jpg"));
    let name =
      keeper.file_name().unwrap().to_string_lossy().into_owned();
    let thumb = thumbs_dir(&cfg).join(&name);
    touch(&thumb, 1_500_000_000);

    // What the frame's × does: the JPEG leaves `final/`, and its thumbnail does not.
    move_to(&keeper.to_string_lossy(), &fx.x);
    let hid = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      hid.wrote, 0,
      "the folder read already knew where the photo is"
    );
    assert_eq!(
      thumbs_listing(&cfg),
      vec![(name.clone(), wound())],
      "the orphan was neither deleted nor rewritten"
    );

    // And the rescue: the keeper comes back, and so does a tile that is already right.
    move_to(&fx.x.join(&name).to_string_lossy(), &fx.f);
    let back = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      back.wrote, 0,
      "nothing had to be made to put it back"
    );
    assert_eq!(
      thumbs_listing(&cfg),
      vec![(name, wound())],
      "the thumbnail that never left is the one the wall draws again"
    );
  }

  /// `[thumbs].on = false` writes nothing and reads nothing — and the folder is not
  /// there to read.
  ///
  /// The second half is the reason there is no `--make-thumbs` flag and no second
  /// branch to keep honest: a library that had thumbnails off for a year is a library
  /// with a folder full of holes, and filling holes is the pass that already runs at
  /// the end of every ingest, including the one with nothing queued.
  #[test]
  fn thumbnails_off_never_make_the_folder() {
    let fx = Fixture::new("thumb-off");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.thumbs.on = false;
    assert_eq!(kept(&cfg, &fx.db).unwrap().keepers, 1);
    let beside = fx.f.parent().unwrap().join(THUMBS);
    assert!(
      !beside.exists(),
      "a library that never turns thumbnails on is a library that never sees the \
       folder, and {} is in somebody's `ls`",
      beside.display()
    );

    // The way it happens in practice: the operator edits the key, and tonight's job is
    // the wall. Nothing is re-opened, re-decoded from source, or re-asked.
    cfg.thumbs.on = true;
    let later = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      later.queued, 0,
      "no photo was re-opened to make them"
    );
    assert_eq!(thumbs_listing(&cfg).len(), 1);
  }

  /// The shape decision, tested: a thumbnail is not an answer about a photo, so the
  /// one command that reads every JPEG the folders hold does not see the folder.
  ///
  /// Were `thumbs` a third `Folder`, every thumbnail would be a JPEG in a verdict
  /// folder that no row claims — an orphan finding per keeper, a `rebuild --dry-run`
  /// that exits non-zero about a cache, and a recovered library with twice as many
  /// photos in it as the library has.
  #[test]
  fn a_rebuild_never_sees_the_thumbnails() {
    let fx = Fixture::new("thumb-rebuild");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      std::fs::read_dir(thumbs_dir(&cfg)).unwrap().count(),
      2,
      "the folder is standing, and full"
    );

    let report = reported(&cfg, &fx.db);
    assert!(
      report.findings.is_empty(),
      "a cache is not a finding: {:?}",
      report.findings
    );
    assert_eq!(
      thumbs_listing(&cfg).len(),
      2,
      "and a rebuild writes no thumbnails either"
    );
  }
}
