//! Rebuild: the claim that the files are the record, made testable.
//!
//! Reads a library back out of the JPEGs in the two output folders and writes a
//! fresh manifest. It decides nothing and it is not a run: no photo is placed, no
//! JPEG is written, no model is asked anything.
//!
//! What it cannot recover and says so about, and why the path salt is inherited
//! rather than minted: [docs/internals.md](../docs/internals.md#rebuild).

use crate::audit::decision_in;
use crate::cluster;
use crate::config::Config;
use crate::decide::{self, Answers, Decision};
use crate::dirs::{canonical, Dirs, Folder};
use crate::manifest::{HashIndex, Library, Manifest, Record, Status};
use crate::naming;
use crate::occasion;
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
  folder: Folder,
  prov: provenance::Provenance,
}

/// What the folder a photo was read out of says its decision is, given what the
/// answers in its packet classified as.
///
/// [`crate::audit::decision_in`] is the rule, so a rebuild and a folder sweep
/// cannot disagree about what a folder means: the queue was the one folder whose
/// meaning changed depending on which of them was asking, and there is one reading
/// left.
///
/// What is *not* a parameter anywhere, in either reader: deriving the decision
/// from the answers instead of from the folder. That is not a cosmetic difference —
/// it rewrites every hand overrule in a library back into the model's own opinion: a
/// receipt somebody rescued into `final/` comes back as a keeper the model wanted
/// excluded, which is (i) the one signal `--re-ask` counts and warns about before
/// overwriting a person's work, (ii) the difference between `exclude(blur)` and
/// `keep` in the row's `decision` column, and (iii) a keeper that drops out
/// of the caption queue, whose `alt` is then sitting on a row nothing describes any
/// more. A recovery is not allowed to edit the decisions it was sent to preserve.
fn decision_said(
  folder: Folder,
  said: Option<Decision>,
) -> Option<String> {
  decision_in(folder, said.map(|decision| decision.as_str()))
}

/// What one rebuild did.
#[derive(Debug, Default)]
pub struct Report {
  /// Rows written from a JPEG in `final/`.
  pub keepers: usize,
  pub excluded: usize,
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
  /// Rows *written* under a [`provenance`] placeholder because the files could not
  /// name their source — a `dir=` digest with no mounted tree to resolve it, or the
  /// `none` form — waiting for the run that has the share mounted.
  pub unnamed: usize,
  /// Where the database this rebuild replaced was moved to.
  pub preserved: Option<PathBuf>,
}

impl Report {
  /// The line the command prints: one shape for one library, so two rebuilds can be
  /// diffed by eye and `0 unreadable` reads as a claim rather than a default.
  ///
  /// No failure count, because a rebuild cannot have one: the two folders are the
  /// only thing it reads, and a failure owns no file. What it says is what the
  /// library holds.
  pub fn line(&self) -> String {
    format!(
      "rebuild: {} keepers · {} excluded · {} duplicate paths · \
       {} absent · {} unreadable",
      self.keepers,
      self.excluded,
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
    if let Some(aside) = &self.preserved {
      parts.push(format!(
        "previous manifest kept as {}",
        aside.display()
      ));
    }
    parts
  }
}

/// Rebuild the manifest from the files inside the two output folders.
///
/// `from` re-roots the library at a folder holding `final/` and `exclude/`
/// — a restored backup, a drive mounted somewhere else — instead of the configured
/// paths. `salt` is the one value no JPEG carries; see [`salt_of`].
///
/// The two folders are the whole input. Nothing beside them is read, because nothing
/// beside them is left to read: every exclusion has a JPEG, every duplicate rides on
/// its keeper's list, and a failure wrote no file and so is not a decision a recovery
/// could make — the next ingest re-attempts it, which is the retry rather than a gap.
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
    Some(root) => Dirs::from_root(root, cfg),
    None => Dirs::resolve(cfg)?,
  };
  let library = salt_of(state_path, salt, from)?;
  // The digest of every directory the sources hold, so a `dir=9f2c…` in a JPEG can be
  // turned back into `/photos/event-b` without
  // reading a single photo — because the digest was computed over the spelled-out
  // directory and this run is standing in it. Empty when nothing is mounted, which is
  // the case the placeholder keys exist for.
  let digests = directory_digests(cfg, &library.salt);

  let read = read_folders(&dirs, cfg.worker_count())?;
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

  // Nothing else is read. Step 2 put an answer inside every file that has one, so
  // the two folders are the whole library: an exclusion is a JPEG in `exclude/`, a
  // duplicate is a name on its keeper's list, and a failure wrote no file and so is
  // not a decision anything can recover — the next ingest re-attempts it, which is
  // the retry rather than a gap.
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
  // Every source this rebuild has written a row for, which is also the answer to
  // "did a JPEG already speak for this photo" — the check that keeps a keeper's own
  // file and a `dup=` line naming the same source from writing two rows.
  let mut written: HashSet<String> = HashSet::new();

  for found in &read.found {
    let (src, unnamed) = source_of(&found.prov, &digests, &found.out);
    if !written.insert(src.clone()) {
      eprintln!(
        "two files claim {src}, so {} is left out of the rebuilt manifest: \
         that is a cluster with two keepers, and `check` reports the file with \
         no row behind it",
        found.out.display()
      );
      continue;
    }
    // Counted *after* the insert, as `duplicates` is below: the report prints what
    // the rebuilt library carries, not what the files were handed. A photo refused a
    // row is reported where it was refused, and the keepers and excluded counts
    // already follow this rule by being taken off the folder a written row came from.
    report.unnamed += usize::from(unnamed);
    let record = row(found, &src, cfg);
    // Counted off the folder rather than the status it was turned into: the two
    // are the same fact, and the two folders are the whole list, so there is no
    // leftover case to guess an answer for.
    match found.folder {
      Folder::Final => report.keepers += 1,
      Folder::Exclude => report.excluded += 1,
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

  // Sessions are derived from `taken_at`, which every stamped file carries, so a
  // rebuilt library groups itself without waiting for some later ingest to notice.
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
        })
      }
      _ => Ok(library),
    };
  }
  match salt {
    Some(salt) => Ok(Library { salt: salt.to_string() }),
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
    let mut stack = vec![canonical(root)];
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

/// Read every JPEG in the two folders, in parallel, one 64 KiB prefix each.
///
/// The same shape as `check`'s sweep for the same reason: the work is one read per
/// file, dominated by how fast the share answers, and a static split lets one stalled
/// file hold up the thread that was handed it. Thirty thousand keepers is roughly
/// 120 MB and no pixel decode anywhere in it.
fn read_folders(dirs: &Dirs, workers: usize) -> Result<Read> {
  let mut candidates: Vec<(Folder, PathBuf)> = Vec::new();
  for (folder, dir) in dirs.answers() {
    candidates
      .extend(jpegs(dir).into_iter().map(|path| (folder, path)));
  }
  let candidates: &[&[(Folder, PathBuf)]] = &[&candidates];
  let cursor = AtomicUsize::new(0);
  let next = &cursor;
  let mut read = std::thread::scope(|scope| {
    let pool: Vec<_> = (0..workers
      .max(1)
      .min(candidates[0].len().max(1)))
      .map(|_| {
        scope.spawn(move || {
          let mut mine = Read::default();
          while let Some((folder, path)) =
            candidates[0].get(next.fetch_add(1, Ordering::Relaxed))
          {
            match provenance::read_provenance(path) {
              Reading::Provenanced(prov) => mine.found.push(Found {
                out: path.clone(),
                folder: *folder,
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
/// The folder is the record: `final/` holds photos still in the library,
/// `exclude/` holds photos out of it. That
/// mapping is the one `audit` applies to a hand moving a file, so a rebuild and a
/// folder sweep cannot disagree about what a folder means — and neither can the
/// folder and the packet, because [`decision_said`] settles the two the same way
/// the audit does rather than letting the answers in the file overrule the folder a
/// person has just rearranged.
fn row(found: &Found, src: &str, cfg: &Config) -> Record {
  let prov = &found.prov;
  let said = prov
    .answers
    .as_deref()
    .and_then(Answers::from_json)
    .map(|a| decide::classify(&a, &cfg.model.criteria()));
  let decision = decision_said(found.folder, said);
  // A rule's text belongs in `error` exactly when nothing else on the row explains
  // it. Writing a reason beside a `decision` the column is already going to spell
  // would be the same sentence twice, and the second copy is the one a later reader
  // would start distrusting.
  let explained = decision.is_some();
  Record {
    src_path: src.to_string(),
    // From the packet, not from the JPEG: the row's cache key is about the *source*,
    // and these are the two numbers v3 step 1 wrote into the file so a rebuild
    // with no source tree mounted would still produce rows the next run agrees
    // with. Zero would make every file in the library look changed, and re-pay a
    // hashing pass for the privilege.
    size: prov.size.unwrap_or(0),
    mtime_ns: prov.mtime_ns.unwrap_or(0),
    sha256: prov.sha256.clone(),
    phash: prov.phash.clone(),
    format: prov.fmt.clone(),
    taken_at: prov.taken.clone(),
    status: found.folder.status(),
    decision,
    answers: prov.answers.clone(),
    near_of: None,
    near_dist: None,
    out_path: Some(found.out.to_string_lossy().into_owned()),
    out_bytes: std::fs::metadata(&found.out)
      .map(|md| md.len() as i64)
      .unwrap_or(0),
    error: (!explained).then(|| floor_note(prov, cfg)).flatten(),
    alt: prov.alt.clone(),
  }
}

/// Why the size floor put this photo out, re-said from the pixels in its packet.
///
/// [`crate::config::Output::floor_note`] is the one owner of the test and the
/// sentence; this is the second caller, and the reason the pair `w=`/`h=` is in the
/// packet at all. `[output].long_side` has already shrunk the picture by the time it
/// is on disk, so the file standing in `exclude/` is the wrong thing to measure — a
/// 2048px keeper that came off a 600×800 original would come back calling itself big.
///
/// **It speaks on one row only, and only because nothing else can.** `explained` in
/// [`row`] is `decision.is_some()`, and a `decision` already names who acted, so a
/// hand veto and an `exclude(blur)` are never overwritten by a rule's text. What that
/// leans on is a rule about the write side: *the size floor is the only thing that
/// puts a photo in `exclude/` without asking it anything* — no answers, no word. A
/// second rule that did the same would arrive here as a row with no `answers` and get
/// called a thumbnail.
///
/// **The floor is the one this run is configured with, not the one that spoke.** The
/// packet holds the measurement and not the verdict, so this says what *today's*
/// `min_long_side` makes of those pixels: lower or switch off the floor between a run
/// and a recovery and a genuine floor exclusion comes back with no reason; raise it
/// and a row the run left reasonless can gain one. Either way the sentence is true of
/// the library as configured — but it is the one place a recovery consults config
/// about a photo instead of reading it. Checking the measurement against the floor is
/// also what stops a photo whose `ans=` was dropped for length from being called a
/// thumbnail it never was, and that is the failure worth paying the first two for.
fn floor_note(
  prov: &provenance::Provenance,
  cfg: &Config,
) -> Option<String> {
  let (w, h) = (prov.width?, prov.height?);
  let (w, h) = (u32::try_from(w).ok()?, u32::try_from(h).ok()?);
  cfg.output.floor_note(w, h)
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
    let Some(src) = named.identity.row_key(Some(&named.sha), digests)
    else {
      // A name with no identity and no sha is not a name. The writer cannot make
      // one; a hand-edited packet might.
      continue;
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
///
/// `row_key` is the resolution — path, then digest-derived placeholder — and lives
/// with the identities it reads. The only thing left to decide here is the last
/// resort for the one packet with neither: `#out=<file>`, the JPEG itself, which at
/// least keeps two such photos apart.
fn source_of(
  prov: &provenance::Provenance,
  digests: &HashMap<String, PathBuf>,
  out: &Path,
) -> (String, bool) {
  let key = prov
    .identity
    .row_key(prov.sha256.as_deref(), digests)
    .unwrap_or_else(|| {
      // A file that names no path, no digest, and no content hash: the last thing
      // that can make a row unique is the JPEG it came from.
      let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
      provenance::pending_out(&name)
    });
  // "was not where the row said" and "is a placeholder" are the same fact here: a
  // key that did not resolve is spelled as one, so the flag is read off the result
  // rather than tracked alongside it.
  let unnamed = provenance::is_pending(&key);
  (key, unnamed)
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
  use crate::pipeline::{self, Captions, Options};
  use crate::provenance::IdentityForm;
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

  /// A library in the shape the tool leaves one: sources in `src/`, the output
  /// folders under `lib/`.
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
      for dir in ["final", "exclude"] {
        std::fs::create_dir_all(root.0.join("lib").join(dir))
          .unwrap();
      }
      std::fs::create_dir_all(&s).unwrap();
      Self {
        // `run` canonicalizes the source root, and `directory_digests` digests the
        // canonical spelling, so a test that keyed a row by `/var/...` while the
        // library stored `/private/var/...` would be testing nothing.
        s: canonical(&s),
        exclude: canonical(&root.0.join("lib").join("exclude")),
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
          exclude: Some(self.exclude.clone()),
        },
        workers: Workers { count: Some(1) },
        ..Default::default()
      };
      cfg.output.long_side = 32;
      cfg.output.min_long_side = 0;
      cfg
    }
  }

  /// A JPEG whose content depends on `mode`, so distinct modes are distinct photos.
  fn make_jpeg(path: &Path, mode: u8) {
    make_jpeg_at(path, mode, 96);
  }

  /// The same at `side` pixels: two sizes is all a test needs to put one photo under
  /// `[output].min_long_side` and leave its neighbour over it.
  fn make_jpeg_at(path: &Path, mode: u8, side: u32) {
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

  const OFF: Options = Options {
    retry_errors: false,
    dry_run: false,
    re_ask: false,
    captions: Captions::Off,
    from_files: false,
  };

  /// A library, built the way a run builds one — re-encode, ask, place — with the
  /// judge of [`pipeline::keep_everything`] finding every photo worth keeping. These
  /// tests are about what a recovery reads back out of a JPEG, not about what a model
  /// made of it, and keepers in `final/` are what a rebuild has to have to rebuild.
  fn ask_and_keep(
    cfg: &Config,
    db: &Path,
  ) -> Result<pipeline::Summary> {
    pipeline::keep_everything(cfg, OFF, db)
  }

  fn statuses(m: &Manifest) -> Vec<(String, i64)> {
    m.stats(0.5).unwrap().by_status
  }

  /// The row key of every photo the rebuilt library holds a JPEG for, sorted.
  ///
  /// Sorted because `outputs` has no `ORDER BY` and because a `none` rebuild re-keys
  /// a library onto content hashes: the same library, in another order. Order of its
  /// own is nothing here's business, and asserting on it would be asserting on SQLite.
  ///
  /// `outputs` skips a row whose `status` it cannot read rather than failing, so this
  /// is a list of what the library could say about itself, not a count of what it
  /// holds — which is why the tests below also compare [`statuses`], whose counts come
  /// straight out of SQL, and the rebuild's own `keepers + excluded`.
  fn keys_of(m: &Manifest) -> Vec<String> {
    let mut keys: Vec<String> = m
      .outputs()
      .unwrap()
      .into_iter()
      .map(|r| r.src_path)
      .collect();
    keys.sort();
    keys
  }

  /// How many of those keys admit they do not name a source.
  fn pending(keys: &[String]) -> usize {
    keys.iter().filter(|k| provenance::is_pending(k)).count()
  }

  /// Why each rebuilt photo says it left the library, where the row says anything.
  /// The length of this is the count of rows that still name who acted — which,
  /// since step 3, is a reason read out of the JPEG rather than out of a file beside
  /// the folder, and only the size floor's is a reason a `decision` does not spell.
  fn reasons_of(m: &Manifest) -> Vec<String> {
    let mut why: Vec<String> = m
      .outputs()
      .unwrap()
      .into_iter()
      .filter_map(|r| r.error.filter(|w| !w.is_empty()))
      .collect();
    why.sort();
    why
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
  /// is the only record it has. And the exclusion a hand made comes out of the pair
  /// the folder and the packet are: `exclude/` says it is out, the packet says the
  /// model wanted it kept, and the row has to hold *both* — a recovery that derived
  /// the word from the answers instead of from the folder would edit the person's
  /// veto back into the model's opinion.
  #[test]
  fn a_deleted_manifest_is_rebuilt_from_the_files_it_cached() {
    let fx = Fixture::new("library");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("a-copy.jpg"))
      .unwrap();
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    ask_and_keep(&cfg, &fx.db).unwrap();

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
    ask_and_keep(&cfg, &fx.db).unwrap();
    std::fs::remove_file(&moved).unwrap();
    ask_and_keep(&cfg, &fx.db).unwrap();

    let before = Manifest::open(&fx.db).unwrap();
    let salt = before.library().unwrap().salt.clone();
    let rows = statuses(&before);
    let source_bytes = before.stats(0.5).unwrap().placed_source_bytes;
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

    // The exclusion whose JPEG a hand deleted and a later run put back: it has a file
    // again, so the rebuild reads it off the folder — and it has to come back holding
    // *both* halves, because `decision = keep` under `status = excluded` is the record
    // of a person overriding the model, and the one thing a recovery is not allowed to
    // edit back into the model's own opinion.
    let excluded = after
      .outputs()
      .unwrap()
      .into_iter()
      .filter(|r| r.status == Status::Excluded)
      .collect::<Vec<_>>();
    assert_eq!(excluded.len(), 1);
    let veto = &excluded[0];
    assert!(
      veto.sha256.is_some(),
      "and it can still be matched to the photo it was made about"
    );
    assert_eq!(
      veto.decision.as_deref(),
      Some("keep"),
      "the hand's word is copied verbatim, not re-derived from the answers \
       the packet holds"
    );
  }

  /// Every identity form lands on the same row key whether or not a source tree is
  /// mounted to resolve it — and on a placeholder that admits it cannot, when there
  /// is not.
  ///
  /// A source is written into a JPEG in one of three spellings, which differ again
  /// depending on whether a `dir=` digest has a tree to resolve against. The key a row
  /// is written under is the answer to that, and it has to be the same answer the
  /// *next* run computes — a rebuild that keyed a photo by a placeholder and an ingest
  /// that later finds the real path are the same photo, and putting them together is
  /// the cascade's rename rather than a duplicate. Getting it wrong is the quiet kind
  /// of loss: it reports success the whole way. So every form goes through both
  /// libraries.
  ///
  /// Two photos leave the library, for different reasons, and what each one proves is
  /// a different thing:
  ///
  /// - `small.jpg` is under `[output].min_long_side`, so a rule excluded it and left
  ///   its JPEG in `exclude/`. The floor's reason says `too small: 96x96` while the
  ///   JPEG on disk is 32 pixels across — `[output].long_side` shrank it — so that
  ///   number can only have come out of the packet's `w=` and `h=`, and a rebuild that
  ///   read the file's own dimensions instead would fail here with 32x32.
  /// - `hand.jpg` was dragged into `exclude/` and then deleted from there, which every
  ///   run since answers by putting the JPEG back. It has no reason column at all: the
  ///   folder says out, the packet says the model wanted it kept, and the two together
  ///   are the record. So this photo is here for the key and the placeholder.
  ///
  /// The two rebuilds then agree on every count except the one that says whether the
  /// sources were mounted, and the next ingest over the mounted share turns every
  /// placeholder back into a path with nothing re-encoded: the leniency a placeholder
  /// buys is a loan, and this is the run that pays it.
  ///
  /// The one form that does not move between the two runs is its own claim — `plain`'s
  /// identity *is* a path, so nothing mounted costs it nothing, and `none` says nothing
  /// about where a photo came from, so a mount buys it nothing. Only `name` changes.
  #[test]
  fn every_identity_form_keys_one_photo_the_same_two_ways() {
    for form in
      [IdentityForm::Plain, IdentityForm::Name, IdentityForm::None]
    {
      let fx = Fixture::new("identity-keys");
      make_jpeg(&fx.s.join("small.jpg"), 0);
      make_jpeg_at(&fx.s.join("hand.jpg"), 1, 120);
      let mut cfg = fx.config();
      // Between the two photos, so one leaves on a rule and one on a hand.
      cfg.output.min_long_side = 97;
      cfg.output.identity = form;
      ask_and_keep(&cfg, &fx.db).unwrap();

      // The hand move, applied by the run that notices it; then the file is emptied
      // out of `exclude/`, which leaves the decision and not the JPEG.
      let jpeg_of = |name: &str| -> PathBuf {
        Manifest::open(&fx.db)
          .unwrap()
          .outputs()
          .unwrap()
          .into_iter()
          .find(|r| r.src_path.ends_with(name))
          .and_then(|r| r.out_path)
          .map(PathBuf::from)
          .expect("the JPEG the run wrote")
      };
      let hand = jpeg_of("hand.jpg");
      let dragged = fx.exclude.join(hand.file_name().unwrap());
      std::fs::rename(&hand, &dragged).unwrap();
      ask_and_keep(&cfg, &fx.db).unwrap();
      std::fs::remove_file(&dragged).unwrap();
      ask_and_keep(&cfg, &fx.db).unwrap();

      let before = Manifest::open(&fx.db).unwrap();
      let salt = before.library().unwrap().salt.clone();
      let rows = statuses(&before);
      drop(before);
      let sources: Vec<String> = ["hand.jpg", "small.jpg"]
        .iter()
        .map(|n| fx.s.join(n).to_string_lossy().into_owned())
        .collect();

      // `plain` names a source wherever it is read, `none` never does, and `name`
      // needs a mounted tree to turn its digest into a path: it is the only form
      // whose keys change between the two runs below.
      let named = |share: bool| match form {
        IdentityForm::Plain => true,
        IdentityForm::Name => share,
        IdentityForm::None => false,
      };
      let checked = |keys: &[String], share: bool, when: &str| {
        assert_eq!(
          pending(keys),
          if named(share) { 0 } else { keys.len() },
          "{form:?} {when}: {keys:?}"
        );
        if named(share) {
          assert_eq!(keys, sources, "{form:?} {when}");
        }
      };

      // Mounted: both rows come back, keyed on their own sources where the form
      // can name one at all.
      lose(&fx.db);
      let mounted = run(&cfg, &fx.db, None, Some(&salt)).unwrap();
      // The line the command prints, tied to the files on disk: the report counts
      // rows it wrote, and a rebuilt row that later fails to read back is exactly
      // the difference this catches, since `keys_of` below reads through the
      // listing that skips a row it cannot parse.
      assert_eq!(
        mounted.keepers + mounted.excluded,
        2,
        "{form:?}: two JPEGs in the two folders, two rows claimed"
      );
      let after = Manifest::open(&fx.db).unwrap();
      assert_eq!(statuses(&after), rows, "{form:?}");
      let keys = keys_of(&after);
      assert_eq!(
        mounted.unnamed,
        pending(&keys),
        "{form:?}: the report counts the rows actually written, and says \
         which of them needed a placeholder"
      );
      checked(&keys, true, "mounted");
      let why = reasons_of(&after);
      assert_eq!(
        why,
        vec!["too small: 96x96".to_string()],
        "{form:?}: the size floor's is the one reason a `decision` column does not \
         spell, and the JPEG on disk is 32 pixels across — so those numbers came out \
         of the packet and nowhere else"
      );
      drop(after);

      // Nothing mounted: the same library, and the keys of the rows that needed
      // a tree are placeholders.
      lose(&fx.db);
      let blind = Config {
        paths: Paths {
          sources: vec![],
          ..cfg.paths.clone()
        },
        ..cfg.clone()
      };
      let blind_run = run(&blind, &fx.db, None, Some(&salt)).unwrap();
      assert_eq!(
        blind_run.line(),
        mounted.line(),
        "the same library either way, and only `unnamed` says which of \
         these two rebuilds had the sources mounted"
      );
      let after = Manifest::open(&fx.db).unwrap();
      assert_eq!(statuses(&after), rows, "{form:?}");
      let blind_keys = keys_of(&after);
      assert_eq!(
        blind_run.unnamed,
        pending(&blind_keys),
        "{form:?}: the report counts the rows actually written, and says \
         which of them needed a placeholder"
      );
      checked(&blind_keys, false, "unmounted");
      // And the floor's reason attaches with nothing mounted either, because it
      // comes out of the file the row was read from rather than out of anything
      // that had to be looked up by a key.
      assert_eq!(reasons_of(&after).len(), 1, "{form:?}");
      drop(after);

      // The share comes back. Every placeholder becomes a path again — a rename,
      // paid for by one read and no model call — and no photo is re-encoded or
      // retired on the way.
      let again = ask_and_keep(&cfg, &fx.db).unwrap();
      assert_eq!(again.errors, 0, "{form:?}");
      assert_eq!(
        again.gone, 0,
        "a placeholder is not a deleted photo"
      );
      assert_eq!(again.placed, 0, "{form:?}: nothing was re-encoded");
      assert_eq!(
        again.renamed,
        pending(&blind_keys),
        "{form:?}: every row left keyed by a placeholder is named again — \
         a `dir=` digest by the mounted tree, a `#sha=` key by its content \
         hash, and neither needed a model to do it"
      );
      let after = Manifest::open(&fx.db).unwrap();
      assert_eq!(
        pending(&keys_of(&after)),
        0,
        "{form:?}: every row names its source again"
      );
      assert_eq!(statuses(&after), rows, "{form:?}");
    }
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
    ask_and_keep(&cfg, &fx.db).unwrap();
    let salt =
      Manifest::open(&fx.db).unwrap().library().unwrap().salt;
    lose(&fx.db);
    run(&cfg, &fx.db, None, Some(&salt)).unwrap();

    let after = ask_and_keep(&cfg, &fx.db).unwrap();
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
  /// This is the half of v3 step 6 that has to work on a restore from a backup on a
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
    ask_and_keep(&cfg, &fx.db).unwrap();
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
    let again = ask_and_keep(&cfg, &fx.db).unwrap();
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
    ask_and_keep(&cfg, &fx.db).unwrap();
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
    ask_and_keep(&cfg, &fx.db).unwrap();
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

  /// A library copied somewhere else is rebuilt from *that* copy — folders and all —
  /// under the folder names `[paths]` gives them.
  ///
  /// `--from` is the flag for a restored backup or a drive mounted somewhere else, and
  /// the shape of a library is the names in `[paths]` joined to the new root rather
  /// than the literals `final` and `exclude`. So the test renames the keeper folder in
  /// the copy and says so in config: a `--from` that read the configured folders, or
  /// that looked for a folder called `final`, reports an empty library with total
  /// confidence, which is the one outcome this step refuses everywhere else.
  #[test]
  fn rebuilding_from_a_folder_reads_that_folder_and_no_other() {
    let fx = Fixture::new("from");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("a-copy.jpg"))
      .unwrap();
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    ask_and_keep(&cfg, &fx.db).unwrap();
    let salt =
      Manifest::open(&fx.db).unwrap().library().unwrap().salt;

    let lib = fx.exclude.parent().unwrap().to_path_buf();
    let backup = lib.parent().unwrap().join("backup");
    copy_dir(&lib, &backup);
    std::fs::rename(backup.join("final"), backup.join("keepers"))
      .unwrap();
    let cfg = Config {
      paths: Paths {
        final_dir: Some(lib.join("keepers")),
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

    let root = canonical(&backup);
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
    ask_and_keep(&cfg, &fx.db).unwrap();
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
