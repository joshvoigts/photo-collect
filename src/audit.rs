//! What the folders say.
//!
//! This module takes the four [`Dirs`] and the manifest's rows, reads the JPEGs'
//! packets, and returns findings. **It never writes.** `pipeline::ingest` applies
//! what [`audit`] returns; `photo-collect check` is this same read with the applying
//! left out, which is why the two live here together rather than a hundred lines
//! apart in a file named for the run.
//!
//! Two questions get answered here, at two costs:
//!
//! - [`audit`] stats every claimed output file to find the gestures a person makes
//!   with a file manager — a keeper dragged into `final/`, an exclusion dragged out
//!   of `exclude/`. Cheap enough for the front of every run, because it is one
//!   `stat` per row.
//! - [`verify`] opens each one and asks the packet inside where it came from. Only
//!   `check` pays for that; see [`Origins`] for what it costs and why a run may not.
//!
//! **The folders' meaning lives in this file once.** What a photo's folder says
//! its `decision` is — the part with a second reading, and the part that drifted —
//! is one function, [`decision_in`], and its two callers: the audit, which also
//! has the row, and [`crate::rebuild`], which has nothing but the file. They differ
//! only in the [`Evidence`] they hand it. That difference used to be spelled twice,
//! in two matches three modules apart, and the gap between them was a bug:
//! re-deriving a decision from a folder re-opens a photo that never moved, which
//! re-asks a whole review pile on every ordinary run. What a folder plainly *is* —
//! the row state behind it — has no second reading, and sits on [`Folder`] itself.

use crate::config::Config;
use crate::decide::Decision;
use crate::dirs::{Dirs, Folder};
use crate::manifest::{Manifest, Record, Status, UnreadableRow};
use crate::provenance::{self, Identity, Reading};
use anyhow::{anyhow, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// What moving a file into this folder amounts to — the gesture a person made with
/// a file manager, as this module reports it. The row state behind the folder is a
/// mechanical fact about the folder and lives there ([`Folder::status`]); this one
/// only exists because somebody moved something.
fn gesture(folder: Folder) -> MoveKind {
  match folder {
    Folder::Final => MoveKind::Accept,
    Folder::Review => MoveKind::Reopen,
    Folder::Exclude => MoveKind::Exclude,
  }
}

/// What the caller of [`decision_in`] has established, which is the only thing
/// that makes the two readings of one folder differ.
///
/// The variants are named for the finding, not for the caller, because the
/// finding is what the rule turns on: the second half of [`Evidence::Moved`]'s
/// description is a precondition, and the one bug this function exists to keep
/// from coming back is a caller asserting it without having checked it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
  /// There is a row, **and the file is not where that row said it was** — which
  /// is the only question [`decision_in`] is asked here. [`audit`] reaches this
  /// from inside `if moved`; anywhere else it re-opens a photo that never moved.
  Moved,
  /// There is no row — that is why it is rebuilding — so the folder is the whole
  /// of the evidence and nothing contradicts it.
  NoRow,
}

/// What the folder a photo is standing in says its `decision` is, given what the
/// last answer about the photo called it.
///
/// `last` is whatever the caller has in place of a decision: the audit reads the
/// row's `decision` column, a rebuild classifies the `answers` in the JPEG's packet.
/// Neither is what the folder says now — the folder is the record, and this is the
/// rule that turns it back into a word for the database.
///
/// The two callers agree on everything except a photo whose last answer was already
/// `review`, which is exactly where the evidence differs. To a rebuild the queue is
/// where the model left it and nothing contradicts that; to an audit this function
/// is only being called because the file is somewhere the row did not say it was,
/// so a `review` that came back from somewhere else is a look that is owed again —
/// and blanking it is what makes the next run ask.
pub fn decision_in(
  folder: Folder,
  last: Option<&str>,
  evidence: Evidence,
) -> Option<String> {
  let word = |decision: Decision| Some(decision.as_str().to_string());
  match folder {
    // In `final/` is somebody's yes, whatever the model said about it.
    Folder::Final => word(Decision::Keep),
    // Out of the library — and the last answer is kept verbatim here, because a
    // model's exclusion and a person's veto are one folder and two facts, and
    // `decision` is the only thing that tells them apart. For an audit that also
    // means a hand move never rewrites who decided: `decision` keeps saying
    // `exclude` for the model and anything else for you.
    Folder::Exclude => last.map(str::to_string),
    Folder::Review => {
      // A keeper dragged back here means "look again", so the row's opinion
      // becomes the queue's. Anything else is a call someone now doubts, so it
      // goes back to undecided and the next run asks the model again — which is
      // the whole point of dragging it out of `exclude/`.
      let doubted = last == Some(Decision::Keep.as_str());
      // …except to a reader with no row to doubt it: see [`Evidence`].
      let queued = evidence == Evidence::NoRow
        && last == Some(Decision::Review.as_str());
      if doubted || queued {
        word(Decision::Review)
      } else {
        None
      }
    }
  }
}

/// The gesture a folder move amounts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
  /// Now in `final/`: accepted.
  Accept,
  /// Now in `exclude/`: out of the library, for good.
  Exclude,
  /// Now in `review/`: back to the human.
  Reopen,
}

impl MoveKind {
  pub fn verb(self) -> &'static str {
    match self {
      MoveKind::Accept => "accept",
      MoveKind::Exclude => "exclude",
      MoveKind::Reopen => "reopen",
    }
  }
}

/// A row that disagrees with the folder its file turned up in. Applying it
/// writes the folder's meaning into the manifest; the probabilities are left
/// alone so the disagreement stays visible.
#[derive(Debug)]
pub struct Move {
  pub src_path: String,
  pub out_path: String,
  pub kind: MoveKind,
  pub(crate) status: Status,
  pub(crate) decision: Option<String>,
}

impl Move {
  pub(crate) fn apply_to(&self, r: &mut Record) {
    r.status = self.status;
    r.decision = self.decision.clone();
    r.out_path = Some(self.out_path.clone());
  }
}

/// What the folders say that the manifest does not.
#[derive(Debug, Default)]
pub struct Audit {
  pub moves: Vec<Move>,
  /// Placed rows whose JPEG is in no folder; the next ingest re-creates them.
  pub missing: Vec<String>,
  /// Files in the output folders with no row behind them.
  pub orphans: Vec<PathBuf>,
}

impl Audit {
  pub fn is_empty(&self) -> bool {
    self.moves.is_empty()
      && self.missing.is_empty()
      && self.orphans.is_empty()
  }

  pub fn count(&self, kind: MoveKind) -> usize {
    self.moves.iter().filter(|m| m.kind == kind).count()
  }
}

/// A row whose JPEG is a different photo than the row says it is.
///
/// The filename is not nothing — it carries the capture second and 32 bits of the
/// perceptual hash, so a hand-swapped file has to be a photo that still hashes
/// close enough to deserve the name it was given. The packet says what the name
/// cannot, which is *where the file came from*: the same `sha=`, the same
/// `phash=`, the same source identity as the row claims. That is the difference
/// between "this JPEG is where its name says it belongs" and "this JPEG came from
/// the photo that row says it came from".
#[derive(Debug)]
pub struct Swap {
  pub out_path: PathBuf,
  /// The row under dispute. Rows are keyed by source path, which is exactly the
  /// thing the file and the row disagree about.
  pub src_path: String,
  /// Every field that disagreed, not just the first: a photo swapped in to cover
  /// something is missing on all three at once, and naming them all is what says
  /// so.
  pub fields: Vec<Field>,
}

/// One claim a stamped file and the row claiming it can make about the same
/// source, and disagree on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
  /// `sha=`: these bytes are not the bytes the row hashed.
  Sha,
  /// `phash=`: this is not the picture the row hashed.
  Phash,
  /// `src=`, or `dir=` and `name=`: the file says it came from somewhere else.
  Source,
}

impl Field {
  pub fn as_str(self) -> &'static str {
    match self {
      Field::Sha => "sha",
      Field::Phash => "phash",
      Field::Source => "source",
    }
  }
}

/// What reading every claimed output file said about the rows that claim them.
///
/// Only `check` pays for this. It is one 64 KiB read per keeper — 120 MB over
/// thirty thousand, and no decode — which an audit is allowed to spend and an
/// ingest is not: a run that opened every keeper on its way to deciding that
/// nothing had changed would trade the cheap `(path, size, mtime)` skip for the
/// scan that skip exists to avoid. A file is read in order to be written, or by
/// the command whose whole job is asking files what they say.
#[derive(Debug, Default)]
pub struct Origins {
  /// Rows whose file disagrees about where it came from.
  pub swaps: Vec<Swap>,
  /// Rows whose file holds no packet at all, so nothing in it vouches for it:
  /// output from a build that wrote none, or somebody's photo renamed into one of
  /// our folders.
  pub unstamped: Vec<PathBuf>,
  /// Reads that said nothing, with what the parser said about them. Counted here
  /// and never among the unstamped, because a share that blinked is not a folder
  /// full of unprovenanced photos — and the day those two answers mean the same
  /// thing is the day a sweep writes an empty record over a whole library.
  pub unreadable: Vec<Unreadable>,
  /// Files whose packet agreed with the row claiming them: the number that says
  /// the sweep looked at all of them rather than skipping past.
  pub agreed: usize,
}

/// A claimed output file that could not be read, and why.
#[derive(Debug)]
pub struct Unreadable {
  pub out_path: PathBuf,
  pub why: String,
}

impl Origins {
  fn is_empty(&self) -> bool {
    self.swaps.is_empty()
      && self.unstamped.is_empty()
      && self.unreadable.is_empty()
  }

  /// Ask one file where it came from and record what it said.
  fn ask(&mut self, row: &Record, salt: &str) {
    let Some(out) = row.out_path.as_deref() else {
      return;
    };
    let out_path = Path::new(out);
    match provenance::read_provenance(out_path) {
      Reading::Provenanced(prov) => {
        let fields = disagrees(&prov, row, salt);
        if fields.is_empty() {
          self.agreed += 1;
        } else {
          self.swaps.push(Swap {
            out_path: out_path.to_path_buf(),
            src_path: row.src_path.clone(),
            fields,
          });
        }
      }
      Reading::Absent => {
        self.unstamped.push(out_path.to_path_buf());
      }
      Reading::Unreadable(why) => {
        self.unreadable.push(Unreadable {
          out_path: out_path.to_path_buf(),
          why: format!("{why:#}"),
        });
      }
    }
  }

  fn absorb(&mut self, other: Origins) {
    self.swaps.extend(other.swaps);
    self.unstamped.extend(other.unstamped);
    self.unreadable.extend(other.unreadable);
    self.agreed += other.agreed;
  }

  /// Put the findings in path order.
  ///
  /// The sweep pulls rows off one cursor, and `Manifest::outputs` has no
  /// `ORDER BY` to be stable against, so what the threads hand back is ordered by
  /// timing. Sorting here is what makes two runs over an unchanged library print
  /// the same thing — and a finding list nobody can diff against last run's is a
  /// list nobody reads twice.
  fn settle(&mut self) {
    self.swaps.sort_by(|a, b| a.out_path.cmp(&b.out_path));
    self.unstamped.sort();
    self.unreadable.sort_by(|a, b| a.out_path.cmp(&b.out_path));
  }
}

/// Which of a file's claims about its source the row does not agree with.
///
/// A disagreement needs two claims, so a field present on one side only is never
/// one: an undersized photo carries no `phash` on either side, a file written in
/// `none` mode says nothing about where it came from, and — the case that decides
/// this — the row `mark_error` writes for a photo that has never been placed
/// records the failure and no hashes at all, while the JPEG it leaves in
/// `errors/` is stamped with both on purpose, so a failed run's photos stay
/// recognisable without a source tree. Reading the missing column as a
/// contradiction would report every photo a down model server touched as a keeper
/// swapped out from under its row, which is the one finding `check` must never
/// manufacture: it is what teaches an operator to ignore the audit.
fn disagrees(
  prov: &provenance::Provenance,
  row: &Record,
  salt: &str,
) -> Vec<Field> {
  let mut fields = Vec::new();
  // Both spellings come out of the same `hex` helper, so this is a string
  // comparison — between two claims, or nothing at all.
  for (field, in_row, in_file) in [
    (Field::Sha, row.sha256.as_deref(), prov.sha256.as_deref()),
    (Field::Phash, row.phash.as_deref(), prov.phash.as_deref()),
  ] {
    let against = match (in_row, in_file) {
      (Some(in_row), Some(in_file)) => !same_hex(in_row, in_file),
      _ => false,
    };
    if against {
      fields.push(field);
    }
  }
  // Which form a file is written in is told by the keys inside it and never by
  // config, so the row is rendered into *the file's* form rather than the file
  // being read as though it agreed with whatever `[output].identity` says today.
  // The one function that knows how each form is spelled is what renders it,
  // which is also what makes a `dir=` that no longer resolves — a lost salt, a
  // remounted share — show up here as the disagreement that it is.
  //
  // A row keyed by a `provenance::pending` placeholder is exempt, and it is the
  // same exemption one level up: such a row is a keeper `rebuild` found with no
  // source tree mounted, and it says so in its own key. Rendering a placeholder
  // through `dir=` would report every one of them as a swapped file, which is the
  // noise that teaches an operator to skip the audit — and the placeholder is not
  // wrong, it is waiting for the run that has the share mounted.
  if provenance::is_pending(&row.src_path) {
    return fields;
  }
  let form = prov.identity.form();
  if let Some(form) = form {
    let claim = form.identity(salt, Path::new(&row.src_path));
    if !same_identity(&prov.identity, &claim) {
      fields.push(Field::Source);
    }
  }
  fields
}

/// A hex field in a packet against the one the row holds — `sha=`, `phash=`, or
/// the `dir=` digest, all of them lowercase out of the same `hex` helper. The
/// tolerance is for the packet somebody re-wrote with another tool.
fn same_hex(in_row: &str, in_file: &str) -> bool {
  in_row.eq_ignore_ascii_case(in_file)
}

/// The same question about the source, which is a path in `plain` and a digest
/// plus a basename in `name`.
///
/// `dir=` gets the hex tolerance and `name=` does not: the digest is hex in the
/// same blob as the two hashes, so a packet another tool re-wrote changed every
/// digit in it or none, while a basename's case means something on the filesystem
/// the row is naming. Two different variants never agree — the row could not be
/// rendered into the form the file is in, which is a disagreement worth saying.
fn same_identity(in_file: &Identity, in_row: &Identity) -> bool {
  match (in_file, in_row) {
    (
      Identity::Name { dir, name },
      Identity::Name {
        dir: dir_row,
        name: name_row,
      },
    ) => same_hex(dir_row, dir) && name == name_row,
    (Identity::Plain(path), Identity::Plain(path_row)) => {
      path == path_row
    }
    _ => false,
  }
}

/// Everything `photo-collect check` prints: what the folders say the manifest
/// should say, what the files themselves say about the rows pointing at them, and
/// which rows this build cannot read at all.
#[derive(Debug, Default)]
pub struct Report {
  pub audit: Audit,
  pub origins: Origins,
  /// Rows whose `status` column names no state, and so appear in none of the
  /// other findings: nothing can say what such a row means, least of all an
  /// audit that reads statuses.
  pub unreadable_rows: Vec<UnreadableRow>,
}

impl Report {
  pub fn is_empty(&self) -> bool {
    self.audit.is_empty()
      && self.origins.is_empty()
      && self.unreadable_rows.is_empty()
  }
}

/// Compare the manifest with the folders and say where they disagree. Reads
/// only: `check` reports this, `run` applies it before deciding what to do.
pub(crate) fn audit(
  dirs: &Dirs,
  manifest: &Manifest,
) -> Result<Audit> {
  let mut audit = Audit::default();
  let mut known: HashSet<String> = HashSet::new();
  for r in manifest.outputs()? {
    let Some(name) = r
      .out_path
      .as_deref()
      .and_then(|p| Path::new(p).file_name())
      .map(|n| n.to_string_lossy().into_owned())
    else {
      continue;
    };
    // Every claimed name counts as known, whatever the row's status, so a
    // row that points at `errors/` does not report its own file as stray.
    known.insert(name.clone());
    // Only placed and excluded rows have a folder-decided state. An error
    // row's copy is wherever the failure left it, which is already right.
    if !matches!(r.status, Status::Placed | Status::Excluded) {
      continue;
    }
    let Some((folder, path)) = dirs.locate(&name) else {
      if r.status == Status::Placed {
        audit.missing.push(r.src_path.clone());
      }
      continue;
    };
    let out_path = path.to_string_lossy().into_owned();
    let status = folder.status();
    // A folder says something the manifest does not already know only when the
    // file is not where the row says it is. Comparing the *derived* decision as
    // well — the rule this used to settle on — re-opens a photo that never
    // moved: a photo the model banded holds `review`, which this arm re-derives
    // as nothing, so every ordinary run records a `reopen`, the move blanks the
    // decision, an undecided placed row is unfinished work (`cause`), and the
    // whole review pile is re-asked forever — and reported to `check` as a
    // gesture nobody made. What a folder can say is where the file is.
    let moved = status != r.status
      || r.out_path.as_deref() != Some(out_path.as_str());
    if moved {
      audit.moves.push(Move {
        src_path: r.src_path,
        out_path,
        kind: gesture(folder),
        status,
        decision: decision_in(
          folder,
          r.decision.as_deref(),
          Evidence::Moved,
        ),
      });
    }
  }

  for dir in dirs.present() {
    let Ok(entries) = std::fs::read_dir(dir) else {
      continue;
    };
    for path in entries.flatten().map(|e| e.path()) {
      if !path.extension().is_some_and(|e| e == "jpg") {
        continue;
      }
      let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
      if !known.contains(&name) {
        audit.orphans.push(path);
      }
    }
  }
  audit.orphans.sort();
  Ok(audit)
}

/// Read every claimed output file and ask it where it came from.
///
/// A `check`-only pass: see [`Origins`] for what it costs and why `ingest` does
/// not spend it. Only rows that claim a file that is actually there are asked —
/// one whose file is gone is `audit.missing` already, and a `gone` row's JPEG, if
/// it survived the source, is a keeper no live row is standing behind rather than
/// a claim that can be wrong.
fn verify(
  manifest: &Manifest,
  salt: &str,
  workers: usize,
) -> Result<Origins> {
  let rows: Vec<Record> = manifest
    .outputs()?
    .into_iter()
    .filter(|r| r.status.claims_file())
    .filter(|r| {
      r.out_path.as_deref().is_some_and(|p| Path::new(p).exists())
    })
    .collect();
  // Scoped threads pulling from one cursor: the reads are independent and
  // dominated by how fast the share answers, which is the same reason `run` hands
  // its workers a queue rather than a slice each — a static split lets one stalled
  // file hold up the thread that was handed it, and over SMB the tail is not
  // uniform. No lock is involved: the cursor is an atomic, and each thread keeps
  // its own findings until they are merged and sorted at the end. Both shared
  // values are borrowed out here so the `move` closures copy a reference rather
  // than try to take the row list with them.
  let rows: &[Record] = &rows;
  let cursor = AtomicUsize::new(0);
  let next = &cursor;
  std::thread::scope(|scope| {
    let pool: Vec<_> = (0..workers.max(1).min(rows.len().max(1)))
      .map(|_| {
        scope.spawn(move || {
          let mut asked = Origins::default();
          while let Some(row) =
            rows.get(next.fetch_add(1, Ordering::Relaxed))
          {
            asked.ask(row, salt);
          }
          asked
        })
      })
      .collect();
    let mut asked = Origins::default();
    for handle in pool {
      asked.absorb(
        handle
          .join()
          .map_err(|_| anyhow!("provenance reader panicked"))?,
      );
    }
    asked.settle();
    Ok(asked)
  })
}

/// Report only: what `photo-collect check` prints.
pub fn check(cfg: &Config, state_path: &Path) -> Result<Report> {
  let dirs = Dirs::resolve(cfg)?;
  let manifest = Manifest::open(state_path)?;
  // The salt is half of every `dir=` digest, so it is half of every identity
  // comparison: without it a `name`-mode file has nothing to be checked against.
  let salt = manifest.library()?.salt;
  Ok(Report {
    audit: audit(&dirs, &manifest)?,
    origins: verify(&manifest, &salt, cfg.worker_count())?,
    unreadable_rows: manifest.unreadable_rows()?,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The whole of what a folder says about a `decision`, and the one row where
  /// the two readers part company.
  ///
  /// `final/` and `exclude/` mean the same thing to both of them. `review/` does
  /// not: a `review` already standing in the queue is the model's own banding to
  /// a rebuild — inventing an undecided row there is how a recovery edits the
  /// decision it was sent to preserve — and a look still owed to an audit, which
  /// is only ever asked about a file that left the folder its row named.
  #[test]
  fn a_folder_says_the_same_thing_to_both_readers_but_once() {
    let answers = [Some("keep"), Some("exclude"), None];
    let both = [Evidence::Moved, Evidence::NoRow];

    // In `final/` is somebody's yes, whoever said so last.
    for last in answers {
      for evidence in both {
        assert_eq!(
          decision_in(Folder::Final, last, evidence).as_deref(),
          Some("keep"),
          "final/, last = {last:?}, read by {evidence:?}"
        );
      }
    }

    // `exclude/` keeps whatever word was already on the row: a model's
    // `exclude` and a hand's `by hand` are one folder and two facts, and
    // `decision` is the only column that tells them apart.
    let words =
      [Some("exclude"), Some("keep"), Some("by hand"), None];
    for last in words {
      for evidence in both {
        assert_eq!(
          decision_in(Folder::Exclude, last, evidence),
          last.map(str::to_string),
          "exclude/, last = {last:?}, read by {evidence:?}"
        );
      }
    }

    // `review/`: a keeper dragged back is a decision doubted, and an exclusion
    // dragged back is one withdrawn. Both readers agree on both.
    for (last, want) in
      [(Some("keep"), Some("review")), (Some("exclude"), None)]
    {
      for evidence in both {
        assert_eq!(
          decision_in(Folder::Review, last, evidence).as_deref(),
          want,
          "review/, last = {last:?}, read by {evidence:?}"
        );
      }
    }

    // …and the divergence, asserted rather than described.
    assert_eq!(
      decision_in(Folder::Review, Some("review"), Evidence::NoRow)
        .as_deref(),
      Some("review"),
      "a rebuild has no row that was left, so the banding stands"
    );
    assert_eq!(
      decision_in(Folder::Review, Some("review"), Evidence::Moved),
      None,
      "an audit is only asked because the file moved, so the queue \
       is owed another look"
    );
    // A word that is nobody's decision is undecided in the queue to both — and
    // kept exactly as written in `exclude/`, above.
    for evidence in both {
      assert_eq!(
        decision_in(Folder::Review, Some("by hand"), evidence),
        None
      );
    }
  }
}
