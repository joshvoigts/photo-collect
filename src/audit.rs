//! What the folders say.
//!
//! Two reads at two costs: [`audit`] stats every claimed output file to find the
//! gestures a person made with a file manager, and [`verify`] opens each JPEG and
//! asks the packet inside where it came from — a price only `check` pays. Neither
//! writes anything; `pipeline::ingest` applies what the first returns.
//!
//! [`decision_in`] is the folders' meaning spelled once, for this module and for
//! [`crate::rebuild`], which reads it with no row in hand:
//! [docs/internals.md](../docs/internals.md#audit).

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
///
/// Two gestures, and nothing in between: a photo is in the library or it is out,
/// which is the whole set of things a file manager can be asked to say.
fn gesture(folder: Folder) -> MoveKind {
  match folder {
    Folder::Final => MoveKind::Accept,
    Folder::Exclude => MoveKind::Exclude,
  }
}

/// What the folder a photo is standing in says its `decision` is, given what the
/// last answer about the photo called it.
///
/// `last` is whatever the caller has in place of a decision: the audit reads the
/// row's `decision` column, a rebuild classifies the `answers` in the JPEG's packet.
/// Neither is what the folder says now — the folder is the record, and this is the
/// rule that turns it back into a word for the database.
///
/// Both readers get the same answer to the same question, which is what let the
/// parameter that used to say *which* of them was asking go away. The queue was the
/// only place they parted: a `review` standing in `review/` meant "where the model
/// left it" to a rebuild and "a look that is owed" to an audit, and the bug that
/// difference hid is on record in the retired plan — re-deriving a decision from a
/// folder re-opened a photo that had never moved, and every ordinary run re-asked
/// the whole pile.
pub fn decision_in(
  folder: Folder,
  last: Option<&str>,
) -> Option<String> {
  let word = |decision: Decision| Some(decision.as_str().to_string());
  match folder {
    // In `final/` is somebody's yes, whatever the model said about it.
    Folder::Final => word(Decision::Keep),
    // Out of the library — and the last answer is kept verbatim here, because a
    // model's exclusion and a person's veto are one folder and two facts, and
    // `decision` is the only thing that tells them apart. For an audit that also
    // means a hand move never rewrites who decided: `decision` keeps saying
    // `exclude` for the model and `keep` for you.
    Folder::Exclude => last.map(str::to_string),
  }
}

/// The gesture a folder move amounts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
  /// Now in `final/`: accepted.
  Accept,
  /// Now in `exclude/`: out of the library, for good.
  Exclude,
}

impl MoveKind {
  pub fn verb(self) -> &'static str {
    match self {
      MoveKind::Accept => "accept",
      MoveKind::Exclude => "exclude",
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
  /// Rows that claim a folder and whose JPEG is standing in neither; the next
  /// ingest re-creates them. Both folders are included because both are records:
  /// a missing exclusion is a missing target, not a folder somebody emptied.
  pub missing: Vec<String>,
  /// Files in the output folders with no row behind them.
  pub orphans: Vec<PathBuf>,
  /// A failed run's photo whose JPEG is still standing in a folder: the source path,
  /// and the folder it is standing in.
  ///
  /// `mark_error` records the failure and moves nothing else, so a `--re-ask` that
  /// could not reach the model leaves the JPEG a successful run placed years ago
  /// sitting in `final/` under a row that calls the photo unfinished. Nothing merges
  /// those and nothing should: a run that failed to ask must not re-decide the photo,
  /// and the failure has to stay a to-do item. But `ls` says keeper, the row says
  /// failure, and `check` — the command whose whole job is where those two disagree —
  /// reporting *nothing* would be reporting an agreement it never looked for.
  ///
  /// `error` is the only status that can reach this, and `gone` is deliberately not
  /// in it: a retired row's JPEG is a keeper whose source walked off the share, which
  /// is a pair that adds up, and reading it as a finding would print one line per
  /// photo on an unmounted drive.
  pub unfiled: Vec<(String, Folder)>,
}

impl Audit {
  pub fn is_empty(&self) -> bool {
    self.moves.is_empty()
      && self.missing.is_empty()
      && self.orphans.is_empty()
      && self.unfiled.is_empty()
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
/// `none` mode says nothing about where it came from, and a row whose `format` this
/// build cannot read has a packet full of hashes and no hashes on the row to compare
/// them with. Reading an absent column as a contradiction is how `check` ends up
/// reporting ten thousand keepers as swapped out from under their rows, which is the
/// one finding this command must never manufacture: it is what teaches an operator to
/// ignore the audit.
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
    // Every claimed name counts as known, whatever the row's status: a failed
    // rerun keeps the output path an earlier success left, and that file is
    // accounted for even though the row no longer claims a folder.
    known.insert(name.clone());
    let Some((folder, path)) = dirs.locate(&name) else {
      // Only a row that names a folder can be missing the file it names.
      if Folder::of_status(r.status).is_some() {
        // Both folders are records, so a row that claims one and has no file in
        // either is owed a target — an exclusion as much as a keeper.
        audit.missing.push(r.src_path.clone());
      }
      continue;
    };
    // Only a folder's row has a folder-decided state, so only one can be out of step
    // with where its file is standing.
    if Folder::of_status(r.status).is_none() {
      // A failed rerun keeps both the JPEG an earlier success placed and the row's
      // claim to it, so the file sits in a folder its row no longer names. Said out
      // loud, and settled by nothing here: see [`Audit::unfiled`].
      if r.status == Status::Error {
        audit.unfiled.push((r.src_path.clone(), folder));
      }
      continue;
    }
    let out_path = path.to_string_lossy().into_owned();
    let status = folder.status();
    // A folder says something the manifest does not already know only when the
    // file is not where the row says it is. Comparing the *derived* decision as
    // well — the rule this used to settle on — re-opens a photo that never moved:
    // a decision the folder would re-derive differently is a `move`, the move
    // rewrites the row, and an overwritten decision is a record of a gesture
    // nobody made. It cost the whole review pile a model call every run, until
    // there was no pile left to re-ask. What a folder can say is where the file
    // is.
    let moved = status != r.status
      || r.out_path.as_deref() != Some(out_path.as_str());
    if moved {
      audit.moves.push(Move {
        src_path: r.src_path,
        out_path,
        kind: gesture(folder),
        status,
        decision: decision_in(folder, r.decision.as_deref()),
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
    .filter(|r| Folder::of_status(r.status).is_some())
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

  /// The whole of what a folder says about a `decision`, once, for both readers.
  ///
  /// The function used to take a parameter naming *which* of them was asking, and
  /// the queue was the only place their answers parted: a `review` standing in
  /// `review/` was the model's own banding to a rebuild and a look still owed to
  /// an audit. With the folder gone there is one answer to one question, and this
  /// is it.
  #[test]
  fn a_folder_says_the_same_thing_to_both_readers() {
    // The three words the column can hold: `keep`, `exclude`, and nothing for a
    // photo the size floor excluded without ever asking.
    let words = [Some("keep"), Some("exclude"), None];

    // In `final/` is somebody's yes, whoever said so last.
    for last in words {
      assert_eq!(
        decision_in(Folder::Final, last).as_deref(),
        Some("keep"),
        "final/, last = {last:?}"
      );
    }

    // `exclude/` keeps whatever word was already there rather than deriving one:
    // a model's `exclude` and a hand's `keep` are one folder and two facts, and
    // `decision` is the only column that tells them apart.
    for last in words {
      assert_eq!(
        decision_in(Folder::Exclude, last),
        last.map(str::to_string),
        "exclude/, last = {last:?}"
      );
    }
  }
}
