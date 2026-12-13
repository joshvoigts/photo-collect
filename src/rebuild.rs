//! Rebuild: the claim that the files are the record, made testable.
//!
//! Steps 1 through 5 write facts into JPEGs and into two generated files beside the
//! folders. This module is the proof: read a library back from those, write a fresh
//! manifest, print what was found. Where a rebuilt library is not the library that was
//! lost, the difference is not a limitation of the design — it is a bug in one of the
//! steps above, and the printed counts are what make it visible.
//!
//! **Nothing here decides anything, and nothing here is a run.** No photo is placed,
//! no JPEG is written, no model is asked anything. It reads the three output folders
//! plus `errors/`, reads `decisions.tsv` and `occasions.tsv`, and writes rows.
//! Placement stays the folders' business — which is why a row's *status* comes from the
//! folder its JPEG is sitting in while its `decision` comes from the answers in the
//! packet. The folder says where the photo belongs; the packet says what the model
//! thought; the two are allowed to disagree exactly as long as they do after any
//! ordinary run.
//!
//! **What it cannot recover, stated rather than glossed.** The answers for a keeper
//! whose file is gone. An exclusion whose JPEG was emptied *and* whose `decisions.tsv`
//! line went with it. The `landmark` of a described photo, which is a small model's
//! guess about a place and lives nowhere but the database — recovering it would mean
//! paying for the caption again, which is not worth a field in a JPEG for something
//! that should never be trusted as a fact. And, for the photos with no JPEG of their
//! own — the duplicates a keeper answers for, the failures that left no file — the
//! numbers of the *source file*: its size, its mtime, and the format it was read as.
//! Those are why every stamped packet carries them; a photo that produced no file has
//! no packet, and neither its keeper nor its line in `decisions.tsv` ever read one. A
//! content hash is the exception, and survives both ways — the keeper's list carries
//! one for every copy it stands for, and the record has a column for it — while a
//! failure's perceptual hash comes back out of that column and a duplicate's does not.
//! The loss is one read per photo on the next ingest, which re-meets the source, puts
//! the row back the way it was, and asks nobody anything: a hash answers for a copy and
//! the decoder answers for a RAW.
//!
//! Everything else — hashes, capture time, the source's size and mtime, the caption,
//! the cluster, the exclusions, the names of the occasions — is here, because steps 1
//! through 5 put it where a reader could find it. The one exception inside that
//! "everything" is `errors/`, which is a folder whose file knows far more than its row
//! should; see [`Origin::Errors`].
//!
//! **The salt is inherited, never minted.** [`Manifest::inherit`] says why: a rebuild
//! that minted a second salt would orphan every `dir=` digest in the library, turning
//! one recovery into the 120 GB read pass this plan refuses to schedule. A `--from`
//! rebuild with no prior database therefore refuses to run until the salt is handed to
//! it.

use crate::cluster;
use crate::config::Config;
use crate::decide::{self, Answers, Decision};
use crate::export;
use crate::manifest::{HashIndex, Library, Manifest, Record, Status};
use crate::naming;
use crate::occasion;
use crate::pipeline::{self, Dirs};
use crate::provenance::{self, Reading};
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// One JPEG's worth of a library, as its own file described it.
struct Found {
  /// The JPEG this came out of, which becomes the row's `out_path`.
  out: PathBuf,
  /// Which folder it was in: the whole of the row's status.
  origin: Origin,
  prov: provenance::Provenance,
}

/// Which folder a JPEG was read out of, and so what its row's status is.
///
/// The same meaning `audit` gives the folders when a hand moves a file between them,
/// spelled out again here because this list has a fourth member.
///
/// **`errors/` is the one folder whose file says more than its row does, and the row
/// stays as it is.** The copy in there is stamped, so a human can open the photo the
/// server choked on and know where it came from, and so `check` can still ask it about
/// itself. None of that goes onto the row: a failure records the failure. It is not
/// caution about a half-read file — a row with a content hash enters the dedup index at
/// the next `load_hashes`, and a photo that was never kept must not start answering for
/// other people's bytes: `process_file` gives back its index claim for exactly that
/// reason, and a rebuild that quietly wrote the hash in would hand it back one database
/// swap later, under a library that now files a burst's remaining frames `dup_exact` of
/// a failure. Reproducing the row the failed run would have written is the whole job
/// here; improving on it in a way that changes what the library does next is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
  Final,
  Review,
  Exclude,
  Errors,
}

impl Origin {
  fn status(self) -> Status {
    match self {
      // Both folders hold photos that are in the library: `review/` is one whose
      // decision somebody still owes, which is a state the `decision` column says
      // and not a different status.
      Origin::Final | Origin::Review => Status::Placed,
      Origin::Exclude => Status::Excluded,
      Origin::Errors => Status::Error,
    }
  }

  /// What the folder a photo is standing in says its decision is, given what the
  /// answers in its packet classified as.
  ///
  /// **The same reading of the same evidence as [`crate::pipeline`]'s audit, from the
  /// only evidence a rebuild has**: the folder is the record, and the probabilities are
  /// what the model thought, which is not always where the photo is. An audit also has
  /// the row — it can see whether the file moved at all, and what the row said before —
  /// so the two are one rule with two vantage points rather than one function, and they
  /// still part company on one gesture: a keeper dragged out of `exclude/` back into
  /// `review/` is undecided to an audit (a hand withdrew a call) and `review` to a
  /// rebuild (a packet that classified `keep`, standing in the queue). Step 4's `audit`
  /// module is where both readings belong.
  ///
  /// The alternative — deriving the decision from the answers, which is what this
  /// function did first — is not a cosmetic difference. It rewrites every hand
  /// overrule in a library back into the model's own opinion: a receipt somebody
  /// rescued into `final/` comes back as a keeper the model wanted excluded, which is
  /// (i) the one signal `--re-ask` counts and warns about before overwriting a
  /// person's work, (ii) the difference between `exclude(blur)` and `keep by hand` in
  /// the record beside the folder, and (iii) a keeper that drops out of the caption
  /// queue, whose `alt` is then sitting on a row nothing describes any more. A
  /// recovery is not allowed to edit the decisions it was sent to preserve.
  fn decision(self, said: Option<Decision>) -> Option<String> {
    let word =
      |decision: Decision| Some(decision.as_str().to_string());
    match self {
      // In `final/` is somebody's yes, whatever the model said about it.
      Origin::Final => word(Decision::Keep),
      // The queue. A keeper dragged back here is a decision doubted; an exclusion
      // dragged back is one withdrawn, which leaves the photo undecided and asks
      // the next run about it. A photo the model itself put here still means what
      // the model said.
      Origin::Review => match said {
        None | Some(Decision::Exclude) => None,
        Some(_) => word(Decision::Review),
      },
      // Out of the library — and here the packet earns its keep, because a model's
      // exclusion and a person's veto are one folder and two facts, and `decision`
      // is the only thing that tells them apart.
      Origin::Exclude => {
        said.map(|decision| decision.as_str().to_string())
      }
      // A failure supersedes whatever was decided before it, and nothing in a JPEG
      // says which decision the run was part-way through. `error` holds the reason.
      Origin::Errors => None,
    }
  }
}

/// What one rebuild did.
#[derive(Debug, Default)]
pub struct Report {
  /// Rows written from a JPEG in `final/` or `review/`.
  pub keepers: usize,
  pub excluded: usize,
  pub errored: usize,
  /// Rows written out of the `dup=` lines of other files: the photos with no JPEG of
  /// their own, remembered by the keeper that stands in for them.
  pub duplicates: usize,
  /// JPEGs holding no packet: output from a build that wrote none, or somebody else's
  /// photo under one of our names. Reported, never guessed at.
  pub absent: usize,
  /// Files that could not be read at all, and so are evidence about nothing. Never
  /// counted among the absent, which is what the refusal below is for: a share that
  /// blinked would otherwise look like a folder of unprovenanced files, and a rebuild
  /// that wrote an empty manifest over a real library is the outcome this plan is not
  /// allowed to produce.
  pub unreadable: usize,
  /// Rows whose source the files could not name — a `dir=` digest with no mounted tree
  /// to resolve it, or the `none` form — keyed by a [`provenance`] placeholder and
  /// waiting for the run that has the share mounted.
  pub unnamed: usize,
  /// Session labels restored out of `occasions.tsv`.
  pub labels: usize,
  /// Where the database this rebuild replaced was moved to.
  pub preserved: Option<PathBuf>,
}

impl Report {
  /// The line the command prints: one shape for one library, so two rebuilds can be
  /// diffed by eye and `0 unreadable` reads as a claim rather than a default.
  pub fn line(&self) -> String {
    format!(
      "rebuild: {} keepers · {} excluded · {} errored · {} duplicate paths · \
       {} absent · {} unreadable",
      self.keepers,
      self.excluded,
      self.errored,
      self.duplicates,
      self.absent,
      self.unreadable,
    )
  }

  /// What the rebuild could not do, printed apart from the line above because neither
  /// half is a failure and both are a to-do with a named remedy.
  pub fn pending(&self) -> Vec<String> {
    let mut parts = Vec::new();
    if self.unnamed > 0 {
      parts.push(format!(
        "{} sources unnamed — mount [paths].sources and rebuild again, or let \
         the next ingest match them by sha",
        self.unnamed
      ));
    }
    if self.labels > 0 {
      parts.push(format!("{} occasion labels", self.labels));
    }
    if let Some(aside) = &self.preserved {
      parts.push(format!(
        "previous manifest kept as {}",
        aside.display()
      ));
    }
    parts
  }
}

/// Rebuild the manifest from the files beside and inside the output folders.
///
/// `from` re-roots the library at a folder holding `final/`, `review/` and `exclude/`
/// — a restored backup, a drive mounted somewhere else — instead of the configured
/// paths, and reads the two records out of that same folder. `salt` is the one value no
/// JPEG carries; see [`salt_of`].
///
/// The old database is renamed aside rather than deleted, and only after the new one
/// has been written whole: this is the tool reached for when a manifest has gone wrong,
/// so the one failure it is not allowed to have is destroying the thing it is
/// rebuilding from.
pub fn run(
  cfg: &Config,
  state_path: &Path,
  from: Option<&Path>,
  salt: Option<&str>,
) -> Result<Report> {
  let dirs = match from {
    Some(root) => rooted(root, cfg),
    None => Dirs::resolve(cfg)?,
  };
  let library = salt_of(state_path, salt, from)?;
  // The digest of every directory the sources hold, so a `dir=9f2c…` in a JPEG can be
  // turned back into `/photos/event-b` without
  // reading a single photo — because the digest was computed over the spelled-out
  // directory and this run is standing in it. Empty when nothing is mounted, which is
  // the case the placeholder keys exist for.
  let digests = directory_digests(cfg, &library.salt);

  let read = read_folders(&dirs, pipeline::worker_count(cfg))?;
  if read.found.is_empty() {
    bail!(
      "nothing in the output folders carries provenance, so there is nothing \
       to rebuild from — refusing to write an empty manifest over a library \
       this tool cannot see. {} files were read. Files written before \
       provenance existed want `ingest --re-ask`, which re-encodes and stamps \
       them; a folder that is empty or misconfigured is the other answer.",
      read.absent + read.unreadable
    );
  }

  let records = records_dir(&dirs);
  let decisions =
    export::read_decisions(&records.join(export::DECISIONS))?;
  let labels =
    export::read_occasions(&records.join(export::OCCASIONS))?;
  let reasons = reasons(&decisions, &digests);

  let fresh = state_path.with_extension("sqlite3.rebuilding");
  // A killed rebuild leaves `.rebuilding` behind; the next one starts over rather than
  // appending to a half-written database. The write-ahead log goes with it — the
  // manifest is opened in WAL mode, so a stale `-wal` beside a brand-new database is a
  // log describing a file it no longer belongs to, and the next rebuild should not have
  // to out-argue one.
  for suffix in ["", "-wal", "-shm"] {
    let _ = std::fs::remove_file(with_suffix(&fresh, suffix));
  }
  let manifest = Manifest::open(&fresh)?;
  manifest.inherit(&library)?;

  let mut report = Report::default();
  // Every source this rebuild has written a row for. The set is also the answer to
  // "did a JPEG already speak for this photo", which is what stops an export line
  // from contradicting the file it was rendered from.
  let mut written: HashSet<String> = HashSet::new();
  let mut shas: HashSet<String> = HashSet::new();

  for found in &read.found {
    let (src, unnamed) = source_of(&found.prov, &digests, &found.out);
    report.unnamed += usize::from(unnamed);
    if !written.insert(src.clone()) {
      eprintln!(
        "two files claim {src}, so {} is left out of the rebuilt manifest: \
         that is a cluster with two keepers, and `check` reports the file with \
         no row behind it",
        found.out.display()
      );
      continue;
    }
    if let Some(sha) = found.prov.sha256.as_deref() {
      shas.insert(sha.to_string());
    }
    let error = reasons.get(&src).map(String::as_str);
    let record = row(found, &src, error, cfg);
    // Counted off the folder rather than the status it was turned into: the two
    // are the same fact, and the four folders are the whole list, so there is no
    // leftover case to guess an answer for.
    match found.origin {
      Origin::Final | Origin::Review => report.keepers += 1,
      Origin::Exclude => report.excluded += 1,
      Origin::Errors => report.errored += 1,
    }
    write_row(&manifest, &record)?;
    report.duplicates += stamp_duplicates(
      &manifest,
      &found.prov,
      &src,
      &digests,
      &mut written,
    )?;
  }

  // The residue: decisions with no JPEG left to read them back from. These are the
  // rows step 5 exists for — without the file they are unrecoverable, and with it they
  // cost two lines of code here.
  for line in &decisions {
    if line.sha256.as_deref().is_some_and(|sha| shas.contains(sha)) {
      // A file already said all of this, and said it from the horse's mouth.
      continue;
    }
    let identity = provenance::parse_identity(&line.identity);
    let (src, unnamed) =
      pending_key(&identity, line.sha256.as_deref(), &digests);
    report.unnamed += usize::from(unnamed);
    if !written.insert(src.clone()) {
      continue;
    }
    write_row(
      &manifest,
      &Record {
        src_path: src,
        // Nothing to read them from. Zero is honest here, and the row is re-keyed by
        // the cascade the first time its source turns up under a mount — the same deal
        // a placeholder path makes.
        size: 0,
        mtime_ns: 0,
        sha256: line.sha256.clone(),
        phash: line.phash.clone(),
        status: line.status,
        // The reason is the whole of what is left of the decision, and `error` is the
        // column that holds a reason with no model behind it. Rendering it back out
        // produces the line that was read in, which is the only way to check that a
        // rebuild *remembered* an exclusion rather than merely counting one.
        error: line.reason.clone(),
        ingested_at: line.recorded,
        ..Default::default()
      },
    )?;
    match line.status {
      Status::Excluded => report.excluded += 1,
      Status::Error => report.errored += 1,
      // The record holds no other status today, and a line that said one would
      // still be a row that came back — just not one of these counts.
      _ => {}
    }
  }

  // The count the report prints is the count actually restored, not the number of
  // lines in the file: a label with neither a name nor a suggestion is skipped rather
  // than written, and reporting it as recovered would promise a name that is not in
  // the database.
  report.labels = manifest.restore_labels(&labels)?;
  // Sessions are derived from `taken_at`, which every stamped file carries, so a
  // rebuilt library groups itself — and the labels restored above land on the ids the
  // grouper produces rather than waiting for some later ingest to notice.
  occasion::refresh(&manifest, &cfg.occasions)?;
  drop(manifest);

  report.preserved = swap(state_path, &fresh)?;
  Ok(report)
}

/// Write one rebuilt row, plus the caption by the statement that owns the column.
///
/// `upsert` deliberately leaves `alt` out of its `SET` list, because a re-encode must
/// not throw away a caption. That rule is written for the ingest, and it means a
/// rebuild — the one caller holding the caption in its hand, out of the file, with no
/// database left to read it from — has to put it in here. `landmark` stays NULL: it is
/// a small model's guess about a place, it is not in a JPEG, and inventing one is not
/// what a recovery is for.
fn write_row(manifest: &Manifest, record: &Record) -> Result<()> {
  manifest.upsert(record)?;
  if let Some(alt) = record.alt.clone() {
    manifest.set_caption(&record.src_path, &alt, None)?;
  }
  Ok(())
}

/// The two library facts a fresh database must be handed rather than mint.
///
/// A prior database is the answer whenever there is one: its salt and payload version
/// are what every `dir=` digest already written depends on. With no prior database — a
/// `--from` rebuild of a backup on a machine that has never seen this library — there
/// is nothing to inherit, and minting a salt here would write digests only this build
/// could resolve, which is the one outcome this step is forbidden to produce. So it
/// asks for the value instead, and `stats --show-salt` is where it came from.
///
/// An explicit `--salt` overrides a prior database rather than being ignored by it, and
/// says so when the two disagree. Both readings are defensible and the difference
/// matters for `--from`: a backup whose digests were made with the salt of *another*
/// library's manifest needs the backup's own value handed to it, since `rebuild` writes
/// into the one state path whatever library it read them out of. What is not defensible
/// is taking the flag and quietly using the other value — the operator would have said
/// which salt these files mean and been overruled with no record of it.
fn salt_of(
  state_path: &Path,
  salt: Option<&str>,
  from: Option<&Path>,
) -> Result<Library> {
  if state_path.exists() {
    let prior = Manifest::open(state_path)
      .with_context(|| format!("opening {}", state_path.display()))?;
    let library = prior.library()?;
    return match salt {
      Some(salt) if salt != library.salt => {
        eprintln!(
          "using the salt given on the command line, not the one in {}: \
           every `dir=` digest that disagrees with it resolves to nothing until \
           a run over the mounted sources rewrites it.",
          state_path.display()
        );
        Ok(Library {
          salt: salt.to_string(),
          ..library
        })
      }
      _ => Ok(library),
    };
  }
  match salt {
    Some(salt) => Ok(Library {
      salt: salt.to_string(),
      payload_version: provenance::PAYLOAD_VERSION,
    }),
    None => bail!(
      "no manifest at {} to inherit this library's path salt from{}, and every \
       `dir=` digest in these files was made with it. Pass it with `--salt <hex>` \
       — the value `photo-collect stats --show-salt` printed beside the old \
       database — or this rebuild writes digests nothing else can resolve.",
      state_path.display(),
      from.map(|root| format!(" while rebuilding {}", root.display()))
        .unwrap_or_default(),
    ),
  }
}

/// The library rooted at a folder instead of at `[paths]`.
///
/// The folder *names* still come from config where config has them, so a library whose
/// keeper folder is called `keepers` rebuilds from a backup the way it ingests normally.
/// What `--from` changes is the prefix, not the layout.
fn rooted(root: &Path, cfg: &Config) -> Dirs {
  let pick = |configured: Option<&Path>, default: &str| {
    let name = configured
      .and_then(|p| p.file_name())
      .map(|n| n.to_string_lossy().into_owned())
      .unwrap_or_else(|| default.to_string());
    root.join(name)
  };
  let errors = pick(cfg.paths.errors.as_deref(), "errors");
  Dirs {
    final_dir: pipeline::canonical(&pick(
      cfg.paths.final_dir.as_deref(),
      "final",
    )),
    review_dir: pipeline::canonical(&pick(
      cfg.paths.review.as_deref(),
      "review",
    )),
    exclude_dir: pipeline::canonical(&pick(
      cfg.paths.exclude.as_deref(),
      "exclude",
    )),
    errors_dir: errors.exists().then(|| pipeline::canonical(&errors)),
  }
}

/// Where a library's two records live: the parent of `exclude/`, whoever spelled the
/// path. Step 5's rule, applied to a library found on a folder rather than configured.
fn records_dir(dirs: &Dirs) -> PathBuf {
  dirs
    .exclude_dir
    .parent()
    .map(Path::to_path_buf)
    .unwrap_or_else(|| dirs.exclude_dir.clone())
}

/// `sha256(salt ‖ dir)` for every directory the sources hold, mapped back to the
/// directory.
///
/// The cheap half of the step, and what makes a rebuild with the sources mounted better
/// than one without: every `dir=` digest becomes a real path, and the only thing read
/// is each JPEG's header — which a rebuild is reading anyway. This walk is directories
/// only, so no photo is opened twice: one `readdir` and one hash of a short string per
/// folder, on the same hidden-file and symlink rules as the ingest walk.
fn directory_digests(
  cfg: &Config,
  salt: &str,
) -> HashMap<String, PathBuf> {
  let mut dirs: Vec<PathBuf> = Vec::new();
  for root in &cfg.paths.sources {
    if !root.is_dir() {
      // An unmounted share contributes nothing, and says so through the rebuild's own
      // `unnamed` count rather than through an error that would stop the recovery the
      // operator came for.
      continue;
    }
    let mut stack = vec![pipeline::canonical(root)];
    while let Some(dir) = stack.pop() {
      let Ok(entries) = std::fs::read_dir(&dir) else {
        continue;
      };
      dirs.push(dir);
      for entry in entries.flatten() {
        let path = entry.path();
        let hidden = path
          .file_name()
          .map(|n| n.to_string_lossy().starts_with('.'))
          .unwrap_or(true);
        if !hidden && entry.file_type().is_ok_and(|t| t.is_dir()) {
          stack.push(path);
        }
      }
    }
  }
  // Sorted, so that a collision — which needs two directories whose salted digests
  // agree, and so needs bad luck rather than a bug — resolves the same way on two runs
  // over one library.
  dirs.sort();
  let mut map = HashMap::with_capacity(dirs.len());
  for dir in dirs {
    let digest = provenance::dir_digest(salt, &dir.to_string_lossy());
    map.entry(digest).or_insert(dir);
  }
  map
}

/// What reading the folders produced.
#[derive(Default)]
struct Read {
  found: Vec<Found>,
  absent: usize,
  unreadable: usize,
}

/// Read every JPEG in the four folders, in parallel, one 64 KiB prefix each.
///
/// The same shape as `check`'s sweep for the same reason: the work is one read per
/// file, dominated by how fast the share answers, and a static split lets one stalled
/// file hold up the thread that was handed it. Thirty thousand keepers is roughly
/// 120 MB and no pixel decode anywhere in it.
fn read_folders(dirs: &Dirs, workers: usize) -> Result<Read> {
  let mut candidates: Vec<(Origin, PathBuf)> = Vec::new();
  for (origin, dir) in [
    (Origin::Final, Some(dirs.final_dir.as_path())),
    (Origin::Review, Some(dirs.review_dir.as_path())),
    (Origin::Exclude, Some(dirs.exclude_dir.as_path())),
    (Origin::Errors, dirs.errors_dir.as_deref()),
  ] {
    let Some(dir) = dir else { continue };
    candidates
      .extend(jpegs(dir).into_iter().map(|path| (origin, path)));
  }
  let candidates: &[&[(Origin, PathBuf)]] = &[&candidates];
  let cursor = AtomicUsize::new(0);
  let next = &cursor;
  let mut read = std::thread::scope(|scope| {
    let pool: Vec<_> = (0..workers
      .max(1)
      .min(candidates[0].len().max(1)))
      .map(|_| {
        scope.spawn(move || {
          let mut mine = Read::default();
          while let Some((origin, path)) =
            candidates[0].get(next.fetch_add(1, Ordering::Relaxed))
          {
            match provenance::read_provenance(path) {
              Reading::Provenanced(prov) => mine.found.push(Found {
                out: path.clone(),
                origin: *origin,
                prov: *prov,
              }),
              Reading::Absent => mine.absent += 1,
              Reading::Unreadable(why) => {
                eprintln!(
                  "cannot read the provenance in {}: {why:#}",
                  path.display()
                );
                mine.unreadable += 1;
              }
            }
          }
          mine
        })
      })
      .collect();
    let mut all = Read::default();
    for handle in pool {
      let mine = handle.join().map_err(|_| {
        anyhow::anyhow!("the provenance reader panicked")
      })?;
      all.found.extend(mine.found);
      all.absent += mine.absent;
      all.unreadable += mine.unreadable;
    }
    Ok::<Read, anyhow::Error>(all)
  })?;
  // Path order, so a rebuild's row order and its warnings diff cleanly against last
  // time's. A rebuild is rare enough to afford the sort and rare enough to need it.
  read.found.sort_by(|a, b| a.out.cmp(&b.out));
  Ok(read)
}

/// The JPEGs a folder holds — the same extension test `audit` uses to find orphans, so
/// a rebuild and an audit see the same set of files.
fn jpegs(dir: &Path) -> Vec<PathBuf> {
  let Ok(entries) = std::fs::read_dir(dir) else {
    return Vec::new();
  };
  entries
    .flatten()
    .map(|entry| entry.path())
    .filter(|path| {
      path.is_file() && path.extension().is_some_and(|e| e == "jpg")
    })
    .collect()
}

/// The row one stamped JPEG describes.
///
/// The folder is the record: `final/` and `review/` both hold photos still in the
/// library, `exclude/` holds photos out of it, and `errors/` holds failures. That
/// mapping is the one `audit` applies to a hand moving a file, so a rebuild and a
/// folder sweep cannot disagree about what a folder means — and neither can the
/// folder and the packet, because [`Origin::decision`] settles the two the same way
/// the audit does rather than letting the answers in the file overrule the folder a
/// person has just rearranged.
///
/// `reason` is what the record beside the folders says about this photo, when it says
/// anything: see [`reasons`] for why that is the only place some of these rows have a
/// reason left, and for the one case where a row has a better one of its own.
fn row(
  found: &Found,
  src: &str,
  reason: Option<&str>,
  cfg: &Config,
) -> Record {
  let prov = &found.prov;
  let said = prov
    .answers
    .as_deref()
    .and_then(Answers::from_json)
    .map(|a| decide::classify(&a, &cfg.model.criteria()));
  let decision = found.origin.decision(said);
  // The record's reason belongs in `error` exactly when nothing else on the row
  // explains it, which is the same dispatch `export::reason` reads when it renders
  // these rows back out: a failure's text, or a rule's, and never a decision the
  // `decision` column is already going to spell. Writing `exclude(blur)` into a row
  // that says `decision = exclude` would be the same sentence twice, and the second
  // copy is the one a later reader would start distrusting.
  let error = match found.origin {
    Origin::Errors => reason.map(str::to_string),
    Origin::Exclude => decision
      .is_none()
      .then(|| reason.map(str::to_string))
      .flatten(),
    Origin::Final | Origin::Review => None,
  };
  // What a failure's JPEG knows about itself and its row does not: see
  // [`Origin::Errors`]. The four columns below are that list — read off the packet
  // for every other folder, left off the row for `errors/`, so a rebuilt library
  // contains the row the failed run would have written rather than a row that can
  // answer for bytes nothing ever kept.
  let in_the_file_only = |value: Option<String>| {
    (found.origin != Origin::Errors).then_some(value).flatten()
  };
  Record {
    src_path: src.to_string(),
    // From the packet, not from the JPEG: the row's cache key is about the *source*,
    // and these are the two numbers step 1 wrote into the file so a rebuild with no
    // source tree mounted would still produce rows the next run agrees with. Zero
    // would make every file in the library look changed, and re-pay a hashing pass
    // for the privilege.
    size: prov.size.unwrap_or(0),
    mtime_ns: prov.mtime_ns.unwrap_or(0),
    sha256: in_the_file_only(prov.sha256.clone()),
    phash: in_the_file_only(prov.phash.clone()),
    format: in_the_file_only(prov.fmt.clone()),
    taken_at: in_the_file_only(prov.taken.clone()),
    status: found.origin.status(),
    decision,
    answers: prov.answers.clone(),
    near_of: None,
    near_dist: None,
    out_path: Some(found.out.to_string_lossy().into_owned()),
    out_bytes: std::fs::metadata(&found.out)
      .map(|md| md.len() as i64)
      .unwrap_or(0),
    error,
    alt: prov.alt.clone(),
    ingested_at: None,
  }
}

/// Why each photo in the record left the library, keyed by the row it belongs to.
///
/// A photo whose JPEG is still in a folder gets its identity out of that file and its
/// *reason* out of here, because a JPEG holds what the model answered and never why the
/// run gave up. Matched by the row key — the source path, or the placeholder standing in
/// for one with no tree mounted — rather than by content hash.
///
/// **Two ways the hash keying lost a library its history, both of them quiet.**
/// [`Manifest::mark_error`] keeps whatever an earlier good pass learned, so a photo that
/// failed *after* one carries a sha; a photo that failed on its first attempt carries no
/// hashes at all, which is every photo a model server was down for an afternoon. A
/// lookup keyed by a hash the row does not have returns nothing, and the failure's text
/// — the only thing `decisions.tsv` exists to hold for it — is gone, to come back as
/// `no reason recorded`.
///
/// And the lookup was only ever made for `errors/`. An excluded photo's row keeps its
/// reason in `error` when a *rule* spoke rather than the model — the size floor writes
/// `too small: 600x800` there, and `export::reason` prints it — so reading nothing back
/// left those rows with no reason at all, which `export` renders as `excluded by hand`:
/// a person credited with a decision the configuration made. The row key is the one
/// handle both sides always have, because the record's identity cell and a packet's
/// identity are the same text read by the same function against the same digests.
fn reasons(
  decisions: &[export::Line],
  digests: &HashMap<String, PathBuf>,
) -> HashMap<String, String> {
  decisions
    .iter()
    .filter_map(|line| {
      let reason = line.reason.clone()?;
      let identity = provenance::parse_identity(&line.identity);
      let (key, _) =
        pending_key(&identity, line.sha256.as_deref(), digests);
      Some((key, reason))
    })
    .collect()
}

/// The key a record line names: its source if a mounted tree resolves it, and the
/// placeholder it falls back to otherwise.
///
/// [`source_of`]'s twin on the record side of the same decision. The two have to fall
/// back the same way or the JPEG and the line written about one photo never meet, which
/// is how a rebuild ends up reporting the same photo twice — once from its file and once
/// from the record — under two keys.
fn pending_key(
  identity: &provenance::Identity,
  sha: Option<&str>,
  digests: &HashMap<String, PathBuf>,
) -> (String, bool) {
  if let Some(path) = identity.source(digests) {
    return (path, false);
  }
  (
    identity
      .pending(sha)
      .unwrap_or_else(|| format!("{}tsv", provenance::PENDING)),
    true,
  )
}

/// The rows for the sources this keeper says it stands in for.
///
/// Without this pass a rebuild would lose every duplicate in the library — ten to
/// thirty percent of it — and losing them is not merely a smaller count: the next
/// ingest would re-meet those sources, find nothing answering to their hashes, and
/// re-encode copies of photos that are already in the folders. Step 4 wrote the list
/// into the JPEG so that this function could exist, and this is what it is for.
///
/// **`none` is the one form this cannot read back, and it is that mode's cost rather
/// than a bug here.** A duplicate's name in that form is its content hash, which is
/// the same hash as the keeper's — that is what "exact duplicate" means — so the name
/// and the keeper collide on one placeholder key and the second insert is refused as a
/// cluster with two keepers. Nothing is invented to break the tie, because two photos
/// that differ only in where they came from cannot be told apart by a library that
/// refused to record where they came from. `duplicates` reports 0 for such a rebuild
/// rather than a number it cannot stand behind, and the next ingest re-meets those
/// sources and re-files them by hash, which is the cheap half of the work.
fn stamp_duplicates(
  manifest: &Manifest,
  prov: &provenance::Provenance,
  keeper: &str,
  digests: &HashMap<String, PathBuf>,
  written: &mut HashSet<String>,
) -> Result<usize> {
  let mut n = 0;
  for line in &prov.dup {
    let Some(named) = cluster::parse_name(line) else {
      // The `+N more` marker, which is a counted gap rather than a source. An
      // unlisted photo looks new, gets read, and is caught by its perceptual hash:
      // there is nothing to write and nothing to guess at.
      continue;
    };
    let src = match named.identity.source(digests) {
      Some(path) => path,
      None => match named.identity.pending(Some(&named.sha)) {
        Some(pending) => pending,
        // A name with no identity and no sha is not a name. The writer cannot make
        // one; a hand-edited packet might.
        None => continue,
      },
    };
    if !written.insert(src.clone()) {
      // Already a row — including the case of a duplicate whose own keeper JPEG
      // survived alongside this one, which is a cluster with two keepers.
      continue;
    }
    manifest.upsert(&Record {
      src_path: src,
      sha256: Some(named.sha),
      // `d=` is what tells the two kinds apart and the only place the distance
      // survives, so a library deduped under `near = "keep"` keeps saying which
      // copies were near rather than exact.
      status: if named.dist.is_some() {
        Status::DupNear
      } else {
        Status::DupExact
      },
      near_of: Some(keeper.to_string()),
      near_dist: named.dist,
      ..Default::default()
    })?;
    n += 1;
  }
  Ok(n)
}

/// The source a packet names, and whether that had to be a placeholder.
fn source_of(
  prov: &provenance::Provenance,
  digests: &HashMap<String, PathBuf>,
  out: &Path,
) -> (String, bool) {
  if let Some(path) = prov.identity.source(digests) {
    return (path, false);
  }
  let key = prov
    .identity
    .pending(prov.sha256.as_deref())
    .unwrap_or_else(|| {
      // A file that names no path, no digest, and no content hash. The last thing
      // that can make a row unique is the JPEG it came from.
      let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
      format!("{}out={name}", provenance::PENDING)
    });
  (key, true)
}

/// Move the database this rebuild replaces aside, and put the new one in its place.
///
/// Both renames happen after the new database is written and closed, so the failure
/// this is designed against — a rebuild that dies halfway — leaves the old manifest
/// exactly where it was plus a `.rebuilding` file to delete. The `-wal` and `-shm`
/// sidecars go with the database they belong to; a stray write-ahead log beside a file
/// it no longer describes is the sort of thing that makes a recovery look cursed.
fn swap(state_path: &Path, fresh: &Path) -> Result<Option<PathBuf>> {
  if !state_path.exists() {
    std::fs::rename(fresh, state_path).with_context(|| {
      format!(
        "moving {} to {}",
        fresh.display(),
        state_path.display()
      )
    })?;
    return Ok(None);
  }
  let stamp = naming::stamp_from_epoch(naming::now_secs());
  let aside = state_path.with_extension(format!(
    "sqlite3.pre-rebuild-{}-{}",
    stamp.0, stamp.1
  ));
  std::fs::rename(state_path, &aside).with_context(|| {
    format!(
      "moving {} aside to {}",
      state_path.display(),
      aside.display()
    )
  })?;
  for suffix in ["-wal", "-shm"] {
    let old = with_suffix(state_path, suffix);
    if old.exists() {
      let _ = std::fs::rename(&old, with_suffix(&aside, suffix));
    }
  }
  std::fs::rename(fresh, state_path).with_context(|| {
    format!(
      "moving the rebuilt manifest into {} — the previous one is safe at {}",
      state_path.display(),
      aside.display()
    )
  })?;
  Ok(Some(aside))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
  let mut name = path.as_os_str().to_os_string();
  name.push(suffix);
  PathBuf::from(name)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::{Paths, Workers};
  use crate::manifest::Listing;
  use crate::pipeline::{self, Captions, Options};
  use image::codecs::jpeg::JpegEncoder;
  use image::RgbImage;
  use std::sync::atomic::AtomicUsize;

  static NEXT: AtomicUsize = AtomicUsize::new(0);

  struct TempDir(PathBuf);

  impl TempDir {
    fn new(tag: &str) -> Self {
      let p = std::env::temp_dir().join(format!(
        "pc-rebuild-{}-{}-{}",
        std::process::id(),
        tag,
        NEXT.fetch_add(1, Ordering::SeqCst)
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

  /// A library in the shape the tool leaves one: sources in `src/`, the four output
  /// folders under `lib/`, the records beside `lib/exclude/`.
  struct Fixture {
    s: PathBuf,
    exclude: PathBuf,
    db: PathBuf,
    _root: TempDir,
  }

  impl Fixture {
    fn new(tag: &str) -> Self {
      let root = TempDir::new(tag);
      let s = root.0.join("src");
      for dir in ["final", "review", "exclude", "errors"] {
        std::fs::create_dir_all(root.0.join("lib").join(dir))
          .unwrap();
      }
      std::fs::create_dir_all(&s).unwrap();
      Self {
        // `run` canonicalizes the source root, and `directory_digests` digests the
        // canonical spelling, so a test that keyed a row by `/var/...` while the
        // library stored `/private/var/...` would be testing nothing.
        s: pipeline::canonical(&s),
        exclude: pipeline::canonical(
          &root.0.join("lib").join("exclude"),
        ),
        db: root.0.join("db.sqlite3"),
        _root: root,
      }
    }

    fn config(&self) -> Config {
      let lib = self.s.parent().unwrap().join("lib");
      let mut cfg = Config {
        paths: Paths {
          sources: vec![self.s.clone()],
          final_dir: Some(lib.join("final")),
          review: Some(lib.join("review")),
          exclude: Some(self.exclude.clone()),
          errors: Some(lib.join("errors")),
        },
        workers: Workers { count: Some(1) },
        ..Default::default()
      };
      cfg.output.long_side = 32;
      cfg.output.min_long_side = 0;
      // Low enough that two photos are a session, which is what makes a label
      // recoverable by a test about recovering labels.
      cfg.occasions.min_photos = 2;
      cfg
    }
  }

  /// A JPEG whose content depends on `mode`, so distinct modes are distinct photos.
  fn make_jpeg(path: &Path, mode: u8) {
    let side = 96;
    let img = RgbImage::from_fn(side, side, |x, y| match mode {
      0 => image::Rgb([((x * 255) / side) as u8, 40, 200]),
      _ => image::Rgb([((y * 255) / side) as u8, 40, 200]),
    });
    let mut buf = Vec::new();
    JpegEncoder::new_with_quality(&mut buf, 92)
      .encode_image(&img)
      .unwrap();
    std::fs::write(path, buf).unwrap();
  }

  const SKIPPING: Options = Options {
    retry_errors: false,
    dry_run: false,
    no_decide: true,
    re_ask: false,
    captions: Captions::Off,
    from_files: false,
  };

  fn statuses(m: &Manifest) -> Vec<(String, i64)> {
    m.stats(0.5).unwrap().by_status
  }

  /// Delete a manifest the way losing one does — database and sidecars.
  fn lose(db: &Path) {
    for suffix in ["", "-wal", "-shm"] {
      let path = if suffix.is_empty() {
        db.to_path_buf()
      } else {
        with_suffix(db, suffix)
      };
      let _ = std::fs::remove_file(path);
    }
    assert!(!db.exists(), "the database is really gone");
  }

  /// A folder copied whole, the way a restored backup arrives: contents and layout,
  /// nothing followed and nothing skipped.
  fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
      let path = entry.path();
      let dest = to.join(entry.file_name());
      if path.is_dir() {
        copy_dir(&path, &dest);
      } else {
        std::fs::copy(&path, &dest).unwrap();
      }
    }
  }

  /// The claim this whole plan is built on, tested: delete the manifest, read the
  /// library back out of its own files, and get the same library.
  ///
  /// Three kinds of row are in scope at once, because they are recovered by three
  /// different means and losing any one of them would make the claim hollow. A keeper
  /// comes out of its own packet — hashes, capture time, the source's size and mtime.
  /// A duplicate comes out of the `dup=` line on the keeper that stands for it, which
  /// is the only record it has. An exclusion whose JPEG has been emptied out of
  /// `exclude/` comes out of `decisions.tsv`, and that row is the reason step 5 exists:
  /// without the file it is gone, and re-deriving it means re-paying the model and
  /// re-creating a JPEG somebody deleted on purpose.
  #[test]
  fn a_deleted_manifest_is_rebuilt_from_the_files_it_cached() {
    let fx = Fixture::new("library");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("a-copy.jpg"))
      .unwrap();
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();

    // One of the two keepers is dragged into `exclude/` by hand and then deleted from
    // there: the decision stands, the file does not. It is deliberately `b.jpg`'s —
    // the keeper that carries no `dup=` line — because a cluster's names leave the
    // library along with the file that held them, and this test is not about that.
    // Picking by name rather than by `kept[0]` matters: `outputs` has no `ORDER BY`,
    // so which keeper comes first is a fact about insertion order, and the wrong
    // choice would quietly drop the duplicate assertion below to zero.
    let before = Manifest::open(&fx.db).unwrap();
    let vetoed = before
      .outputs()
      .unwrap()
      .into_iter()
      .find(|r| r.src_path.ends_with("/b.jpg"))
      .and_then(|r| r.out_path)
      .expect("b.jpg was placed");
    drop(before);
    let moved =
      fx.exclude.join(Path::new(&vetoed).file_name().unwrap());
    std::fs::rename(&vetoed, &moved).unwrap();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();
    std::fs::remove_file(&moved).unwrap();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();

    let before = Manifest::open(&fx.db).unwrap();
    let salt = before.library().unwrap().salt.clone();
    let rows = statuses(&before);
    let source_bytes = before.stats(0.5).unwrap().placed_source_bytes;
    let records = fx.exclude.parent().unwrap().join("decisions.tsv");
    let tsv = std::fs::read(&records).unwrap();
    drop(before);

    lose(&fx.db);
    let report = run(&cfg, &fx.db, None, Some(&salt)).unwrap();
    assert_eq!(report.unreadable, 0);
    assert_eq!(report.absent, 0, "every file here was written by us");
    assert_eq!(report.unnamed, 0, "and the sources are mounted");
    assert_eq!(report.duplicates, 1, "the folded copy came back");

    let after = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      statuses(&after),
      rows,
      "the same counts by status out of the same files"
    );
    assert_eq!(
      after.stats(0.5).unwrap().placed_source_bytes, source_bytes,
      "the source's size is in the packet, so a keeper's row still describes the \
       original it came from"
    );
    assert_eq!(
      after.library().unwrap().salt,
      salt,
      "the rebuild was handed the salt it had to have"
    );

    // The exclusion with no JPEG anywhere: the row exists because the record said so,
    // and it still reads as the decision it was rather than as a count.
    let excluded = after
      .decisions()
      .unwrap()
      .into_iter()
      .filter(|r| r.status == Status::Excluded)
      .collect::<Vec<_>>();
    assert_eq!(excluded.len(), 1);
    assert!(
      excluded[0].sha256.is_some(),
      "and it can still be matched to the photo it was made about"
    );

    // The stronger claim: rendering the record from a *deleted* manifest produces the
    // bytes the run wrote. A restored row that carried a fresh timestamp would rewrite
    // the one column a reader cannot check against anything else, and this is how that
    // regression gets caught.
    let rebuilt = Manifest::open(&fx.db).unwrap();
    export::write(&cfg, &rebuilt).unwrap();
    assert_eq!(
      std::fs::read(&records).unwrap(),
      tsv,
      "decisions.tsv is byte-identical out of the rebuilt database"
    );
  }

  /// A rebuild is not a re-ingest, and the difference is what it costs: the sizes and
  /// timestamps written into the packet are the cascade's cache key, so a rebuilt row
  /// has to match the source on the next run or the recovery buys a 120 GB hashing
  /// pass instead of a library.
  ///
  /// Asserted at the cheapest place that shows it — the next ingest has nothing to do.
  #[test]
  fn a_rebuilt_library_is_not_a_library_that_looks_changed() {
    let fx = Fixture::new("rebuilt-quiet");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();
    let salt =
      Manifest::open(&fx.db).unwrap().library().unwrap().salt;
    lose(&fx.db);
    run(&cfg, &fx.db, None, Some(&salt)).unwrap();

    let after = pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();
    assert_eq!(
      after.todo, 0,
      "not one keeper looks changed: size and mtime came out of the packet"
    );
    assert_eq!(after.placed, 0);
    assert_eq!(after.gone, 0);
  }

  /// A rebuild with nothing mounted keys the rows it cannot name by what the files do
  /// know, and the next run with the share back turns those keys into paths.
  ///
  /// This is the half of step 6 that has to work on a restore from a backup on a
  /// machine that is not the NAS: the digest resolves when there is a tree to resolve
  /// it against, and until then a placeholder says so in its own key rather than
  /// inventing a path. The second half is the cascade's exemption for a placeholder —
  /// a row that admits it does not know where its source is does not need its old path
  /// proved missing before a new one is better than it.
  #[test]
  fn an_unmounted_source_waits_in_the_key_and_is_resolved_by_the_next_run(
  ) {
    let fx = Fixture::new("unmounted");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();
    let salt =
      Manifest::open(&fx.db).unwrap().library().unwrap().salt;
    lose(&fx.db);

    let blind = Config {
      paths: Paths {
        sources: vec![],
        ..cfg.paths.clone()
      },
      ..cfg.clone()
    };
    let report = run(&blind, &fx.db, None, Some(&salt)).unwrap();
    assert_eq!(report.keepers, 1);
    assert_eq!(
      report.unnamed, 1,
      "the source is nowhere to be found"
    );
    let m = Manifest::open(&fx.db).unwrap();
    let keys: Vec<String> = m
      .outputs()
      .unwrap()
      .iter()
      .map(|r| r.src_path.clone())
      .collect();
    assert!(
      keys.iter().all(|k| provenance::is_pending(k)),
      "a placeholder, spelled as one: {keys:?}"
    );
    assert!(
      !keys.iter().any(|k| k.contains("/src/")),
      "and no path invented: {keys:?}"
    );
    drop(m);

    // Mount the share. The source arrives at a path the manifest has never seen, and
    // the content hash is what puts the two together.
    let again = pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();
    assert_eq!(again.renamed, 1, "the digest became a path");
    assert_eq!(
      again.placed, 0,
      "and no second JPEG was written for it"
    );
    let m = Manifest::open(&fx.db).unwrap();
    let row = m
      .get(&fx.s.join("a.jpg").to_string_lossy())
      .unwrap()
      .expect("the row, named after its source at last");
    assert!(!provenance::is_pending(&row.src_path));
  }

  /// A salt handed in on the command line is the salt that gets used, even against a
  /// database that disagrees — and the disagreement is then visible in the files.
  ///
  /// Quietly preferring the existing database was the defect: the operator named which
  /// library these folders mean, which is exactly the question `--from` cannot answer on
  /// its own, and was overruled with no record of it. The override has a price and the
  /// rebuild shows it — every `dir=` resolves to nothing until a run over the mounted
  /// sources rewrites it — which is what the warning is for.
  #[test]
  fn an_explicit_salt_overrides_the_one_on_disk() {
    let fx = Fixture::new("salt-override");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();
    let prior =
      Manifest::open(&fx.db).unwrap().library().unwrap().salt;

    // No flag: the existing database wins, which is the rule the whole step is built
    // on and the reason a rebuild cannot be trusted to `open` a fresh one.
    run(&cfg, &fx.db, None, None).unwrap();
    assert_eq!(
      Manifest::open(&fx.db).unwrap().library().unwrap().salt,
      prior,
      "inherited, not minted"
    );

    let other = "f".repeat(32);
    assert_ne!(prior, other);
    let report = run(&cfg, &fx.db, None, Some(&other)).unwrap();
    assert_eq!(report.keepers, 1);
    assert_eq!(
      Manifest::open(&fx.db).unwrap().library().unwrap().salt,
      other,
      "the value on the command line, not the one it was given to override"
    );
    assert_eq!(
      report.unnamed, 1,
      "and the cost of a salt the files were not written with, said out loud \
       as a source nothing resolves"
    );
  }

  /// A rebuild never mints a salt.
  ///
  /// With no prior database there is nothing to inherit, and a fresh salt turns every
  /// `dir=` digest in the library into one nothing resolves: every source looks new and
  /// the recovery costs a full read pass over the originals. So it asks, by name, for
  /// the value `stats --show-salt` printed.
  #[test]
  fn a_rebuild_with_no_salt_to_inherit_refuses_and_writes_nothing() {
    let fx = Fixture::new("no-salt");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();
    lose(&fx.db);

    let err = run(&cfg, &fx.db, None, None).unwrap_err().to_string();
    assert!(err.contains("--salt"), "{err}");
    assert!(
      !fx.db.exists(),
      "refused before a database exists, not after a library was rebuilt wrong"
    );
  }

  /// A folder holding nothing this tool wrote is not an empty library.
  ///
  /// The counts a rebuild prints are only worth anything if the one case that would
  /// produce an empty manifest is the one case it refuses: a share that blinked reads
  /// as a folder of files with no provenance, and a sweep that believed it would write
  /// an empty record over a real library and then re-ingest the whole thing.
  #[test]
  fn a_folder_with_no_provenance_is_refused_not_emptied() {
    let fx = Fixture::new("unstamped");
    // A JPEG in the keeper folder that carries no packet: somebody else's photo under
    // one of our names, or output from a build that stamped nothing.
    make_jpeg(
      &fx.s.parent().unwrap().join("lib/final/foreign.jpg"),
      0,
    );
    let cfg = fx.config();

    let err = run(&cfg, &fx.db, None, Some("0".repeat(32).as_str()))
      .unwrap_err()
      .to_string();
    assert!(
      err.contains("refusing to write an empty manifest"),
      "{err}"
    );
    assert!(!fx.db.exists());
  }

  /// The occasion names survive, because they were written out beside the photos and
  /// not into them.
  ///
  /// A label belongs to three hundred photos, which is why it lives in a file rather
  /// than in the JPEGs; `occasion_id` itself is derived from a `taken_at` that is in
  /// the file, so a rebuild can group the library again and put the label back on the
  /// session the grouper produced — with the date a human agreed to it, not the date
  /// the recovery ran.
  #[test]
  fn a_renamed_occasion_comes_back_from_the_file_beside_the_photos() {
    let fx = Fixture::new("labels");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();

    let before = Manifest::open(&fx.db).unwrap();
    let listing = Listing {
      limit: 5,
      ..Default::default()
    };
    let sessions = before.sessions(&listing, 0.5).unwrap().sessions;
    assert_eq!(sessions.len(), 1, "two photos, one afternoon");
    let id = sessions[0].id.clone();
    before.set_name(&id, "Sample wedding").unwrap();
    drop(before);
    // The command that writes a label is the command that rewrites its backup.
    let m = Manifest::open(&fx.db).unwrap();
    export::write(&cfg, &m).unwrap();
    let salt = m.library().unwrap().salt.clone();
    drop(m);

    lose(&fx.db);
    let report = run(&cfg, &fx.db, None, Some(&salt)).unwrap();
    assert_eq!(report.labels, 1);

    let after = Manifest::open(&fx.db).unwrap();
    let named = after.name_counts().unwrap();
    assert_eq!(
      named.named, 1,
      "and it landed on a session that exists"
    );
    let sessions = after
      .sessions(&listing, 0.5)
      .unwrap()
      .sessions
      .iter()
      .map(|s| (s.id.clone(), s.name.clone()))
      .collect::<Vec<_>>();
    assert_eq!(
      sessions,
      vec![(id.clone(), Some("Sample wedding".to_string()))],
      "the same id, out of the same capture times"
    );
    // `confirmed_at` is the only thing that tells a name from a guess once there is no
    // listing on screen to say which is which, so it comes back rather than now.
    let label = after
      .session_labels()
      .unwrap()
      .into_iter()
      .find(|l| l.occasion_id == id)
      .expect("the label");
    assert!(label.confirmed_at.is_some());
  }

  /// A library copied somewhere else is rebuilt from *that* copy — folders, records
  /// and all — under the folder names `[paths]` gives them.
  ///
  /// `--from` is the flag for a restored backup or a drive mounted somewhere else, and
  /// the shape of a library is the names in `[paths]` joined to the new root rather
  /// than the literals `final` and `review`. So the test renames the keeper folder in
  /// the copy and says so in config: a `--from` that read the configured folders, or
  /// that looked for a folder called `review`, reports an empty library with total
  /// confidence, which is the one outcome this step refuses everywhere else.
  #[test]
  fn rebuilding_from_a_folder_reads_that_folder_and_no_other() {
    let fx = Fixture::new("from");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("a-copy.jpg"))
      .unwrap();
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();

    // A named occasion, so the records beside the photos are in scope too.
    let before = Manifest::open(&fx.db).unwrap();
    let listing = Listing {
      limit: 5,
      ..Default::default()
    };
    let id = before.sessions(&listing, 0.5).unwrap().sessions[0]
      .id
      .clone();
    before.set_name(&id, "Sample wedding").unwrap();
    export::write(&cfg, &before).unwrap();
    let salt = before.library().unwrap().salt.clone();
    drop(before);

    let lib = fx.exclude.parent().unwrap().to_path_buf();
    let backup = lib.parent().unwrap().join("backup");
    copy_dir(&lib, &backup);
    std::fs::rename(backup.join("review"), backup.join("pending"))
      .unwrap();
    // The library still sitting where config points loses its record: a label read
    // back here came out of the copy, and from nowhere else.
    std::fs::remove_file(lib.join("occasions.tsv")).unwrap();
    let cfg = Config {
      paths: Paths {
        review: Some(lib.join("pending")),
        ..cfg.paths.clone()
      },
      ..cfg.clone()
    };

    lose(&fx.db);
    let report =
      run(&cfg, &fx.db, Some(&backup), Some(&salt)).unwrap();
    assert_eq!(report.unreadable, 0);
    assert_eq!(report.absent, 0);
    assert_eq!(report.unnamed, 0, "the sources are mounted");
    assert_eq!(
      report.duplicates, 1,
      "the cluster came out of the copy's own keeper"
    );
    assert_eq!(
      report.labels, 1,
      "and the label out of the copy's records"
    );

    let root = pipeline::canonical(&backup);
    let root = root.to_string_lossy().into_owned();
    let outs: Vec<String> = Manifest::open(&fx.db)
      .unwrap()
      .outputs()
      .unwrap()
      .into_iter()
      .map(|r| r.out_path.expect("a rebuilt keeper has a file"))
      .collect();
    assert_eq!(outs.len(), 2, "{outs:?}");
    assert!(
      outs.iter().all(|out| out.starts_with(&root)),
      "every row points inside {root}, none at [paths]: {outs:?}"
    );
  }

  /// A database that was there is kept, not deleted, and the new one takes its place.
  #[test]
  fn the_manifest_a_rebuild_replaces_is_left_behind() {
    let fx = Fixture::new("preserved");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    pipeline::run(&cfg, SKIPPING, &fx.db).unwrap();
    let salt =
      Manifest::open(&fx.db).unwrap().library().unwrap().salt;

    let report = run(&cfg, &fx.db, None, Some(&salt)).unwrap();
    let aside =
      report.preserved.as_ref().expect("there was one to keep");
    assert!(
      aside.exists(),
      "the old database is where the message said"
    );
    assert!(fx.db.exists(), "and the new one is in its place");
    assert_ne!(aside, &fx.db);
    // The line the operator reads says so too, because a recovery that moved the old
    // manifest quietly is a recovery nobody runs twice.
    assert!(
      report
        .pending()
        .iter()
        .any(|n| n.contains("previous manifest")),
      "{:?}",
      report.pending()
    );
  }
}

/// The index a run dedupes against, built out of the output folders instead of the
/// manifest.
///
/// `ingest --from-files` asks for it: the flag for a manifest you have stopped
/// trusting, and the two-index equivalence that keeps the two honest — the same run
/// against both has to pick the same work.
///
/// Three things about what goes in, all of them deliberate.
///
/// **A file whose source cannot be named is still indexed**, under the placeholder its
/// own packet resolves to, and the returned count says how many — it is a description
/// of the index, not a subtraction from it. Leaving those files out would be the
/// tidier-looking choice and the worse one: a `none` library would come back with an
/// empty index and every keeper in it would be re-encoded, which is a bigger damage
/// than a `#dir=` path in a `near_of` column. Every entry is still something a JPEG
/// said about itself, which is the property the flag exists to have.
///
/// **A file in `errors/` is not indexed at all.** Its row declines the same hashes, for
/// the reason [`Origin::Errors`] gives: a photo nothing ever kept must not start filing
/// byte-identical sources as its duplicates. The equivalence this flag is promised is
/// against the rows `load_hashes` reads, so the two have to decline the same photos.
///
/// **The `dup=` lines are deliberately not read.** They cannot improve a hash index:
/// the copies folded into a keeper share its content hash, so `sha=` already answers
/// for them, and a *near* duplicate's own hash is not in the line at all — only its
/// `d=<hamming>` distance from the keeper, which is a fact about a pair and cannot be
/// indexed as a lookup key. Indexing a near duplicate's sha from a cluster line would
/// be actively wrong: the next copy of it would be filed `dup_exact`, and the distance
/// is exactly what the two kinds are distinguished by. What a cluster line is for is
/// [`crate::rebuild`], which turns the names back into rows.
///
/// The count of entries is also not the count of files read: keepers sharing bytes
/// share an entry, since the index maps a hash to one path.
pub fn index(
  cfg: &Config,
  dirs: &Dirs,
  salt: &str,
  workers: usize,
) -> Result<(HashIndex, usize)> {
  let digests = directory_digests(cfg, salt);
  let read = read_folders(dirs, workers)?;
  let mut index = HashIndex::default();
  let mut unnamed = 0;
  for found in &read.found {
    // A failure's file is not evidence for the index, which is what its row says
    // as well ([`Origin::Errors`]): the equivalence this index is built to keep is
    // against the rows `load_hashes` reads, and a photo nothing ever kept must not
    // answer for other people's bytes from either source.
    if found.origin == Origin::Errors {
      continue;
    }
    let (src, pending) = source_of(&found.prov, &digests, &found.out);
    unnamed += usize::from(pending);
    if let Some(sha) = &found.prov.sha256 {
      index.sha.insert(sha.clone(), src.clone());
    }
    if let Some(hex) = &found.prov.phash {
      if let Ok(h) = u64::from_str_radix(hex, 16) {
        index.near.push((h, src));
      }
    }
  }
  Ok((index, unnamed))
}
