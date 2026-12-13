use crate::cluster;
use crate::config::{Config, NearPolicy};
use crate::decide::{self, Answers, Criteria, Decision};
use crate::decode;
use crate::decode::Format;
use crate::describe;
use crate::export;
use crate::manifest::{
  HashIndex, Manifest, Record, Status, UnreadableRow,
};
use crate::model::{Http, Judge, Prompt, Writer};
use crate::naming;
use crate::occasion;
use crate::phash;
use crate::provenance::{self, Identity, Reading};
use crate::rebuild;
use crate::walk::{self, Found};
use anyhow::{anyhow, bail, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy)]
pub struct Options {
  pub retry_errors: bool,
  pub dry_run: bool,
  /// Never ask a model about anything: `--no-decide`.
  ///
  /// Read in one place — [`run`], which turns it and `[model].url` into the
  /// judge a run has or does not have — so that nothing downstream has to agree
  /// with it. `[model].url` being unset and this being set are the same fact
  /// stated twice, and the last time they disagreed inside one run was the bug
  /// that made `--re-ask --no-decide` a refused pair.
  pub no_decide: bool,
  /// Ask the model about photos that were already placed, and overwrite what it
  /// said. The probabilities are the whole record of why a photo is in the
  /// library, so this is how a changed question set, or a retuned threshold, is
  /// applied to a library that was ingested under the old one.
  pub re_ask: bool,
  /// Whether to write alt text over the keepers after placement.
  pub captions: Captions,
  /// Build the dedup index by reading the output folders instead of the manifest.
  ///
  /// The manifest is a cache, and this is the switch for the week you have reason to
  /// doubt it: every entry then comes from a JPEG's own packet rather than from a row
  /// somebody or some bug has written. It changes only the *index* — the rows are
  /// still read and written as usual, because they hold the decisions and the captions
  /// and there is no cheaper place for them.
  pub from_files: bool,
}

/// Which keepers a run describes, if any.
///
/// One field rather than a `--describe` bool and a `--re-describe` bool, because
/// the second only means "the first, without the `never asked yet` filter": as two
/// flags they would have four combinations and three of them are the same thing,
/// and the fourth — `--re-describe` alone — would read as a mistake rather than as
/// the backfill it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Captions {
  /// The default: this run writes no captions.
  Off,
  /// Keepers whose `photos.alt` is NULL. The column is its own resume marker, so
  /// this is both the overnight pass and the one that continues it.
  Missing,
  /// Every keeper: `--re-describe`, which is how a changed prompt reaches a
  /// library captioned under the old one.
  All,
}

#[derive(Debug, Default)]
pub struct Summary {
  pub scanned: usize,
  pub todo: usize,
  pub gone: usize,
  /// Source roots this run did not fully scan: missing ones, and ones the
  /// walk found no photos under. Their rows are left alone.
  pub skipped_roots: usize,
  pub placed: usize,
  pub dup_exact: usize,
  pub dup_near: usize,
  pub keep: usize,
  pub review: usize,
  pub exclude: usize,
  /// Photos excluded by the size floor, before the model was asked.
  pub too_small: usize,
  pub errors: usize,
  /// Failures that left a JPEG behind in the errors folder.
  pub error_jpegs: usize,
  /// Rows the cascade moved to a new path: the same photo, renamed parent,
  /// restored copy. A rename asks the model nothing and, for a row that already has
  /// its JPEG, encodes nothing either. A row that was still owed a photo keeps that
  /// debt and this run pays it, so a rename can show up under `placed` as well — and
  /// a run that only moved rows shows `renamed` with no `placed` at all.
  pub renamed: usize,
  /// Rows whose `(size, mtime)` was refreshed because the content hash said these
  /// are the bytes the row already had. What a touched tree costs instead of a
  /// re-ingest, which is the number that says rule 1 and rule 2 did their job.
  pub retouched: usize,
  /// Keepers whose packet was rewritten to name the path their source moved to.
  /// The only files the cascade writes, and the only thing a rename costs a library
  /// that has already been stamped: one full read and one full write each, which is
  /// why a renamed share is worth knowing about even when nothing was re-encoded.
  pub restamped: usize,
}

/// The tail an ingest's summary line grows when the cascade moved rows: printed
/// only when it did, because a line that prints on every run is a line that stops
/// being read, and because `renamed 0` next to `gone 0` would read like two things
/// that nearly happened rather than one that did not need to.
///
/// `re-stamped` rides along only when packets were rewritten, which is the run where
/// the library's files changed as well as its rows — the one an operator comparing a
/// backup against last night's would otherwise have no way to account for.
pub fn cascade_note(
  renamed: usize,
  retouched: usize,
  restamped: usize,
) -> String {
  let mut parts: Vec<String> = Vec::new();
  for (count, word) in [
    (renamed, "renamed"),
    (retouched, "re-keyed"),
    (restamped, "re-stamped"),
  ] {
    if count > 0 {
      parts.push(format!("{count} {word}"));
    }
  }
  parts.join(" · ")
}

/// The tail a run's summary line gets when it could not scan every root. Empty
/// when it could, so a normal run does not grow a zero.
pub fn skipped_note(skipped_roots: usize) -> String {
  if skipped_roots == 0 {
    String::new()
  } else {
    format!(" · sources skipped {skipped_roots}")
  }
}

#[derive(Default)]
struct Counters {
  placed: AtomicUsize,
  dup_exact: AtomicUsize,
  dup_near: AtomicUsize,
  keep: AtomicUsize,
  review: AtomicUsize,
  exclude: AtomicUsize,
  too_small: AtomicUsize,
  errors: AtomicUsize,
  error_jpegs: AtomicUsize,
  /// Rows the cascade moved to a new source path.
  renamed: AtomicUsize,
  /// Rows whose cache key was refreshed and nothing else happened.
  touched: AtomicUsize,
  /// Keepers whose packet was rewritten to name a source that moved.
  restamped: AtomicUsize,
}

/// A failed attempt. `kept` is set when the photo was already converted: its
/// JPEG goes to the errors folder so a human can look at what the server choked
/// on, and the manifest row points at it so the next good attempt clears it.
///
/// The row that follows says only the failure. The stamped copy in `errors/` knows
/// far more about the photo — see [`crate::rebuild`]'s `Origin::Errors`, which reads
/// that file and still declines to promote any of it into the row.
struct AttemptFailed {
  error: anyhow::Error,
  kept: Option<PathBuf>,
}

impl From<anyhow::Error> for AttemptFailed {
  fn from(error: anyhow::Error) -> Self {
    Self { error, kept: None }
  }
}

struct Ctx<'a> {
  cfg: &'a Config,
  manifest: &'a Manifest,
  index: &'a Mutex<HashIndex>,
  /// The decision model, or nothing when this run was told not to ask one.
  ///
  /// One option rather than a `no_decide` flag plus a URL that may or may not be
  /// there, because the two facts are the same fact: `run` settles them once, so
  /// nothing inside a worker can disagree with itself about whether a photo is
  /// about to be asked about.
  judge: Option<&'a dyn Judge>,
  counters: &'a Counters,
  final_dir: &'a Path,
  review_dir: &'a Path,
  exclude_dir: &'a Path,
  /// Absent when `[paths].errors` is unset; failures then leave no file.
  errors_dir: Option<&'a Path>,
  /// Output names handed out this run, so two workers cannot both settle on
  /// the same name and overwrite each other.
  claimed: &'a Mutex<HashSet<String>>,
  /// What the operator considers a bad photo: the excluded question ids and the
  /// thresholds. Borrowed from the one value [`ingest`] builds, because the
  /// warning that counts hand overrules and the workers that place photos have to
  /// be reading the same policy — `classify` and `reasons` certainly do.
  criteria: &'a Criteria,
  /// The library's salt, read once from `meta` at startup rather than minted per
  /// file: a run that minted its own would write digests that no other run can
  /// reproduce, which is the one thing a salt is not allowed to do.
  salt: &'a str,
  /// The source roots this run walked *and* found photos under, canonicalized, or
  /// nothing at all when the scan could not be completed.
  ///
  /// The evidence the cascade needs before it calls a missing path a move: silence
  /// from a folder this run never read is not evidence that the folder is empty,
  /// which is the same reason `mark_gone` refuses to retire rows under a root that
  /// is unmounted or bare. Empty is therefore "no source moved this run, as far as
  /// anything can be proved", and every file that needs work gets it.
  scanned: &'a [PathBuf],
}

/// Where a photo's JPEG is. The folder a file is in *is* the human's answer
/// about it, so these three double as the gestures a person can make with a
/// file manager.
///
/// `errors/` is deliberately not one of these: a photo in it is not an answer
/// about the photo, it is a failure awaiting a retry, and `audit` must not read a
/// gesture into it. `rebuild` reads that folder anyway — an errored photo's JPEG is
/// stamped, so its identity and hashes are recoverable even when its decision is
/// not — and says so with its own kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
  Final,
  Review,
  Exclude,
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
  status: Status,
  decision: Option<String>,
}

impl Move {
  fn apply_to(&self, r: &mut Record) {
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

/// The output folders, spelled the way rows record them.
///
/// Shared with [`crate::rebuild`], which reads the same three folders plus
/// `errors/` and needs the same canonical spelling the rows use: two resolvers of
/// `[paths]` would disagree about where the library is, and a rebuild that reads a
/// different folder than an ingest writes is a rebuild that reports an empty library.
pub struct Dirs {
  pub final_dir: PathBuf,
  pub review_dir: PathBuf,
  /// Where excluded photos live, whoever excluded them.
  pub exclude_dir: PathBuf,
  /// Absent when `[paths].errors` is unset: failures then leave no file.
  pub errors_dir: Option<PathBuf>,
}

impl Dirs {
  /// Resolve without creating, so an audit can run against a library whose
  /// folders are missing. A path that cannot be canonicalized is used as
  /// given; that only happens when it does not exist yet.
  pub fn resolve(cfg: &Config) -> Result<Self> {
    let final_dir = cfg.paths.final_dir.as_ref().context(
      "no final directory: set [paths].final or pass --final",
    )?;
    let review_dir = cfg.paths.review.as_ref().context(
      "no review directory: set [paths].review or pass --review",
    )?;
    let exclude_dir = cfg.paths.exclude.as_ref().context(
      "no exclude directory: set [paths].exclude or pass --exclude",
    )?;
    Ok(Self {
      final_dir: canonical(final_dir),
      review_dir: canonical(review_dir),
      exclude_dir: canonical(exclude_dir),
      errors_dir: cfg.paths.errors.as_deref().map(canonical),
    })
  }

  /// Create the folders, then settle on their canonical spelling: a folder
  /// has no canonical form until it exists, and writing `/var/...` where a
  /// later run writes `/private/var/...` would stop matching on macOS.
  /// `.part` files from a killed run are cleared at the same time.
  fn prepare(&self) -> Result<Self> {
    for dir in self.present() {
      std::fs::create_dir_all(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
      sweep_parts(dir);
    }
    Ok(Self {
      final_dir: canonical(&self.final_dir),
      review_dir: canonical(&self.review_dir),
      exclude_dir: canonical(&self.exclude_dir),
      errors_dir: self.errors_dir.as_deref().map(canonical),
    })
  }

  /// Every folder config names, including the optional errors folder. What
  /// `rebuild` reads, and what a run creates, sweeps, and audits for orphans.
  pub fn present(&self) -> impl Iterator<Item = &Path> {
    std::iter::once(self.final_dir.as_path())
      .chain(std::iter::once(self.review_dir.as_path()))
      .chain(std::iter::once(self.exclude_dir.as_path()))
      .chain(self.errors_dir.as_deref())
  }

  /// Where `name` lives now, if anywhere. An exclusion outranks a copy left
  /// behind in another folder, then acceptance, then the queue.
  fn locate(&self, name: &str) -> Option<(Folder, PathBuf)> {
    use Folder::{Exclude, Final, Review};
    let candidates = [
      (Exclude, Some(self.exclude_dir.as_path())),
      (Final, Some(self.final_dir.as_path())),
      (Review, Some(self.review_dir.as_path())),
    ];
    candidates.into_iter().find_map(|(folder, dir)| {
      let path = dir?.join(name);
      path.exists().then_some((folder, path))
    })
  }
}

/// The canonical spelling of a path, or the path as given when it cannot be
/// canonicalized — which is only when it does not exist yet.
pub fn canonical(path: &Path) -> PathBuf {
  std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Compare the manifest with the folders and say where they disagree. Reads
/// only: `check` reports this, `run` applies it before deciding what to do.
fn audit(dirs: &Dirs, manifest: &Manifest) -> Result<Audit> {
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
    let (kind, status, decision) = match folder {
      // The decision is left alone, so `decision` keeps saying who put
      // the photo here: `exclude` for the model, anything else for you.
      Folder::Exclude => {
        (MoveKind::Exclude, Status::Excluded, r.decision.clone())
      }
      Folder::Final => (
        MoveKind::Accept,
        Status::Placed,
        Some(Decision::Keep.as_str().to_string()),
      ),
      Folder::Review => (
        MoveKind::Reopen,
        Status::Placed,
        // A keeper dragged back here means "look again"; the row keeps
        // that opinion. Anything else is a call someone now doubts, so
        // it goes back to undecided and the next run asks the model
        // again — which is the whole point of dragging it out of
        // `exclude/`.
        if r.decision.as_deref() == Some(Decision::Keep.as_str()) {
          Some(Decision::Review.as_str().to_string())
        } else {
          None
        },
      ),
    };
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
        kind,
        status,
        decision,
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

/// How many threads a pass gets: `[workers].count`, or one per CPU. The same
/// number for the ingest workers and for every sweep that reads one 64 KiB prefix
/// per file (`check`, `rebuild`), because what all three are bound by is how fast
/// the shares answer.
pub fn worker_count(cfg: &Config) -> usize {
  cfg.workers.count.filter(|n| *n > 0).unwrap_or_else(|| {
    std::thread::available_parallelism()
      .map(|n| n.get())
      .unwrap_or(4)
  })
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
      asked.absorb(handle.join().map_err(|_| {
        anyhow::anyhow!("provenance reader panicked")
      })?);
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
    origins: verify(&manifest, &salt, worker_count(cfg))?,
    unreadable_rows: manifest.unreadable_rows()?,
  })
}

/// The source roots, canonicalized, with any root nested inside another dropped:
/// walking both would hash every file in the inner one twice and then file the
/// second pass as a duplicate of itself.
///
/// Roots that do not exist come back separately rather than aborting the run.
/// An unmounted share must not look like a mass deletion, but it must not stop
/// the drives that are mounted either — the caller skips their gone-marking.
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
    // The manifest keys rows by these paths and `mark_gone` matches on the
    // source prefix, so `--source photos` and `--source ./photos` have to
    // mean the same files.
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

/// An ingest, as the operator asked for it: the config and the flags turned into
/// the two models a run is allowed to speak to, and then [`ingest`].
///
/// This is the only place either `[model].url` or `--no-decide` is read, which is
/// what makes them one fact rather than two that can disagree. `Ctx` carries the
/// option, so a worker asks when there is nobody to ask or does not, and cannot
/// hold a flag saying one thing and a URL saying another.
pub fn run(
  cfg: &Config,
  opts: Options,
  state_path: &Path,
) -> Result<Summary> {
  cfg.validate()?;
  // A judge, or nothing to ask. The refusal is phrased as the two ways out,
  // because both of them are real: point the tool at a server, or tell it not to
  // decide anything.
  let judge = match (opts.no_decide, cfg.model.url.as_deref()) {
    (true, _) => None,
    (false, None) => bail!(
      "no model server: set [model].url or pass --server, or use --no-decide"
    ),
    (false, Some(url)) => Some(Http::deciding(url, &cfg.model.name)),
  };
  // These two flags contradict each other, and `--no-decide` would win in
  // `process_one`: every placed photo would be re-encoded, moved to `review/`,
  // and rewritten with no decision and no answers. Refusing costs nothing; the
  // alternative costs the whole record of why the library looks as it does.
  if opts.re_ask && opts.no_decide {
    bail!(
      "--re-ask asks the model again, --no-decide never asks it: pick one"
    );
  }
  // `[describe].url` being unset is a perfectly normal library — nothing is
  // captioned unless it is asked for — so `validate` does not require it. This
  // does, because `--describe` was: asking for the pass and not having the model
  // that writes it is the one configuration where every keeper fails. Better one
  // startup error naming the key than thirty thousand identical ones, and better
  // before the ingest has re-encoded anything than after.
  //
  // `--dry-run` is exempt because the guard's own reasoning does not apply to it:
  // a dry run makes no requests and so cannot fail once per keeper, and quoting
  // what the pass would cost is the one thing an operator wants *before* they
  // have a server configured.
  let writer = if opts.captions == Captions::Off || opts.dry_run {
    None
  } else {
    let url = cfg.describe.url.as_deref().ok_or_else(|| {
      anyhow!(
        "--describe needs a vision-language model: set [describe].url \
         (it is a different model from [model].url, which cannot write)"
      )
    })?;
    Some(Http::writing(url, &cfg.describe.name))
  };
  ingest(
    cfg,
    opts,
    state_path,
    judge.as_ref().map(|http| http as &dyn Judge),
    writer.as_ref().map(|http| http as &dyn Writer),
  )
}

/// Everything an ingest does, with the two models handed in rather than read out
/// of `[model]` and `[describe]`.
///
/// This is the seam. [`run`] is what a CLI calls; what a photo *lands in* is
/// settled in here, and so is testable with a judge that answers a table of photos
/// and a writer that names them. The alternative is a suite that can ask anything
/// about the queue and nothing about the decision — which is what this file was
/// for its first three phases: every one of these `run`s either skipped deciding
/// or ran against a server with nothing behind it.
fn ingest(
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
  let dirs = Dirs::resolve(cfg)?;

  // Prove the export folder can be written now rather than at the end.
  // `decisions.tsv` is the record of what this run threw away, and a run that cannot
  // leave one behind should find out before it spends six hours and thirty thousand
  // model calls rather than after: a silently unwritten record is a decision record
  // that quietly stopped existing, and the next run re-decodes, re-encodes and
  // re-asks photos somebody already said no to.
  //
  // `--dry-run` is exempt for the reason every such guard here is: it writes nothing,
  // and pricing a run against a read-only destination is worth being able to do.
  if !opts.dry_run {
    export::prepare(cfg)?;
  }

  let manifest = Manifest::open(state_path)?;
  // The salt every `dir=` digest is mixed with, read once for the whole run: a
  // worker that minted its own would write digests no later run can reproduce,
  // which is the one thing a salt is not allowed to do.
  let salt = manifest.library()?.salt;
  // Settle what the folders say before working out what needs doing.
  // Otherwise a photo moved into `final/` still looks like a placed row whose
  // file is missing, and gets written a second time into the folder the row
  // still names.
  let report = audit(&dirs, &manifest)?;
  let planned: HashMap<&str, &Move> = report
    .moves
    .iter()
    .map(|m| (m.src_path.as_str(), m))
    .collect();
  if opts.dry_run {
    if !report.moves.is_empty() {
      println!(
                "would apply {} folder moves (accept {} · exclude {} · reopen {})",
                report.moves.len(),
                report.count(MoveKind::Accept),
                report.count(MoveKind::Exclude),
                report.count(MoveKind::Reopen),
            );
    }
  } else {
    for mv in &report.moves {
      manifest.set_state(
        &mv.src_path,
        mv.status,
        mv.decision.as_deref(),
        &mv.out_path,
      )?;
    }
    if !report.moves.is_empty() {
      println!(
        "folders: accept {} · exclude {} · reopen {}",
        report.count(MoveKind::Accept),
        report.count(MoveKind::Exclude),
        report.count(MoveKind::Reopen),
      );
    }
  }

  let walked = walk::walk_roots(&roots);
  if !walked.unreadable.is_empty() {
    eprintln!(
            "warning: {} directories could not be read (incomplete scan; deletions will not be recorded)",
            walked.unreadable.len()
        );
    // A root we could not read is the one that matters: that is a whole
    // drive, not a corner of one, and it must not hide behind five
    // unreadable subfolders.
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

  // A root that produced no photos is not evidence of a mass deletion: an
  // unmounted mountpoint still exists and still reads as empty, and retiring
  // every row under it would wipe a drive's manifest in one run. Only a root
  // we actually saw photos under may retire rows.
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

  let mut todo: Vec<(Found, Cause)> = Vec::new();
  let mut seen: Vec<String> = Vec::with_capacity(walked.files.len());
  // Which rows this build cannot read, settled once, before the queue is built —
  // and it has to be settled here rather than discovered one photo at a time,
  // because reading such a row *fails*, and propagating that would take the run
  // down with it: thirty thousand healthy photos abandoned because one holds a
  // status a build since retired wrote, or a hand typed. So the file is counted as
  // seen — the walk must not mistake a row nobody can parse for a source that
  // vanished — and is never queued, so nothing overwrites a value nobody can
  // name. `photo-collect check` is where such a row gets reported.
  let unreadable: HashSet<String> = manifest
    .unreadable_rows()?
    .into_iter()
    .map(|row| row.src_path)
    .collect();
  if !unreadable.is_empty() {
    eprintln!(
      "warning: {} rows hold a status this build has no name for; they are \
       left alone, not read, not moved, not retired — `photo-collect check` \
       lists them",
      unreadable.len()
    );
  }
  // How many of the photos about to be re-asked carry a hand overrule, which is
  // the number `--re-ask` is about to overwrite — see [`overruled_by_a_hand`].
  // The run's one `Criteria`, which the workers borrow too: a warning about
  // overruled photos and the placements those photos landed under are the same
  // policy's two answers, and must not be read off two builds of it.
  let criteria = cfg.model.criteria();
  let mut overruled = 0usize;
  // Move files out of the walk: cloning a &Found clones the reference, which
  // would borrow walked.files into the 'static worker closures.
  for f in walked.files {
    let key = f.path.to_string_lossy().into_owned();
    if unreadable.contains(key.as_str()) {
      seen.push(key);
      continue;
    }
    let mut row = manifest.get(&key)?;
    // Judge the photo by where its file actually is, not by what the row
    // said before this run settled the folders. A dry run applies nothing, so
    // the plan is folded in here instead.
    if let (Some(r), Some(mv)) =
      (row.as_mut(), planned.get(key.as_str()))
    {
      mv.apply_to(r);
    }
    // The reason a file is queued travels with it: rule 2 is allowed to answer a
    // file that is here because its row's cache key moved, and never one that is
    // here because the operator asked for something.
    let why = cause(row.as_ref(), &f, opts, judge.is_some());
    seen.push(key);
    if why != Cause::Skip {
      if opts.re_ask
        && row
          .as_ref()
          .is_some_and(|r| overruled_by_a_hand(r, &criteria))
      {
        overruled += 1;
      }
      todo.push((f, why));
    }
  }
  // Said out loud rather than refused, because the flag's whole reason to exist is
  // a library recorded under settings that have changed, and the same disagreement
  // is what that looks like in a row. What it can also look like is forty receipts
  // somebody rescued by hand — so the count is the operator's to act on, printed
  // before the run spends an afternoon on it, and `--dry-run` says it too.
  if overruled > 0 {
    eprintln!(
      "warning: {overruled} of the photos queued hold a decision that \
       disagrees with the answers behind it — a hand overrule, or answers from \
       before the thresholds moved; --re-ask overwrites both sides"
    );
  }

  let mut summary = Summary {
    scanned: seen.len(),
    todo: todo.len(),
    skipped_roots: missing.len() + roots.len() - populated.len(),
    ..Default::default()
  };

  if opts.dry_run {
    println!(
      "scanned {} photos, {} to process{}",
      summary.scanned,
      summary.todo,
      skipped_note(summary.skipped_roots)
    );
    preview_captions(&manifest, opts.captions)?;
    return Ok(summary);
  }

  // The roots whose silence counts as evidence, which is every root this run read
  // from end to end and found photos under. A file missing from an unmounted share
  // is a share that is away, not a photo that moved, so an incomplete scan takes
  // this away entirely and every file that needs work is simply given it.
  let scanned: Vec<PathBuf> = if walked.unreadable.is_empty() {
    populated.iter().map(|root| root.to_path_buf()).collect()
  } else {
    Vec::new()
  };

  // Retirements happen after the workers, not before them, and the order is the
  // cascade's. A source that turned up under a new path is that row's *own* file
  // arrived at a new name; retiring the old row first would have the run report a
  // photo as lost and found in the same line, and would leave the row `gone` for a
  // file the walk did see.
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

  if todo.is_empty() {
    summary.gone = retire(&manifest)?;
    println!(
      "nothing to do{}{}",
      skipped_note(summary.skipped_roots),
      if summary.gone > 0 {
        format!(" · {} recorded gone", summary.gone)
      } else {
        String::new()
      }
    );
    settle_occasions(&manifest, cfg)?;
    // A cluster is assembled from what the rows say, not from what this run did,
    // so a run with nothing to process still has work for this pass — and the run
    // that first reaches an already-ingested library is exactly such a run.
    stamp_clusters(&manifest, cfg, &salt)?;
    // The records before the captions, which is the one pass measured in hours: a
    // sweep someone kills at 3am should not also have lost the record of yesterday's
    // exclusions, and neither file says anything about a caption.
    export::refresh(cfg, &manifest)?;
    // A run with nothing to *process* is the common way a caption pass gets
    // started — the library is already ingested, and tonight's job is the
    // captions — so this path runs it too, the same way it refreshes occasions.
    describe_keepers(&manifest, writer, cfg, opts.captions)?;
    return Ok(summary);
  }

  let dirs = dirs.prepare()?;

  // The dedup index, from the manifest or from the folders — see
  // [`Options::from_files`]. Reading it off the files is the same 64 KiB-per-keeper
  // sweep `check` pays for and `rebuild` pays for, so it is a flag rather than a
  // default: an ordinary run answers the question from one indexed column, and asks
  // the files only when the operator has said the column is the thing in doubt.
  let index = if opts.from_files {
    let (index, unnamed) =
      rebuild::index(cfg, &dirs, &salt, worker_count(cfg))?;
    // The second number is not subtracted from the first: an unnamed keeper is
    // still in the index, keyed by the placeholder its packet resolves to, because
    // leaving it out would re-encode the library the flag was meant to fall back
    // on. It says how much of what was read stands in for a source under a name
    // nothing has mounted yet.
    println!(
      "index: {} sources read out of the output folders · {} files could not \
       name their source and stand in for themselves under a placeholder key \
       (a `none` library, or a `dir=` digest with nothing mounted to resolve it)",
      index.sha.len(),
      unnamed
    );
    index
  } else {
    manifest.load_hashes()?
  };
  let index = Arc::new(Mutex::new(index));
  let manifest = Arc::new(manifest);
  let counters = Arc::new(Counters::default());
  let done = Arc::new(AtomicUsize::new(0));
  let claimed = Arc::new(Mutex::new(HashSet::new()));

  let workers = worker_count(cfg);
  let total = todo.len();
  // Workers pull the next file from a shared queue. A std mpsc receiver
  // cannot be shared, and dynamic pulling beats static chunking when one
  // worker draws a handful of large RAWs.
  //
  // `pop` takes from the back, so a run works through `walk_roots`' sorted list
  // *backwards*. Nothing in a run's result depends on that — except which member of a
  // cluster becomes its keeper, which is whichever one is seen first and is therefore
  // the last one the walk named. That is an arbitrary choice either way, and the
  // index's own first-write-wins rule makes it stable across runs; a scenario that
  // cares about it, like the one in `tests::scenario`, has to name its copies
  // accordingly and say so.
  let queue = Arc::new(Mutex::new(todo));
  let scanned = Arc::new(scanned);

  // Scoped, so a worker borrows the run's one judge and the run's one `Criteria`
  // instead of each taking its own: neither the model nor the operator's policy is
  // per-thread state. The reference is what makes that work twice over — a `move`
  // closure copies the same `&Criteria`, where the value itself would go to the
  // first thread and leave nothing for the second. Same reason `describe::drain`
  // is scoped: the pool outlives none of what it points at.
  let criteria = &criteria;
  std::thread::scope(|scope| -> Result<()> {
    let mut handles = Vec::new();
    for _ in 0..workers {
      let queue = Arc::clone(&queue);
      let index = Arc::clone(&index);
      let manifest = Arc::clone(&manifest);
      let counters = Arc::clone(&counters);
      let done = Arc::clone(&done);
      let claimed = Arc::clone(&claimed);
      let cfg = cfg.clone();
      let final_dir = dirs.final_dir.clone();
      let review_dir = dirs.review_dir.clone();
      let exclude_dir = dirs.exclude_dir.clone();
      let errors_dir = dirs.errors_dir.clone();
      let salt = salt.clone();
      let scanned = Arc::clone(&scanned);
      handles.push(scope.spawn(move || {
        let ctx = Ctx {
          cfg: &cfg,
          manifest: &manifest,
          index: &index,
          judge,
          counters: &counters,
          final_dir: &final_dir,
          review_dir: &review_dir,
          exclude_dir: &exclude_dir,
          errors_dir: errors_dir.as_deref(),
          claimed: &claimed,
          criteria,
          salt: &salt,
          scanned: &scanned,
        };
        loop {
          let next = queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop();
          let Some((f, why)) = next else { break };
          process_file(&f, &ctx, why);
          let n = done.fetch_add(1, Ordering::Relaxed) + 1;
          if n.is_multiple_of(100) || n == total {
            println!(
                            "[{n}/{total}] placed={} dup_exact={} dup_near={} small={} keep={} review={} exclude={} errors={}",
                            counters.placed.load(Ordering::Relaxed),
                            counters.dup_exact.load(Ordering::Relaxed),
                            counters.dup_near.load(Ordering::Relaxed),
                            counters.too_small.load(Ordering::Relaxed),
                            counters.keep.load(Ordering::Relaxed),
                            counters.review.load(Ordering::Relaxed),
                            counters.exclude.load(Ordering::Relaxed),
                            counters.errors.load(Ordering::Relaxed),
                        );
          }
        }
      }));
    }
    for h in handles {
      // Waiting for every worker is the point: a run that returned while one was
      // mid-file would leave a JPEG on disk and no row describing it. The message
      // below is a formality — `thread::scope` re-raises a panicking worker's own
      // payload as the scope unwinds, so `run` goes down naming the real failure
      // rather than this one.
      h.join().map_err(|_| anyhow!("a worker thread panicked"))?;
    }
    Ok(())
  })?;

  summary.placed = counters.placed.load(Ordering::Relaxed);
  summary.dup_exact = counters.dup_exact.load(Ordering::Relaxed);
  summary.dup_near = counters.dup_near.load(Ordering::Relaxed);
  summary.keep = counters.keep.load(Ordering::Relaxed);
  summary.review = counters.review.load(Ordering::Relaxed);
  summary.exclude = counters.exclude.load(Ordering::Relaxed);
  summary.too_small = counters.too_small.load(Ordering::Relaxed);
  summary.errors = counters.errors.load(Ordering::Relaxed);
  summary.error_jpegs = counters.error_jpegs.load(Ordering::Relaxed);
  summary.renamed = counters.renamed.load(Ordering::Relaxed);
  summary.retouched = counters.touched.load(Ordering::Relaxed);
  summary.restamped = counters.restamped.load(Ordering::Relaxed);
  // Retirements, now that the cascade has had its say: a row whose source turned up
  // under another name was moved by the pass above and is in `seen` under the new
  // one, so nothing here retires it.
  summary.gone = retire(&manifest)?;
  settle_occasions(&manifest, cfg)?;
  // The cluster before the captions: it is the cheap of the two — one query and a
  // header read per keeper with duplicates — and captions stay last for the reason
  // below, which is that a run should not spend the night describing photos the
  // decision, or a hand tomorrow, is about to throw out.
  stamp_clusters(&manifest, cfg, &salt)?;
  // The records before the captions: they cost two queries and a write, and a
  // caption sweep that runs all night and gets killed should not also have lost the
  // record of what this run decided to throw away. Neither file says anything about a
  // caption, so nothing here waits on one.
  export::refresh(cfg, &manifest)?;
  // Captions last: they are the slow pass by a wide margin, they read the JPEGs
  // the workers just placed, and a run that has not finished deciding should not
  // spend the night describing photos that the decision (or a human moving the
  // file tomorrow) is about to throw out.
  describe_keepers(&manifest, writer, cfg, opts.captions)?;
  Ok(summary)
}

/// What `--describe` would spend, quoted without spending it.
///
/// The caption pass is the only part of a run measured in hours, and it is
/// opt-in because nobody can say in advance what it will cost, which is a poor
/// reason to have to choose blind. Two reads against an already-open manifest:
/// no inference, no writes.
///
/// The queue is keepers as the manifest has them *now*. A dry run applies no
/// folder moves, so accepting the review pile would add to this number — hence
/// "as recorded" rather than a promise about the run that follows.
fn preview_captions(
  manifest: &Manifest,
  captions: Captions,
) -> Result<()> {
  if captions == Captions::Off {
    return Ok(());
  }
  let queued =
    manifest.caption_targets(captions == Captions::All)?.len();
  let counts = manifest.caption_counts()?;
  println!(
    "captions: {queued} keepers queued · {} of {} have alt text (keepers as \
     recorded; a dry run applies no folder moves, so accepting review photos \
     adds to it)",
    counts.described, counts.keepers
  );
  Ok(())
}

/// Write alt text over the keepers, if this run was asked to.
///
/// After placement and after the folders have been settled, so what gets a
/// caption is what is actually in `final/` right now — including keepers placed
/// by this very run, and excluding anything a hand move just demoted. It writes
/// `alt` and `landmark` on rows that are already where they will stay; placement
/// is not in this pass's remit, and never will be.
fn describe_keepers(
  manifest: &Manifest,
  writer: Option<&dyn Writer>,
  cfg: &Config,
  captions: Captions,
) -> Result<()> {
  if captions == Captions::Off {
    return Ok(());
  }
  // Asking for captions with no model that can write them is refused by [`run`],
  // before a photo is touched, in the CLI's own words about `[describe].url`.
  // Getting here anyway means a caller drove `ingest` directly and handed it a
  // pass it had no way to run, which is not the operator's mistake to be told
  // about — so this says what is missing in the seam's terms rather than
  // restating a startup guard nobody reached. A run that quietly captioned
  // nothing is the failure this refuses to be.
  let Some(writer) = writer else {
    bail!(
      "the caption pass was asked for with no writer: `ingest` takes one \
       whenever `captions` is on"
    );
  };
  let pass = describe::run(
    manifest,
    writer,
    &cfg.describe,
    captions == Captions::All,
  )?;
  println!("{}", pass.line());
  Ok(())
}

/// Settle the occasions on the way out of every run that could have changed the
/// manifest. A photo placed today joins the afternoon it was taken in, and one
/// dragged into `exclude/` leaves it; the pass is one read of `taken_at` and a
/// write of whatever moved, which is milliseconds at library size — cheap enough
/// not to work out what changed.
///
/// It writes an id and nothing else. Placement stays the folders' business.
fn settle_occasions(manifest: &Manifest, cfg: &Config) -> Result<()> {
  let r = occasion::refresh(manifest, &cfg.occasions)?;
  // Quiet when the library already looked like this: a line that prints on
  // every run is a line that stops being read.
  if r.changed > 0 {
    println!(
      "occasions: {} sessions over {} photos · {} rows changed{}",
      r.sessions,
      r.photos,
      r.changed,
      occasion::offset_note(r.offset, r.agreed)
    );
  }
  Ok(())
}

/// Write every duplicate's name into the JPEG that stands in for it.
///
/// After placement and after the folders have been settled, because a cluster is
/// assembled from what the rows and the folders say *now*: a keeper a hand dragged
/// into `exclude/` this morning still owns its duplicates, and one whose file went
/// missing owns nothing until a later run re-creates it. Cheap enough to run on
/// every run — one query, and one 64 KiB read per keeper that has duplicates at
/// all, compared against what the file already says before a byte is written — which
/// is what makes it a pass rather than a command somebody has to remember.
///
/// It writes names into files and nothing else. Placement stays the folders'
/// business, and no photo is a duplicate of anything because of what this pass
/// wrote; it is written the other way round.
fn stamp_clusters(
  manifest: &Manifest,
  cfg: &Config,
  salt: &str,
) -> Result<()> {
  let pass = cluster::refresh(manifest, cfg.output.identity, salt)?;
  if !pass.is_quiet() {
    println!("{}", pass.line());
  }
  Ok(())
}

/// Why a found file is on the list at all.
///
/// Two of these are today's answers and the third is the cascade's whole
/// position: `Cache` means the only thing that disagrees is the row's *cache key*
/// — `(size, mtime)`, a pair of numbers about the container rather than the photo —
/// so the cheap question ("have these bytes been seen?") is worth asking before the
/// expensive one. `Work` means an operator or a missing JPEG asked for something a
/// matching hash cannot answer, and it is never talked out of it: a rule that fired
/// for `--re-ask` too would make that flag do nothing at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
  /// Nothing to do: the row's cache key matches the file and its state is terminal.
  Skip,
  /// No row, or a row whose `(size, mtime)` is not the file's. Same photo, new
  /// container, and new content are indistinguishable from here — which is what
  /// the content hash is for.
  Cache,
  /// A retry, a decision, a JPEG that is not there: real work.
  Work,
}

/// Decide whether a found file needs (re)processing, given its manifest row, and
/// say *why* it does.
///
/// `deciding` is "this run has somebody to ask", which is the fact the queue
/// actually needs — not `--no-decide`, whose whole job is to answer it once, in
/// [`run`]. A worker handed a judge and a flag saying not to use one is the
/// disagreement this stops the rest of the file from being able to express.
fn cause(
  row: Option<&Record>,
  f: &Found,
  opts: Options,
  deciding: bool,
) -> Cause {
  let Some(r) = row else {
    // Never seen: new, or the same photo turned up under a name the manifest has
    // not heard. Rule 2 gets the first look at either.
    return Cause::Cache;
  };
  let owed = match r.status {
    // `gone` is the one status whose whole meaning is a claim about the
    // *source* — it is not here — so a source that is here again is the
    // cascade's case rather than the model's: the only question left is
    // whether the bytes came back the same, and a hash answers that for one
    // read. It leaves the match rather than answering `owed` because the
    // answer does not wait on the cache key: a JPEG that survived is re-keyed,
    // and one that went missing with the source is owed a re-encode whatever
    // `(size, mtime)` says.
    Status::Gone => {
      return if output_present(r) {
        Cause::Cache
      } else {
        Cause::Work
      }
    }
    Status::Error => opts.retry_errors,
    // A build without HEIC recorded those files as unsupported; once
    // the feature is compiled in they are worth another attempt. With
    // it still off, retrying would only repeat the same outcome.
    Status::Unsupported => heic_supported(),
    // Placed but never decided came from a --no-decide pass: a run that
    // does have a model should finish the job instead of skipping it.
    // Either way, a row whose JPEG is no longer on disk is worth doing
    // again: outputs get moved or deleted by hand, and the manifest has
    // no other way to notice, since "placed" is otherwise terminal.
    Status::Placed => {
      opts.re_ask
        || (r.decision.is_none() && deciding)
        || output_missing(r)
    }
    // Nothing left is owed anything: these are the terminal statuses, and
    // `--re-ask` deliberately does not touch exclusions — an excluded photo's
    // file may have been deleted on purpose, and re-creating it would undo
    // that. The assertion is what keeps this arm from quietly becoming the new
    // default the day an eighth status joins the type: it would land here, read
    // as terminal, and never be processed again. `gone`, `unsupported` and
    // `placed` each answer above and never reach it, which is the same thing
    // the table below says by having a row apiece.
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
  // Size or mtime changed. The photo may not have: a restore, a `cp -p` that
  // preserved nothing, and a share that re-exported a folder all move one number
  // and leave the pixels alone.
  if r.size != f.size || r.mtime_ns != f.mtime_ns {
    Cause::Cache
  } else {
    Cause::Skip
  }
}

/// Whether a row's `decision` disagrees with the `answers` sitting behind it.
///
/// Two things leave that mark, and a row alone cannot tell them apart: a hand
/// moved the JPEG and the audit settled the folder it landed in (`decision`
/// follows the folder, the model's probabilities never move), and answers
/// recorded under `[model]` settings that have since moved. Both readings are
/// honest here, because this counts a thing about to be *overwritten* rather than
/// decides anything: with `--re-ask` the number is what a person needs in order to
/// stop the run, and it is the one place the difference between the two costs them
/// something.
///
/// A row with no decision — an undecided keeper, a photo the size floor excluded
/// by rule — has nothing to disagree with and is never counted.
fn overruled_by_a_hand(r: &Record, criteria: &Criteria) -> bool {
  let (Some(decision), Some(answers)) =
    (r.decision.as_deref(), r.answers.as_deref())
  else {
    return false;
  };
  let Some(a) = Answers::from_json(answers) else {
    return false;
  };
  decide::classify(&a, criteria).as_str() != decision
}

/// Whether a found file needs (re)processing at all: [`cause`] with the reason
/// flattened away. The queue asks for the reason; the tests below ask for the
/// bool, and this is where the two questions meet.
///
/// `deciding` is spelled from `--no-decide` here because that is exactly what
/// [`run`] does with it, and no production caller gets to spell it any other way.
#[cfg(test)]
fn needs_processing(
  row: Option<&Record>,
  f: &Found,
  opts: Options,
) -> bool {
  cause(row, f, opts, !opts.no_decide) != Cause::Skip
}

/// The manifest says this photo was placed, but the file is not there. Statting
/// each placed row on every run is the price of trusting the disk over the
/// database, and it is a cheap price.
fn output_missing(r: &Record) -> bool {
  r.out_path
    .as_deref()
    .is_some_and(|p| !Path::new(p).exists())
}

/// The other answer to the same question: a row that claims a JPEG and a JPEG that
/// is where the row says it is.
fn output_present(r: &Record) -> bool {
  r.out_path.as_deref().is_some_and(|p| Path::new(p).exists())
}

/// Remove `.part` files a killed run left in an output folder.
fn sweep_parts(dir: &Path) {
  let Ok(entries) = std::fs::read_dir(dir) else {
    return;
  };
  for entry in entries.flatten() {
    let path = entry.path();
    if path.extension().is_some_and(|e| e == "part") {
      let _ = std::fs::remove_file(path);
    }
  }
}

/// Rule 2 of the cascade: a row exists somewhere under a path this walk did not
/// find — so move it rather than filing a duplicate of a ghost.
///
/// Returns what it did, which is the whole point of the pass: a renamed parent
/// directory used to be a silent loss. The source arrived at a new path with the
/// same bytes, the dedup index answered to the row under the *old* path, and the
/// photo was filed `dup_exact` of a row that `mark_gone` then retired — leaving the
/// JPEG in `final/` owned by a `gone` row, invisible to `stats`, `occasions` and
/// `grep`, and unrecoverable by `--re-ask` because duplicate rows are terminal. One
/// read and one `UPDATE` is the whole cost of not losing it.
///
/// Two things have to be true, and each one is a way this could otherwise be
/// wrong:
///
/// **The old path has to be gone, and gone somewhere we looked.** A source that
/// exists in two places is a duplicate, which is the next rule's business; only an
/// old path this run *searched and did not find* is evidence of a move. That is the
/// same evidence `mark_gone` demands — a root that is unmounted, or exists with
/// nothing mounted on it, is not a folder the photos left. A row whose key is a
/// [`provenance::pending`] placeholder is exempt: it says outright that it does not
/// know where its source is, which is why a real path is always an improvement.
///
/// **The name breaks the tie.** A content hash is not an identity: a keeper and the
/// copies folded into it carry the same sha, so asking the hash alone hands the
/// row — and the JPEG standing behind it — to whichever of them the walk happened to
/// reach first. Renaming a folder is what this rule exists for, and a folder's
/// rename changes every directory and nobody's file name, so the row that ends in
/// the same name is the row the file left. A photo renamed *as a file* still moves:
/// with nothing sharing its name the sha is the only evidence, and it is enough.
///
/// What the row already owes is deliberately *not* one of the conditions. An earlier
/// version of this rule only moved a row that was finished — one holding its JPEG, or
/// one whose status never has a file — and that left a hole exactly as wide as the one
/// this pass exists to close: a photo whose only row was an `error` with no JPEG (the
/// default, since `[paths].errors` is optional) moved its folder, declined the rename
/// for want of a file to show, fell through to the dedup index, and was filed
/// `dup_exact` of that very row a moment before `mark_gone` retired it. So a provable
/// move is always taken, and the row's state decides only what happens *next*: whether
/// the rename is the whole answer ([`Moved::Done`]) or just the part that keeps the
/// row from being lost while rule 3 writes the file it owes ([`Moved::Renamed`]).
///
/// And when a row does move, only the row moves. Nothing is re-decided by this pass,
/// and the row's hashes, caption and session travel with it — which is the other
/// reason to move rather than re-derive: filing the source `dup_exact` of a keeper
/// throws away a caption to save a re-encode.
fn relocate(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  sha: &str,
) -> Result<Moved> {
  /// A row that owns no JPEG by design, so its having none is not a hole to fill.
  fn owns_no_output(status: Status) -> bool {
    matches!(
      status,
      Status::DupExact
        | Status::DupNear
        | Status::Excluded
        | Status::Unsupported
    )
  }

  let rows = ctx.manifest.rows_for_sha(sha)?;
  if rows.is_empty() {
    return Ok(Moved::No);
  }
  let output_of = |r: &Record| -> Option<PathBuf> {
    r.out_path
      .as_deref()
      .filter(|p| !p.is_empty())
      .map(Path::new)
      .filter(|p| p.exists())
      .map(Path::to_path_buf)
  };
  // Whether the rename is the end of the story for this row: it either stands behind
  // a JPEG that is on disk, or its status never has a file. Anything else is a row
  // that owes a photo, and follows its source only so that the pass below writes it
  // against the right row instead of losing the old one.
  let settled = |r: &Record, out: &Option<PathBuf>| {
    out.is_some() || owns_no_output(r.status)
  };

  // The row keyed by this very path is the photo's own, and only its cache key went
  // stale. Refresh it and stop: this is what a touched tree costs. When the row is
  // *not* settled nothing is refreshed — it is about to be written whole by the pass
  // below, which owns the fresh `(size, mtime)`, and counting a re-key the run did not
  // end up needing would put the same photo under `re-keyed` and `placed` at once.
  if let Some(row) = rows.iter().find(|r| r.src_path == key) {
    let out = output_of(row);
    if !settled(row, &out) {
      return Ok(Moved::No);
    }
    ctx.manifest.relocate(key, key, f.size, f.mtime_ns)?;
    ctx.counters.touched.fetch_add(1, Ordering::Relaxed);
    return Ok(Moved::Done(out));
  }

  let name = Path::new(key).file_name();
  // How much a row says "I am the one that moved", best first: it was called the
  // same thing here, and it has a JPEG or a status that never does.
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
    return Ok(Moved::No);
  };
  let from = owner.src_path.as_str();
  let out = output_of(owner);
  if !ctx.manifest.relocate(from, key, f.size, f.mtime_ns)? {
    // Lost the race to another copy of the same photo. It goes on to rule 3,
    // where the index — read after the first rename — files it as the duplicate
    // it is, against a row that exists.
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
  // The packet names the source it came from, and that just changed. Its own form
  // decides how, so a rename never quietly loosens a library written in `name` or
  // `none`; a keeper that carries no packet at all is left alone, since a pass
  // starting from a finished JPEG has no sha to put in one.
  if let Some(out) = &out {
    match provenance::retitle(out, key, ctx.salt) {
      Ok(renamed) => {
        if renamed.wrote {
          ctx.counters.restamped.fetch_add(1, Ordering::Relaxed);
          // A longer path makes a longer packet, and the row's `out_bytes` is a
          // claim about the size of this exact file — handed over by the writer
          // rather than statted back, as in every other pass that rewrites one.
          if let Some(bytes) = renamed.bytes {
            if let Err(error) =
              ctx.manifest.set_out_bytes(key, bytes)
            {
              eprintln!(
                "restamped {} for {key} but could not record its \
                 size: {error:#}",
                out.display()
              );
            }
          }
        }
        // A longer path can push fields out of the packet, and a keeper that lost
        // its `alt=` to a rename is a caption paid for and thrown away.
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
        "renamed {from} to {key} but could not rewrite what {} says about \
         it: {error:#}; `check` will report it as disagreeing until it is \
         re-encoded",
        out.display()
      ),
    }
  }
  Ok(if settled(owner, &out) {
    Moved::Done(out)
  } else {
    Moved::Renamed
  })
}

/// What rule 2 did with a file.
enum Moved {
  /// Nothing provable moved: the file needs the work it was queued for.
  No,
  /// A row followed the file here, and that is the whole answer. `Some` is the JPEG
  /// it owns, which must not be deleted; `None` is a row that owns no JPEG by
  /// design — a duplicate's row that followed its folder, or an exclusion whose file
  /// a human emptied out. Both are finished, which is why they need nothing written
  /// and no model asked.
  Done(Option<PathBuf>),
  /// A row followed the file here and still owes a JPEG: an errored photo whose
  /// failure left no file behind, a keeper a hand deleted alongside its source. The
  /// row is safe now — keyed by this path, answered for in the index, and still
  /// holding its decision, its hashes and its caption — so the pass goes on and
  /// rule 3 writes the photo against the row it belongs to rather than filing a
  /// duplicate of a row about to be retired.
  Renamed,
}

fn process_file(f: &Found, ctx: &Ctx<'_>, cause: Cause) {
  let key = f.path.to_string_lossy().into_owned();
  if let Err(fail) = try_process(f, ctx, &key, cause) {
    ctx.counters.errors.fetch_add(1, Ordering::Relaxed);
    let AttemptFailed { error, kept } = fail;
    // Give back the place this photo reserved in the dedup index. Leaving
    // it there means every later copy is recorded as a duplicate of a file
    // that was never placed — and "duplicate" is terminal, so one inference
    // error would lose a whole burst for good.
    {
      let mut idx =
        ctx.index.lock().unwrap_or_else(|e| e.into_inner());
      idx.sha.retain(|_, path| *path != key);
      idx.near.retain(|(_, path)| *path != key);
    }
    if kept.is_some() {
      ctx.counters.error_jpegs.fetch_add(1, Ordering::Relaxed);
    }
    // The size of the copy this row is taking ownership of, read off the file
    // rather than remembered from the encoder. Nothing else on the row changes:
    // a failure records the failure, and an existing output — and its size —
    // stay as the pass that made them left them.
    let out_bytes = kept
      .as_deref()
      .and_then(|p| std::fs::metadata(p).ok())
      .map(|md| md.len() as i64)
      .unwrap_or_default();
    let rec = Record {
      src_path: key.clone(),
      size: f.size,
      mtime_ns: f.mtime_ns,
      status: Status::Error,
      error: Some(format!("{:#}", error)),
      out_path: kept.map(|p| p.to_string_lossy().into_owned()),
      out_bytes,
      ..Default::default()
    };
    // This updates status and error: the hashes and output path from an
    // earlier success still describe a file that exists on disk.
    if let Err(me) = ctx.manifest.mark_error(&rec) {
      eprintln!(
        "manifest write failed for {}: {me:#}",
        f.path.display()
      );
    }
    eprintln!("error processing {}: {:#}", f.path.display(), error);
  }
}

/// One file, start to finish. The output from a previous ingest is removed only
/// after this attempt succeeds; deleting it up front would mean a transient
/// failure (a share that blinked, a server that is down) costs us a photo we
/// already had.
fn try_process(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  cause: Cause,
) -> Result<Option<PathBuf>, AttemptFailed> {
  // Take the row's output path only if the file is still there. A path whose
  // file is gone is why this photo is being processed again at all, and
  // treating it as a live output would leave the new JPEG unreachable.
  let previous = ctx
    .manifest
    .get(key)?
    .and_then(|r| r.out_path)
    .filter(|p| Path::new(p).exists());
  let placed = process_one(f, ctx, key, previous.as_deref(), cause)?;
  if let Some(old) = &previous {
    if placed.as_deref() != Some(Path::new(old)) {
      let _ = std::fs::remove_file(old);
    }
  }
  Ok(placed)
}

/// `previous` is a live output an earlier run placed for this photo, if any; it
/// is ours to reuse as an output name. `cause` is why this file is here at all,
/// which decides whether a content hash is allowed to answer for it — see
/// [`relocate`]. Returns the path written, or `None` when the file produced no
/// output (duplicate or unsupported format).
fn process_one(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  previous: Option<&str>,
  cause: Cause,
) -> Result<Option<PathBuf>, AttemptFailed> {
  let format = decode::format_for_ext(&f.path)
    .context("unrecognized photo format")?;

  // HEIC without the feature compiled in: record and move on, before reading
  // and hashing a file we are about to skip.
  if format == Format::Heic && !heic_supported() {
    let rec = Record {
      src_path: key.into(),
      size: f.size,
      mtime_ns: f.mtime_ns,
      status: Status::Unsupported,
      ..Default::default()
    };
    ctx.manifest.upsert(&rec)?;
    return Ok(None);
  }

  let bytes = std::fs::read(&f.path)
    .with_context(|| format!("reading {}", f.path.display()))?;
  let sha = provenance::hex(&Sha256::digest(&bytes));

  // Rule 2 of the cascade, and the only thing allowed to answer a file without
  // decoding, encoding or asking anything. See [`relocate`].
  if cause == Cause::Cache {
    match relocate(f, ctx, key, &sha)? {
      Moved::Done(out) => return Ok(out),
      // `Renamed` falls through on purpose: the row is no longer in danger, but
      // the photo it stands for still has no JPEG, and writing it is rule 3.
      Moved::No | Moved::Renamed => {}
    }
  }

  // Exact-duplicate check. The hash is reserved under the lock so two
  // workers can never both claim the same bytes. The index has an entry for
  // this photo too — being seen before is why it is being reprocessed — so a
  // photo must not be reported as a duplicate of itself. (A row that rule 2 just
  // followed here is covered by the same guard: `repoint` left this path behind
  // the hash, so the entry answers with `key` and is filtered away.)
  let exact_of = {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    idx
      .sha
      .insert(sha.clone(), key.to_string())
      .filter(|other| other != key)
  };
  if let Some(other) = exact_of {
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
    return Ok(None);
  }

  let decoded =
    decode::decode(&f.path, &bytes, ctx.cfg.output.long_side)?;
  // Judged on the original, before the resize, so shrinking a photo to fit
  // `long_side` never makes it look small. Panos and tall scans pass: the
  // long side is the measure of whether there is enough picture left.
  let (w, h_px) = decoded.size;
  let too_small = ctx.cfg.output.min_long_side > 0
    && w.max(h_px) < ctx.cfg.output.min_long_side;

  let img = decoded.image;
  let h = phash::phash(&img);
  let phash_hex = format!("{h:016x}");

  // Near-duplicate check, atomic with inserting ourselves. An undersized
  // photo stays out of the index: a full-size copy of the same shot must not
  // be filed as a duplicate of something that was never kept.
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
    // Replace this photo's own entry rather than adding another one: a
    // reprocess would otherwise grow the index by one hash per run.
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
        return Ok(None);
      }
      // NearPolicy::Keep falls through; the near-duplicate is placed like
      // any other photo and flagged in its row.
    }
    near
  };

  let jpeg = encode_jpeg(img, ctx.cfg.output.quality)?;

  let stamp = naming::stamp(
    decoded
      .exif_date
      .as_deref()
      .and_then(naming::normalize_exif),
    f.mtime_ns,
  );
  let stem = naming::output_stem(&stamp, h);
  let taken_at = naming::taken_at(&stamp);

  // What the JPEG will say about where it came from. Everything in it is in hand
  // here; `answers` arrives with the decision below and `alt` and `dup` in later
  // passes, which is the whole reason the packet is spliced on the way to disk
  // instead of handed to the encoder — these same bytes are the request body.
  let mut prov = provenance::Provenance {
    fmt: Some(format.as_str().into()),
    size: Some(f.size),
    mtime_ns: Some(f.mtime_ns),
    sha256: Some(sha.clone()),
    // An undersized photo says nothing about its perceptual hash for the same
    // reason its row does not: it is not in the dedup index, and a file claiming
    // a hash the manifest denies is a `check` finding waiting to happen.
    phash: if too_small {
      None
    } else {
      Some(phash_hex.clone())
    },
    taken: Some(taken_at.clone()),
    // `[output] identity` says how, the manifest's salt says how privately, and
    // `f.path` is already the canonical spelling `roots()` settled on — the same
    // string the row is keyed by, which is what lets a `plain` `src=` and a
    // `name` `dir=` be two renderings of one path rather than two paths.
    identity: ctx.cfg.output.identity.identity(ctx.salt, &f.path),
    // A caption travels from the row into the fresh packet, because a re-encode
    // cannot throw one away — that is why `upsert` has no `alt` in its column list
    // — and putting it on the row but not in the file strands the fact twice over:
    // the file, where a rebuild looks, would say nothing, and the column would go
    // on claiming a sentence, which retires the photo from every later
    // `--describe`, since that column is the pass's resume marker. It is a second
    // read of the row, and a deliberate one: `row_to_record` leaves `alt` out of
    // every fetch on purpose, so this column is asked for by name or not at all.
    alt: ctx.manifest.caption_of(key)?,
    ..Default::default()
  };

  // The decision, and the note when the tool spoke instead of the model.
  let (decision, answers, note) = if too_small {
    (None, None, Some(format!("too small: {w}x{h_px}")))
  } else if let Some(judge) = ctx.judge {
    // The one place a photo is handed to a model. `Prompt` takes the provenance
    // off in its constructor, so this is also the one place a source path could
    // have left the machine, and cannot.
    let prompt = Prompt::photo(&jpeg)
      .context("asking the model about a photo")?;
    let a = match judge.ask(&prompt) {
      Ok(a) => a,
      Err(error) => {
        // The conversion worked and only the decision failed, so keep
        // what we have: a human can open the JPEG the server choked on
        // instead of looking at an error string. A photo that already
        // has an output has something to look at, so no second copy.
        // It is stamped like any other file: an errored photo's identity and
        // hashes come back out of it, and only the error text is lost — out of
        // *it*, though, not onto the row. See [`crate::rebuild`]'s
        // `Origin::Errors`.
        let kept = match (ctx.errors_dir, previous) {
          (Some(dir), None) => write_output(
            dir,
            None,
            &stem,
            &stamped(&jpeg, &prov, &f.path),
            ctx.claimed,
          )
          .ok(),
          _ => None,
        };
        return Err(AttemptFailed { error, kept });
      }
    };
    let d = decide::classify(&a, ctx.criteria);
    (Some(d), Some(a), None)
  } else {
    // There is nobody to ask: `--no-decide`, or no `[model].url`. The photo is
    // converted and put where an undecided photo goes, and a later run with a
    // model finishes it — which is why `cause` treats a placed row with no
    // decision as unfinished work.
    (None, None, None)
  };
  // The second of the two moments a payload is written: the answers did not exist
  // when the JPEG did.
  prov.answers = answers.as_ref().map(|a| a.to_json());

  // A photo below the size floor is excluded by rule rather than by a
  // decision, which is why `note` exists and `decision` stays empty.
  let place = if too_small {
    Place::Exclude
  } else {
    place_for(decision)
  };
  let (dir, status) = match place {
    Place::Final => (ctx.final_dir, Status::Placed),
    Place::Review => (ctx.review_dir, Status::Placed),
    // Out of the library, so the row is terminal the moment it is written:
    // an exclusion that comes back when its file is deleted is only half a
    // decision.
    Place::Exclude => (ctx.exclude_dir, Status::Excluded),
  };
  let on_disk = stamped(&jpeg, &prov, &f.path);
  let out_path =
    write_output(dir, previous, &stem, &on_disk, ctx.claimed)?;
  let out_bytes = on_disk.len() as i64;

  let rec = Record {
    src_path: key.into(),
    size: f.size,
    mtime_ns: f.mtime_ns,
    sha256: Some(sha),
    // An undersized photo stores no perceptual hash: the dedup index is
    // built from every row that has one, and it would then turn away the
    // full-size copy of the same shot as a duplicate of this.
    phash: if too_small { None } else { Some(phash_hex) },
    format: Some(format.as_str().into()),
    taken_at: Some(taken_at),
    status,
    decision: decision.map(|d| d.as_str().to_string()),
    answers: answers.map(|a| a.to_json()),
    near_of: near.as_ref().map(|(_, s)| s.clone()),
    near_dist: near.as_ref().map(|(d, _)| *d as i64),
    out_path: Some(out_path.to_string_lossy().into_owned()),
    out_bytes,
    error: note,
    // `alt` is never written here: a re-encode keeps the caption the row already
    // has, which is the asymmetry `upsert`'s column list is built to express.
    ..Default::default()
  };
  ctx.manifest.upsert(&rec)?;

  ctx.counters.placed.fetch_add(1, Ordering::Relaxed);
  if too_small {
    ctx.counters.too_small.fetch_add(1, Ordering::Relaxed);
  }
  match decision {
    Some(Decision::Keep) => {
      ctx.counters.keep.fetch_add(1, Ordering::Relaxed);
    }
    Some(Decision::Review) => {
      ctx.counters.review.fetch_add(1, Ordering::Relaxed);
    }
    Some(Decision::Exclude) => {
      ctx.counters.exclude.fetch_add(1, Ordering::Relaxed);
    }
    None => {}
  }
  Ok(Some(out_path))
}

/// Which folder a decided photo's JPEG goes in. Excluded and unsure both wait
/// on a human, but in different folders: `exclude/` is out of the library until
/// someone disagrees, `review/` is the queue of decisions still owed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
  Final,
  Review,
  Exclude,
}

fn place_for(decision: Option<Decision>) -> Place {
  match decision {
    Some(Decision::Keep) => Place::Final,
    Some(Decision::Exclude) => Place::Exclude,
    // Unsure, or a --no-decide pass that got this far: the next run with a
    // model configured reprocesses it (see `needs_processing`).
    Some(Decision::Review) | None => Place::Review,
  }
}

fn encode_jpeg(img: RgbImage, quality: u8) -> Result<Vec<u8>> {
  let mut buf = Vec::new();
  let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
  enc.encode_image(&img).context("JPEG encoding")?;
  Ok(buf)
}

/// The bytes for disk: `jpeg` with `prov` spliced in as an EXIF packet.
///
/// Nothing here is allowed to cost a photo. A payload with too much in it has
/// fields dropped and says which; a packet that cannot be built at all, or a file
/// the splicer cannot read, leaves the photo unstamped and says that instead. Both
/// are worth an stderr line and neither is worth an `error` row, because an error
/// out of the stamping path would make provenance decide placement — the one thing
/// this tool promises it never does.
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

/// Write `jpeg` into `dir` under a name nothing else owns and return its path.
/// The bytes land in a `.part` file first, so a killed run cannot leave a
/// half-written JPEG that looks like finished output.
fn write_output(
  dir: &Path,
  previous: Option<&str>,
  stem: &str,
  jpeg: &[u8],
  claimed: &Mutex<HashSet<String>>,
) -> Result<PathBuf> {
  let out_path = claim_output_name(dir, stem, previous, claimed);
  let tmp = out_path.with_extension("jpg.part");
  std::fs::write(&tmp, jpeg)
    .with_context(|| format!("writing {}", tmp.display()))?;
  std::fs::rename(&tmp, &out_path)
    .with_context(|| format!("placing {}", out_path.display()))?;
  Ok(out_path)
}

/// Pick an output path that nothing else is using.
///
/// The name is the capture second plus 32 bits of perceptual hash, so two
/// near-duplicates photographed in the same second really can want the same
/// name — with `near = "keep"` they would rename over each other and leave two
/// manifest rows pointing at one file. `previous` is the name this source path
/// already owns (it gets reused rather than pushed to `-2`), and `claimed`
/// covers names handed out to other workers in this run.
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

/// True when this build can decode HEIC files.
#[cfg(feature = "heic")]
fn heic_supported() -> bool {
  true
}

#[cfg(not(feature = "heic"))]
fn heic_supported() -> bool {
  false
}

#[cfg(test)]
mod tests {
  /// Step 3: one library, driven end to end. In its own file because it spans the
  /// whole crate — the walk, the folders, both models, the two records beside the
  /// photos and the rebuild that is the point of all of it — rather than one module.
  mod scenario;

  use super::*;
  use crate::config::{Paths, Workers};
  use crate::manifest::Listing;
  use crate::model::{FakeJudge, FakeWriter};
  use crate::provenance::{dir_digest, Identity, IdentityForm};
  use std::fs::{FileTimes, OpenOptions};
  use std::time::{Duration, UNIX_EPOCH};

  /// Makes one temp dir per call, so no two tests can share a tree.
  static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

  /// Every flag off. Everything below is one departure from it, which is what keeps a
  /// new flag from meaning an edit in six places — and what makes an option that
  /// *should* have been on in one of them visible as the exception it is.
  const OFF: Options = Options {
    retry_errors: false,
    dry_run: false,
    no_decide: false,
    re_ask: false,
    captions: Captions::Off,
    from_files: false,
  };
  /// A run with a model configured.
  const DECIDING: Options = OFF;
  const RETRYING: Options = Options {
    retry_errors: true,
    ..OFF
  };
  const SKIPPING_DECISIONS: Options = Options {
    no_decide: true,
    ..OFF
  };
  const RE_ASKING: Options = Options {
    re_ask: true,
    ..OFF
  };
  /// A run asked for the overnight pass. The fixtures never have a
  /// `[describe].url`, so what these tests exercise is the pass being *off* —
  /// `run` refuses the combination long before it reaches the pass.
  const DESCRIBING: Options = Options {
    no_decide: true,
    captions: Captions::Missing,
    ..OFF
  };
  /// `--describe --dry-run`: asked what it would cost, not asked to pay.
  const PRICING_DESCRIBING: Options = Options {
    dry_run: true,
    ..DESCRIBING
  };
  /// The dedup index read off the output folders instead of the manifest.
  const FROM_FILES: Options = Options {
    from_files: true,
    ..SKIPPING_DECISIONS
  };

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
    assert!(needs_processing(None, &found(1, 1), DECIDING));
  }

  /// The transition table in one place: every status, every flag that can move
  /// an answer, and what the queue makes of the file.
  ///
  /// The shape *is* the rule, and until now it was only implied — `gone` is the
  /// one row that is never `Skip` (a source that came back is always somebody's
  /// question, and the only question left is whether the bytes did), `error` is
  /// the one row a flag moves by itself, and the rows that say `Skip` in every
  /// column are exactly the terminal ones. That last sentence is the assertion
  /// at the bottom, read out of the table rather than written beside the enum,
  /// which is what makes the type and the machine argue instead of drift.
  #[test]
  fn the_queue_table_answers_every_status_under_every_flag() {
    let dir = TempDir::new("cause");
    let present = dir.0.join("a.jpg");
    std::fs::write(&present, b"a jpeg").unwrap();
    let missing = dir.0.join("not-here.jpg");
    let flags: [(&str, Options); 4] = [
      ("an ordinary run", DECIDING),
      ("--no-decide", SKIPPING_DECISIONS),
      ("--retry-errors", RETRYING),
      ("--re-ask", RE_ASKING),
    ];
    let always = |c| [c, c, c, c];
    // Whether this build can decode what it recorded as undecodable is a fact
    // about the binary rather than about the library, so the expectation reads
    // the same feature `cause` does instead of hard-coding one answer.
    let heic = if heic_supported() {
      Cause::Work
    } else {
      Cause::Skip
    };
    let on_retry =
      [Cause::Skip, Cause::Skip, Cause::Work, Cause::Skip];
    let on_re_ask =
      [Cause::Skip, Cause::Skip, Cause::Skip, Cause::Work];
    let table: Vec<(Status, [Cause; 4], [Cause; 4])> = vec![
      // A keeper that has its JPEG is finished; one that has lost it is not,
      // because outputs get moved and deleted by hand and `placed` has no other
      // way to notice.
      (Status::Placed, on_re_ask, always(Cause::Work)),
      (Status::DupExact, always(Cause::Skip), always(Cause::Skip)),
      (Status::DupNear, always(Cause::Skip), always(Cause::Skip)),
      (Status::Unsupported, always(heic), always(heic)),
      (Status::Error, on_retry, on_retry),
      // `gone` is the row that answers about the *source*: a JPEG that survived
      // is re-keyed by a hash, and one that went missing with the source is owed
      // a re-encode whatever the cache key says.
      (Status::Gone, always(Cause::Cache), always(Cause::Work)),
      (Status::Excluded, always(Cause::Skip), always(Cause::Skip)),
    ];

    let at = |status: Status, out: &Path| Record {
      src_path: "/x/a.jpg".into(),
      size: 1,
      mtime_ns: 1,
      status,
      // Decided, so `placed` is not also being tested for the `--no-decide`
      // follow-up here; that has its own test below.
      decision: Some(Decision::Keep.as_str().into()),
      out_path: Some(out.to_string_lossy().into_owned()),
      ..Default::default()
    };
    for (status, with_jpeg, without) in &table {
      for (i, &(name, opts)) in flags.iter().enumerate() {
        for (want, out, said) in [
          (with_jpeg, present.as_path(), "still"),
          (without, missing.as_path(), "no longer"),
        ] {
          let row = at(*status, out);
          assert_eq!(
            cause(Some(&row), &found(1, 1), opts, !opts.no_decide),
            want[i],
            "a {status} row whose jpeg is {said} on disk, on {name}"
          );
        }
      }
    }

    // The invariant, read out of the table above. `unsupported` is set aside on
    // purpose, and the reason is worth the sentence: in a build without the
    // decoder it skips under every flag and is still not terminal, because what
    // repays it is a different binary rather than a different run.
    let from_the_table: Vec<&str> = table
      .iter()
      .filter(|(status, with_jpeg, _)| {
        *status != Status::Unsupported
          && with_jpeg.iter().all(|c| *c == Cause::Skip)
      })
      .map(|(s, ..)| s.as_str())
      .collect();
    let from_the_type: Vec<&str> = Status::ALL
      .iter()
      .filter(|s| s.is_terminal())
      .map(|s| s.as_str())
      .collect();
    assert_eq!(
      from_the_table, from_the_type,
      "`is_terminal` and the queue have to agree about which photos a run \
       leaves alone"
    );
  }

  /// [`Status::claims_file`] against the rows that answer it: three statuses
  /// name a JPEG, and a `gone` row's copy is a keeper nobody is standing behind
  /// rather than a claim that can be tested.
  #[test]
  fn only_three_statuses_claim_a_file() {
    let claiming: Vec<&str> = Status::ALL
      .iter()
      .filter(|s| s.claims_file())
      .map(|s| s.as_str())
      .collect();
    assert_eq!(claiming, ["placed", "error", "excluded"]);
    // The one rule the predicate exists for: `check` reads the packet of every
    // row in this list, so a status that is not in it must not be asked.
    assert!(!Status::DupNear.claims_file());
    assert!(!Status::Gone.claims_file());
    assert!(Status::Placed.is_groupable());
    assert_eq!(
      Status::ALL.iter().filter(|s| s.is_groupable()).count(),
      1,
      "a session is made of keepers, and of nothing else"
    );
  }

  #[test]
  fn unchanged_terminal_files_are_skipped() {
    for s in [Status::DupExact, Status::DupNear] {
      assert!(!needs_processing(
        Some(&row(s, 1, 1)),
        &found(1, 1),
        DECIDING
      ));
    }
  }

  #[test]
  fn errors_respect_the_flag() {
    assert!(!needs_processing(
      Some(&row(Status::Error, 1, 1)),
      &found(1, 1),
      DECIDING
    ));
    assert!(needs_processing(
      Some(&row(Status::Error, 1, 1)),
      &found(1, 1),
      RETRYING
    ));
  }

  #[test]
  fn changed_or_reappeared_files_are_reprocessed() {
    assert!(needs_processing(
      Some(&row(Status::Placed, 2, 1)),
      &found(1, 1),
      DECIDING
    )); // size changed
    assert!(needs_processing(
      Some(&row(Status::Placed, 1, 2)),
      &found(1, 1),
      DECIDING
    )); // mtime changed
    assert!(needs_processing(
      Some(&row(Status::Gone, 1, 1)),
      &found(1, 1),
      DECIDING
    )); // reappeared
  }

  /// A --no-decide pass leaves photos in the review folder with no decision.
  /// A later run that has a model has to finish them; otherwise they sit there
  /// forever, because the row otherwise looks terminal.
  #[test]
  fn undecided_photos_are_decided_by_a_later_run() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = None;
    assert!(needs_processing(Some(&placed), &found(1, 1), DECIDING));
    // Without a model there is nothing to add, so do not churn the library.
    assert!(!needs_processing(
      Some(&placed),
      &found(1, 1),
      SKIPPING_DECISIONS
    ));
    // A decided photo stays decided.
    placed.decision = Some("keep".into());
    assert!(!needs_processing(Some(&placed), &found(1, 1), DECIDING));
  }

  /// `--re-ask` is how a library ingested under one question set catches up
  /// with the next one: a photo decided last month is not done, it is only
  /// decided by the questions that were asked then.
  #[test]
  fn re_asking_revisits_placed_photos_but_not_excluded_ones() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = Some("keep".into());
    assert!(!needs_processing(Some(&placed), &found(1, 1), DECIDING));
    assert!(needs_processing(Some(&placed), &found(1, 1), RE_ASKING));

    // An exclusion is terminal, and its JPEG may have been deleted on purpose:
    // a re-ask that re-created it would undo a decision the folder records.
    for s in [Status::Excluded, Status::DupExact, Status::DupNear] {
      assert!(
        !needs_processing(
          Some(&row(s, 1, 1)),
          &found(1, 1),
          RE_ASKING
        ),
        "{s} is not reopened by --re-ask"
      );
    }
  }

  /// The shape a hand overrule leaves in a row, and the only one: `decision`
  /// follows the folder a JPEG was dragged into, the probabilities never move.
  /// `--re-ask` counts these before it overwrites both sides of them, because it
  /// is the one command that can erase forty rescues on an afternoon's
  /// reasonable assumption that it was only re-reading the library.
  #[test]
  fn an_overrule_is_a_decision_that_disagrees_with_its_answers() {
    let criteria = Criteria::new(vec!["blur".into()], 0.3, 0.7);
    let decided = |decision: &str, answers: &str| Record {
      decision: Some(decision.into()),
      answers: Some(answers.into()),
      ..Default::default()
    };
    // The model said blur and the library has a blur in `exclude/`: nothing was
    // overruled, and a re-ask that re-confirms it costs a photo's worth of
    // nothing but the truth.
    assert!(!overruled_by_a_hand(
      &decided("exclude", "{\"blur\":0.95}"),
      &criteria
    ));
    // Somebody dragged that same photo out of `exclude/`, the audit settled
    // `final/`, and the row is the only place the disagreement still exists.
    assert!(overruled_by_a_hand(
      &decided("keep", "{\"blur\":0.95}"),
      &criteria
    ));
    // A row the model never answered has nothing to disagree with: an undecided
    // keeper, and a photo the size floor excluded by rule, are both work owed
    // rather than a judgement about to be lost.
    assert!(
      !overruled_by_a_hand(
        &Record {
          decision: Some("keep".into()),
          answers: None,
          ..Default::default()
        },
        &criteria
      ),
      "an answer that was never given cannot be contradicted"
    );
    assert!(
      !overruled_by_a_hand(
        &Record {
          decision: None,
          answers: Some("{\"blur\":0.95}".into()),
          ..Default::default()
        },
        &criteria
      ),
      "a rule that placed a photo is not a decision a person could overrule"
    );
    // A reply that cannot be read says something about the read, which is the
    // same rule that keeps `check` from calling an unreadable file an unstamped
    // one: it warns about nothing rather than about the wrong thing.
    assert!(!overruled_by_a_hand(
      &decided("keep", "{not json"),
      &criteria
    ));
  }

  /// `--re-ask --no-decide` is not "re-encode everything without asking": the run
  /// would have no judge, so every placed photo would be re-encoded, moved to
  /// `review/`, and rewritten with no decision and no answers. Refusing the pair at
  /// startup costs one line; living with it costs the record of why every photo is
  /// where it is.
  #[test]
  fn re_asking_and_not_deciding_is_refused_before_anything_moves() {
    let src = TempDir::new("src");
    let state = TempDir::new("state");
    let s = src.0.join("s");
    std::fs::create_dir_all(&s).unwrap();
    let cfg = Config {
      paths: Paths {
        sources: vec![s.clone()],
        final_dir: Some(s.join("f")),
        review: Some(s.join("r")),
        exclude: Some(s.join("x")),
        errors: None,
      },
      ..Default::default()
    };
    let db = state.0.join("db.sqlite3");
    let err = run(
      &cfg,
      Options {
        no_decide: true,
        re_ask: true,
        ..OFF
      },
      &db,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("--re-ask"), "{err}");
    assert!(
      !db.exists(),
      "refused before the manifest is opened, not midway through a rewrite"
    );
  }

  /// Ingest settles the occasions on the way out, so there is no second command
  /// to remember: photos placed in one afternoon become one session, and a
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

    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();

    let m = Manifest::open(&fx.db).unwrap();
    let list = m
      .sessions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap();
    assert_eq!(
      (list.placed, list.grouped, list.sessions.len()),
      (2, 2, 1),
      "the two placed photos are one session; the exact duplicate has no capture \
       time of its own to group by"
    );
    assert_eq!(list.sessions[0].photos, 2);

    // Dragging one out of the library is a run with nothing to *process*, which
    // is the path most likely to forget the refresh: the folders still changed,
    // and the session has to notice.
    move_to(&out_path_of(&fx, "b.jpg"), &fx.x);
    let summary = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(summary.todo, 0, "nothing to re-encode here");
    let m = Manifest::open(&fx.db).unwrap();
    let list = m
      .sessions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap();
    assert_eq!(
      (list.placed, list.grouped, list.sessions.len()),
      (1, 0, 0),
      "the vetoed photo left its session, and one photo is not an occasion"
    );
  }

  /// `--describe` needs the model that writes, which is not the one that decides:
  /// d1-2B reads a probability off one token and has no generative head to answer
  /// with. Refused at startup, before a single photo is touched, because the
  /// alternative is one failure per keeper at the end of a long run.
  #[test]
  fn describing_without_a_description_model_is_refused_up_front() {
    let fx = Fixture::new("no-describe-model");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config(); // `[describe].url` unset, as it is by default
    let err = run(&cfg, DESCRIBING, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[describe].url"), "{err}");
    assert!(
      !fx.db.exists(),
      "refused before the manifest is opened, not after the work"
    );
    // The same config without the flag is an ordinary run: a library is not
    // captioned unless someone asks, and does not need a second model to be
    // ingestable at all.
    assert_eq!(
      run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap().placed,
      1
    );
  }

  /// The dry run is how you find out what the overnight pass will cost, so it
  /// has to ask nothing of a model that is not there: no queue worked, no
  /// request sent, no row written. The url below points at a port with nothing
  /// behind it on purpose — in a real run that is fatal, and here it must be
  /// invisible.
  #[test]
  fn a_dry_run_prices_the_caption_pass_without_running_it() {
    let fx = Fixture::new("describe-dry-run");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    move_to(&out_path_of(&fx, "a.jpg"), &fx.f);
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    // There is one keeper with no caption now, so the pass has real work to
    // skip rather than an empty queue to appear to skip.
    let mut cfg = cfg.clone();
    cfg.describe.url = Some("http://127.0.0.1:1".into());

    assert_eq!(
      run(&cfg, PRICING_DESCRIBING, &fx.db).unwrap().todo,
      0
    );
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
    run(&fx.config(), PRICING_DESCRIBING, &fx.db).unwrap();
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
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    // Accept it the way a human does — the JPEG moves to `final/`, and the next
    // run reads the folder and calls it a keeper.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.f);
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    let m = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      m.caption_counts().unwrap().keepers,
      1,
      "the folder move is what made it a keeper"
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
    let again = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(again.todo, 1, "a changed file is reprocessed");
    assert_eq!(again.placed, 1);

    // Nothing decided it this time, so it waits in the queue again — accept it
    // once more and the caption is exactly where it was.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.f);
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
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
  /// gone missing is not, whatever the manifest remembers.
  #[test]
  fn a_placed_row_whose_output_is_gone_is_live_again() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = Some("keep".into());
    placed.out_path = Some(
      "/definitely/not/there/20101031-090053_230e1387.jpg".into(),
    );
    assert!(needs_processing(Some(&placed), &found(1, 1), DECIDING));
    // Even a --no-decide run restores a file that went missing.
    assert!(needs_processing(
      Some(&placed),
      &found(1, 1),
      SKIPPING_DECISIONS
    ));
    // With the file present the same row is left alone.
    placed.out_path = None;
    assert!(!needs_processing(Some(&placed), &found(1, 1), DECIDING));
  }

  /// An exclusion is terminal: no pass places the photo again, not a retry and
  /// not a --no-decide run. That is what makes "no" mean no, and what makes
  /// deleting from `exclude/` stick.
  #[test]
  fn an_excluded_photo_is_never_processed_again() {
    let excluded = row(Status::Excluded, 1, 1);
    for opts in [DECIDING, RETRYING, SKIPPING_DECISIONS] {
      assert!(!needs_processing(Some(&excluded), &found(1, 1), opts));
    }
  }

  /// The one routing rule the folders rest on. `exclude/` and `review/` both
  /// wait on a human, so the difference is not "decided or not" but "someone
  /// already said no" against "the question is still open".
  #[test]
  fn decisions_route_to_three_folders() {
    assert_eq!(place_for(Some(Decision::Keep)), Place::Final);
    assert_eq!(place_for(Some(Decision::Exclude)), Place::Exclude);
    assert_eq!(place_for(Some(Decision::Review)), Place::Review);
    assert_eq!(place_for(None), Place::Review);
  }

  /// Files recorded as unsupported by a build without HEIC should be retried
  /// once the feature is compiled in, and left alone while it is not.
  #[test]
  fn unsupported_files_are_retried_only_when_this_build_can_read_them(
  ) {
    assert_eq!(
      needs_processing(
        Some(&row(Status::Unsupported, 1, 1)),
        &found(1, 1),
        DECIDING
      ),
      heic_supported()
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

    let summary = run(&cfg, DECIDING, &fx.db).unwrap();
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
    let again = run(&cfg, DECIDING, &fx.db).unwrap();
    assert_eq!(again.todo, 0);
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
    assert_eq!(
      run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap().too_small,
      1
    );

    make_jpeg_sized(&fx.s.join("big.jpg"), 0, 96);
    let summary = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(summary.dup_near, 0, "the thumbnail is not a keeper");
    assert_eq!(summary.placed, 1);
    assert_eq!(std::fs::read_dir(&fx.r).unwrap().count(), 1);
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

    /// A source this build cannot decode: a RAW in a build without the feature.
    ///
    /// It is a *photo* as far as the walk is concerned and an error as far as the
    /// pipeline is, which is the only way to test that a file nobody can read costs
    /// a run one row and nothing else — no encode, no model call, no stop.
    fn undecodable(&mut self, name: &str) -> &mut Self {
      std::fs::write(
        self.fx.s.join(name),
        b"a RAW file wearing an extension",
      )
      .unwrap();
      self
    }

    /// Change what the model says about a photo already in the library, without
    /// touching the file: `--re-ask` is about the answer moving, not the photo.
    fn say(
      &mut self,
      name: &str,
      answers: &'static [(&'static str, f64)],
    ) {
      let mut photos = self.photos.lock().unwrap();
      let (_, verdict) = photos.get_mut(name).expect("a known photo");
      *verdict = Verdict::Say(answers);
    }

    /// The config this library is configured for: four folders, one worker, and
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

    /// The same run with a description model in the room too: `--describe`,
    /// driven by whatever the scenario wants said about whatever the pass asks.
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
            Ok(Answers::named(answers))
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
      for (dir, folder) in [
        (&self.fx.f, "final"),
        (&self.fx.r, "review"),
        (&self.fx.x, "exclude"),
        (&self.fx.e, "errors"),
      ] {
        if parent == dir.as_path() {
          return folder;
        }
      }
      panic!("{} is in none of the four folders", out);
    }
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
  /// in and a folder comes out. A keeper, an answer inside the band, and two on
  /// the exclusion list, in one run, judged by one model.
  #[test]
  fn an_answer_is_what_puts_a_photo_in_a_folder() {
    let mut sc = Scenario::new();
    sc.photo("portrait.jpg", Verdict::Say(KEEP));
    sc.photo("wobbly.jpg", Verdict::Say(UNSURE));
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    sc.photo("receipt.jpg", Verdict::Say(RECEIPT));
    let cfg = sc.config();

    let summary = sc.run(&cfg, DECIDING).unwrap();
    assert_eq!(
      (
        summary.placed,
        summary.keep,
        summary.review,
        summary.exclude
      ),
      (4, 1, 1, 2)
    );
    assert_eq!(
      sc.asked(),
      4,
      "every photo that reached the library was asked"
    );
    assert_eq!(sc.landed_in("portrait.jpg"), "final");
    assert_eq!(sc.landed_in("wobbly.jpg"), "review");
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    assert_eq!(sc.landed_in("receipt.jpg"), "exclude");
    // One file per photo, in the pile the folders are for: the folders are what a
    // human reads, so a stray file is as wrong as a missing one.
    assert_eq!(listing(&sc.fx.f).len(), 1);
    assert_eq!(listing(&sc.fx.r).len(), 1);
    assert_eq!(listing(&sc.fx.x).len(), 2);

    // And the row agrees with the folder, in the words `review` prints. An
    // exclusion is terminal the moment it is written, so it is a status of its
    // own and not merely `placed` with a decision on it.
    let row = sc.row("blur.jpg");
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("exclude"));
    assert_eq!(
      decide::explain(
        row.decision.as_deref(),
        row
          .answers
          .as_deref()
          .and_then(decide::Answers::from_json)
          .as_ref(),
        &cfg.model.criteria(),
      )
      .as_deref(),
      Some("exclude(blur)"),
      "an exclusion names the question that objected, derived from the stored \
       probabilities rather than recorded beside them"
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

    let summary = sc.run(&cfg, DECIDING).unwrap();
    assert_eq!(
      (summary.exclude, summary.too_small, summary.placed),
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

  /// A question the model failed to answer is not a low score. Both go to a human
  /// — and the manifest keeps the *absence* as a `null`, because a review nobody
  /// can explain is a review nobody acts on.
  #[test]
  fn a_question_answered_with_no_probability_is_not_a_low_score() {
    let mut sc = Scenario::new();
    sc.photo("unreadable.jpg", Verdict::Say(NO_NUMBER));
    sc.photo("sharp.jpg", Verdict::Say(&[("blur", 0.05)]));
    let cfg = sc.config();

    let summary = sc.run(&cfg, DECIDING).unwrap();
    assert_eq!(
      (summary.review, summary.keep, summary.exclude),
      (1, 1, 0),
      "no number asks a human; a confident no is a keeper"
    );
    assert_eq!(sc.landed_in("unreadable.jpg"), "review");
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
    sc.run(&cfg, DECIDING).unwrap();
    assert_eq!(sc.landed_in("may.jpg"), "exclude");

    // What a person does with a file manager, and the run that reads it.
    let out = PathBuf::from(sc.row("may.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.f);
    sc.run(&cfg, DECIDING).unwrap();

    let kept = sc.row("may.jpg");
    assert_eq!(sc.landed_in("may.jpg"), "final");
    assert_eq!(kept.decision.as_deref(), Some("keep"));
    assert_eq!(
      kept.answers.as_deref(),
      Some("{\"blur\":0.95}"),
      "the model's word survives the overrule, so the two can be shown apart"
    );
    // Nothing was re-encoded to settle it either: the file the run moved is the
    // file the row points at, which is the whole reason accepting a pile is free.
    assert_eq!(
      sc.run(&cfg, DECIDING).unwrap().todo,
      0,
      "an accepted photo is finished work, not a row waiting to be re-made"
    );
  }

  /// What `--re-ask` does to that same overrule, written down because the plan
  /// claimed the opposite and the code says otherwise.
  ///
  /// A re-ask revisits every *placed* photo, and the audit has already made an
  /// accepted photo a placed one, so the model gets the last word and the photo
  /// goes back to `exclude/`. Kept, not fixed: the flag's own reason to exist is a
  /// library whose stored answers were recorded under settings that have changed,
  /// and "the row's decision disagrees with its answers" — the only signal a row
  /// carries — is exactly what *that* looks like too. Refusing to re-ask would
  /// break the flag to save a rescue nobody asked about. What it has instead is
  /// `overruled_by_a_hand`: the run counts those photos and says so before it
  /// spends the afternoon, and `--dry-run` says it too.
  #[test]
  fn re_asking_hands_the_last_word_back_to_the_model() {
    let mut sc = Scenario::new();
    sc.photo("may.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, DECIDING).unwrap();
    let out = PathBuf::from(sc.row("may.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.f);
    sc.run(&cfg, DECIDING).unwrap();
    assert_eq!(sc.landed_in("may.jpg"), "final");
    // Both halves of the warning's condition, in order: the settled overrule is
    // the thing at risk, and the re-ask is what spends it.
    let criteria = cfg.model.criteria();
    assert!(
      overruled_by_a_hand(&sc.row("may.jpg"), &criteria),
      "keep over a 0.95 blur is the disagreement `--re-ask` counts and warns about"
    );

    sc.run(&cfg, RE_ASKING).unwrap();
    assert_eq!(
      sc.landed_in("may.jpg"),
      "exclude",
      "a photo the model called a blur and a person kept goes back out on a \
       re-ask — see this test's comment"
    );
    assert!(
      !overruled_by_a_hand(&sc.row("may.jpg"), &criteria),
      "and the evidence of the overrule is gone with it: decision and answers \
       agree again, so no later reader can tell the two apart"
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

    let summary = sc.run(&cfg, DECIDING).unwrap();
    assert_eq!((summary.too_small, summary.keep), (1, 1));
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

    let summary = sc.run(&cfg, DECIDING).unwrap();
    assert_eq!(summary.errors, 2, "both were asked and both failed");
    assert_eq!(
      summary.dup_exact, 0,
      "the second was not filed as a duplicate of a photo that was never placed"
    );
    assert_eq!(summary.placed, 0);
    assert_eq!(sc.landed_in("a.jpg"), "errors");
    assert_eq!(sc.landed_in("b.jpg"), "errors");
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.r).len()),
      (0, 0),
      "a failure leaves nothing in the library's folders"
    );
    // Both rows own the copy they left behind, which is what lets a later success
    // clear it: an unowned JPEG in `errors/` is a file nobody can account for.
    assert_eq!(summary.error_jpegs, 2);
    for name in ["a.jpg", "b.jpg"] {
      let row = sc.row(name);
      assert_eq!(row.status, Status::Error);
      assert!(
        row.out_path.is_some(),
        "{name} converted, so its JPEG is where a human can look at it"
      );
    }
    assert_eq!(
      sc.asked(),
      2,
      "and neither was skipped as a duplicate"
    );
  }

  /// Retrying one of those is what the error row is for: `--retry-errors` gets the
  /// photo placed for real once the model answers, and the copy it was holding
  /// goes away.
  #[test]
  fn a_judge_that_starts_answering_finishes_the_job() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Dead);
    let cfg = sc.config();
    assert_eq!(sc.run(&cfg, DECIDING).unwrap().errors, 1);

    sc.say("a.jpg", KEEP);
    let retried = sc.run(&cfg, RETRYING).unwrap();
    assert_eq!(retried.placed, 1);
    assert_eq!(sc.landed_in("a.jpg"), "final");
    assert_eq!(
      listing(&sc.fx.e).len(),
      0,
      "the copy held for a human is removed once the photo is placed"
    );
  }

  /// The answers are written into the JPEG as well as the row, and `--re-ask`
  /// moves both. That is the whole point of the packet: it is what `rebuild` reads
  /// back when the manifest is gone, so a stale packet is a stale library.
  #[test]
  fn answers_reach_the_jpeg_and_re_ask_overwrites_them() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();
    sc.run(&cfg, DECIDING).unwrap();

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
    let again = sc.run(&cfg, DECIDING).unwrap();
    assert_eq!(
      again.todo, 0,
      "a decided photo is not reopened by an ordinary run"
    );

    let asked = sc.run(&cfg, RE_ASKING).unwrap();
    assert_eq!(
      asked.todo, 1,
      "--re-ask is how a changed answer reaches a library"
    );
    assert_eq!(sc.landed_in("a.jpg"), "exclude");
    let second = packet(&sc);
    assert!(second.contains("blur"), "{second}");
    assert!(
      !second.contains("portrait"),
      "the answers it wrote are overwritten, not appended to: {second}"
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

    let writer = FakeWriter::new(|_, prompt| {
      let jpeg = prompt.jpeg().expect(
        "a caption is written about a photo, not a paragraph",
      );
      let mode = mode_of(jpeg);
      Ok(format!("ALT: caption number {mode}\nLANDMARK: none"))
    });
    sc.judged(
      &cfg,
      Options {
        captions: Captions::Missing,
        ..DECIDING
      },
      Some(&writer),
    )
    .unwrap();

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

    // And on the row, which is what the next `--describe` resumes from — the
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
    let rev = TempDir::new("rev");
    let exc = TempDir::new("exc");
    let state = TempDir::new("state");

    let s = src.0.join("s");
    let f = fin.0.join("f");
    let r = rev.0.join("r");
    let x = exc.0.join("x");
    std::fs::create_dir_all(&s).unwrap();

    make_jpeg(&s.join("a.jpg"), 0);
    make_jpeg(&s.join("b.jpg"), 0); // byte-identical to a.jpg -> dup_exact
    make_jpeg(&s.join("c.jpg"), 1); // distinct -> placed

    let mut cfg = Config {
      paths: Paths {
        sources: vec![s.clone()],
        final_dir: Some(f.clone()),
        review: Some(r.clone()),
        exclude: Some(x.clone()),
        errors: None,
      },
      ..Default::default()
    };
    cfg.output.long_side = 32; // force a resize from 96px
    cfg.output.min_long_side = 0; // test images are smaller than any sane floor
    let db = state.0.join("db.sqlite3");

    // The dry run must not populate the output dirs.
    std::fs::create_dir_all(&f).unwrap();
    std::fs::create_dir_all(&r).unwrap();

    // Dry run touches nothing.
    let dry = run(
      &cfg,
      Options {
        dry_run: true,
        no_decide: true,
        ..OFF
      },
      &db,
    )
    .unwrap();
    assert_eq!(dry.scanned, 3);
    assert_eq!(dry.todo, 3);
    assert_eq!(dry.placed, 0);
    assert!(std::fs::read_dir(&f).unwrap().next().is_none());

    let summary = run(&cfg, SKIPPING_DECISIONS, &db).unwrap();
    assert_eq!(summary.scanned, 3);
    assert_eq!(summary.placed, 2, "a (or b) and c should be placed");
    assert_eq!(
      summary.dup_exact, 1,
      "the byte-identical copy is skipped"
    );

    // Nothing was decided, so nothing belongs in the keeper folder: the two
    // converted photos wait in review/ until a run with a model decides.
    let placed: Vec<_> = std::fs::read_dir(&r)
      .unwrap()
      .map(|e| e.unwrap().path())
      .collect();
    assert_eq!(placed.len(), 2);
    assert!(
      std::fs::read_dir(&f).unwrap().next().is_none(),
      "final/ holds keepers only"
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
    let again = run(&cfg, SKIPPING_DECISIONS, &db).unwrap();
    assert_eq!(again.todo, 0, "second run should find nothing new");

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
    r: PathBuf,
    x: PathBuf,
    e: PathBuf,
    db: PathBuf,
    // Held so the folders survive the test body.
    _dirs: (TempDir, TempDir, TempDir, TempDir, TempDir, TempDir),
  }

  impl Fixture {
    fn new(tag: &str) -> Self {
      let src = TempDir::new(&format!("{tag}-src"));
      let fin = TempDir::new(&format!("{tag}-fin"));
      let rev = TempDir::new(&format!("{tag}-rev"));
      let exc = TempDir::new(&format!("{tag}-exc"));
      let err = TempDir::new(&format!("{tag}-err"));
      let state = TempDir::new(&format!("{tag}-state"));
      let s = src.0.join("s");
      let f = fin.0.join("f");
      let r = rev.0.join("r");
      let x = exc.0.join("x");
      let e = err.0.join("e");
      for d in [&s, &f, &r, &x, &e] {
        std::fs::create_dir_all(d).unwrap();
      }
      Self {
        // `run` canonicalizes the source, and so must we to look rows up.
        s: std::fs::canonicalize(&s).unwrap(),
        f,
        r,
        x: std::fs::canonicalize(&x).unwrap(),
        e: std::fs::canonicalize(&e).unwrap(),
        db: state.0.join("db.sqlite3"),
        _dirs: (src, fin, rev, exc, err, state),
      }
    }

    fn config(&self) -> Config {
      let mut cfg = Config {
        paths: Paths {
          sources: vec![self.s.clone()],
          final_dir: Some(self.f.clone()),
          review: Some(self.r.clone()),
          exclude: Some(self.x.clone()),
          errors: Some(self.e.clone()),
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

    let summary = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(summary.scanned, 3);
    assert_eq!(
      summary.dup_exact, 1,
      "the copy on the other drive is the same photo"
    );
    assert_eq!(summary.placed, 2);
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

    let summary = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(summary.scanned, 2, "each photo is discovered once");
    assert_eq!(summary.dup_exact, 0);
    assert_eq!(summary.placed, 2);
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
    assert_eq!(
      run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap().placed,
      1
    );

    // The second drive goes away mid-life; the first keeps working.
    drop(keep);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let summary = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(
      summary.placed, 1,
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
    assert_eq!(
      run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap().placed,
      1
    );

    // Unmounted: the folder is still there, with nothing in it.
    std::fs::remove_file(s2.join("a.jpg")).unwrap();
    make_jpeg(&fx.s.join("b.jpg"), 1); // something new on the root that is there

    let summary = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(summary.placed, 1);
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

    let summary = run(&cfg, DECIDING, &fx.db).unwrap();
    assert_eq!(summary.errors, 2, "both should be retried and fail");
    assert_eq!(
      summary.dup_exact, 0,
      "b must not be filed as a duplicate of a failure"
    );
    assert_eq!(summary.placed, 0);
    assert!(std::fs::read_dir(&fx.f).unwrap().next().is_none());
    assert!(std::fs::read_dir(&fx.r).unwrap().next().is_none());
    assert!(
            std::fs::read_dir(&fx.e).unwrap().next().is_none(),
            "files that cannot be decoded were never converted, so there is nothing to keep"
        );
  }

  /// A rerun that fails must not take away the JPEG the previous run placed.
  #[test]
  fn a_failed_rerun_keeps_the_previous_output() {
    let fx = Fixture::new("keepy");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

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
    let summary = run(&cfg, DECIDING, &fx.db).unwrap();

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
    assert!(
            std::fs::read_dir(&fx.e).unwrap().next().is_none(),
            "the photo already has an output to look at; do not keep a second copy"
        );
  }

  /// A photo that converts but cannot be decided keeps its JPEG in the errors
  /// folder: a human can open the photo the server choked on instead of
  /// reading an error string. The row points at that copy, so the next
  /// attempt that gets further clears it away.
  #[test]
  fn a_failed_decision_keeps_the_jpeg_in_the_errors_folder() {
    let fx = Fixture::new("keepjpeg");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.model.url = Some("http://127.0.0.1:1".into()); // nothing listens there

    let failed = run(&cfg, DECIDING, &fx.db).unwrap();
    assert_eq!(failed.errors, 1);
    assert_eq!(failed.error_jpegs, 1);

    let kept: Vec<PathBuf> = std::fs::read_dir(&fx.e)
      .unwrap()
      .map(|e| e.unwrap().path())
      .collect();
    assert_eq!(kept.len(), 1, "the converted JPEG is kept, not lost");
    image::load_from_memory(&std::fs::read(&kept[0]).unwrap())
      .expect("the kept file is a readable JPEG");

    let m = Manifest::open(&fx.db).unwrap();
    let key = fx.s.join("a.jpg").to_string_lossy().into_owned();
    let row = m.get(&key).unwrap().expect("row for a.jpg");
    assert_eq!(row.status, Status::Error);
    assert_eq!(
      row.out_path.as_deref(),
      kept[0].to_str(),
      "the row owns the kept copy, otherwise nobody can clean it up"
    );
    assert!(std::fs::read_dir(&fx.r).unwrap().next().is_none());

    // Retrying without the model gets the photo placed for real, and the
    // copy it was holding goes away.
    let retried = run(
      &cfg,
      Options {
        retry_errors: true,
        no_decide: true,
        ..OFF
      },
      &fx.db,
    )
    .unwrap();
    assert_eq!(retried.placed, 1);
    assert_eq!(std::fs::read_dir(&fx.r).unwrap().count(), 1);
    assert!(
      std::fs::read_dir(&fx.e).unwrap().next().is_none(),
      "the kept copy should be removed once the photo is placed"
    );
  }

  /// A placed photo whose JPEG was deleted or moved by hand is invisible to
  /// the manifest: "placed" is terminal, so without statting the output the
  /// file is gone for good and every run cheerfully reports nothing to do.
  #[test]
  fn a_vanished_output_is_placed_again() {
    let fx = Fixture::new("vanish");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    assert_eq!(
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db)
        .unwrap()
        .placed,
      1
    );

    let m = Manifest::open(&fx.db).unwrap();
    let key = fx.s.join("a.jpg").to_string_lossy().into_owned();
    let out = m.get(&key).unwrap().unwrap().out_path.unwrap();
    std::fs::remove_file(&out).unwrap();

    let again =
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(
      again.todo, 1,
      "the row is live again now that the file is gone"
    );
    assert_eq!(again.placed, 1);
    assert!(
      Path::new(&out).exists(),
      "the name it owns is reused: {out}"
    );
  }

  /// The key a row is filed under.
  fn key(fx: &Fixture, name: &str) -> String {
    fx.s.join(name).to_string_lossy().into_owned()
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
  /// `--re-ask` still re-encodes: an operator who asked for a new decision is not
  /// answered by a matching hash.
  #[test]
  fn touching_a_source_re_keys_it_rather_than_re_encoding_it() {
    let fx = Fixture::new("touched");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    let out = out_path_of(&fx, "a.jpg");
    let bytes = std::fs::read(&out).unwrap();

    touch(&fx.s.join("a.jpg"), 1_700_000_000);
    let again =
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    assert_eq!(
      again.todo, 1,
      "the cache key did move, so it was looked at"
    );
    assert_eq!(
      again.placed, 0,
      "and the content hash answered for it"
    );
    assert_eq!(
      again.dup_exact, 0,
      "which is not the same as being a duplicate"
    );
    assert_eq!(again.retouched, 1, "{}", again.todo);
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
    assert_eq!(
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap().todo,
      0
    );
  }

  /// Rule 2: a renamed parent directory is a rename, not a loss.
  ///
  /// Before the cascade this was the silent one. The source arrived at a new path with
  /// the same bytes, the dedup index answered to the row under the *old* path, the
  /// photo was filed `dup_exact` of it, `mark_gone` then retired that row — and the
  /// JPEG in the output folder was left owned by a `gone` row: missing from `stats`,
  /// `occasions` and `grep`, visible in `check` only as a file nobody claims, and
  /// unrecoverable with `--re-ask` because a duplicate row is terminal.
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
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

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
    let again =
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    assert_eq!(
      again.renamed, 2,
      "the keeper moved, and so did the copy that shared its bytes"
    );
    assert_eq!(again.placed, 0, "and no JPEG was written for either");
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
    // already written in, which is step 2's rule and not this pass's to bend.
    assert_eq!(again.restamped, 1);
    let in_file =
      provenance::from_exif(&std::fs::read(&out).unwrap())
        .unwrap()
        .expect("the keeper carries a packet");
    assert_eq!(
      in_file.identity,
      IdentityForm::Name.identity(
        &salt_of(&fx.db),
        Path::new(&key(
          &fx,
          "example-event-b/a.jpg"
        ))
      )
    );
    // And the cluster still stands: the duplicate's `near_of` followed the rename, so
    // the pass finds its keeper instead of reporting the pair as ownerless.
    let pass =
      cluster::refresh(&m, IdentityForm::Name, &salt_of(&fx.db))
        .unwrap();
    assert_eq!(pass.orphaned, 0, "{}", pass.line());

    // The sentence the operator gets for free: after the run that renamed everything,
    // the audit has nothing to complain about.
    let report = check(&fx.config(), &fx.db).unwrap();
    assert!(report.is_empty(), "{report:#?}");
  }

  /// A moved photo whose only row is a failure still follows its source, and then
  /// gets the JPEG it owes.
  ///
  /// This is the third route to the outcome rule 2 exists to remove, and the one an
  /// earlier version of the rule left open by insisting a row be *finished* before it
  /// could be moved: a row that owns no JPEG had nothing to show and stayed put, while
  /// the dedup index answered for its bytes with that very row — so the photo was filed
  /// `dup_exact` of a row `mark_gone` retired a moment later, and duplicate rows are
  /// terminal. `[paths].errors` is optional and unset by default, so "a failure with no
  /// JPEG" is the ordinary shape of a failure, not an exotic one.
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
    // The default: a failure leaves no file behind, so the row ends up owning nothing.
    cfg.paths.errors = None;
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    let out = out_path_of(&fx, "example-event-a/a.jpg");
    let sha = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .unwrap()
      .sha256
      .expect("a placed photo has a sha");

    // A hand deletes the JPEG and the model is unreachable: the row is now an `error`
    // with no file to show for itself.
    std::fs::remove_file(&out).unwrap();
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let failed = run(&cfg, DECIDING, &fx.db).unwrap();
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
    let mut fixed = fx.config();
    fixed.paths.errors = None;
    let again = run(&fixed, SKIPPING_DECISIONS, &fx.db).unwrap();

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
      again.placed, 1,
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
    // The `check` the operator would run next has nothing to say: the row is under
    // the source's new path, the JPEG it owns is on disk, and the packet inside it
    // was written from that source.
    let report = check(&fx.config(), &fx.db).unwrap();
    assert!(report.is_empty(), "{report:#?}");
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
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();

    // The share goes quiet — the mountpoint is there and nothing is on it — and the
    // same bytes turn up under the drive that is mounted.
    let bytes = std::fs::read(share.join("a.jpg")).unwrap();
    std::fs::remove_file(share.join("a.jpg")).unwrap();
    std::fs::write(fx.s.join("a.jpg"), &bytes).unwrap();

    let again = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(again.renamed, 0, "an unread root proves nothing");
    assert_eq!(again.gone, 0, "and it retires nothing either");
    assert_eq!(
      again.placed + again.dup_exact,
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
    assert_eq!(
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db)
        .unwrap()
        .placed,
      2
    );

    move_to(&out_path_of(&fx, "a.jpg"), &fx.f);
    move_to(&out_path_of(&fx, "b.jpg"), &fx.x);

    let again =
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(
      again.todo, 0,
      "triaged photos must not be processed again"
    );
    assert_eq!(again.placed, 0);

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
            None,
            "nothing had decided b, so dropping it into exclude/ is the first call"
        );

    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(&fx.x).unwrap().count(), 1);
    assert!(
      std::fs::read_dir(&fx.r).unwrap().next().is_none(),
      "the moved photos were not written twice"
    );
  }

  /// Every folder is a gesture, and the gestures are reversible: a keeper can
  /// be sent back to the queue, and an exclusion can be undone by moving the
  /// file back where it came from.
  #[test]
  fn folder_moves_are_reversible() {
    let fx = Fixture::new("reverse");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    let a = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();

    move_to(&out_path_of(&fx, "a.jpg"), &fx.f);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(
      m.get(&a).unwrap().unwrap().decision.as_deref(),
      Some("keep")
    );

    move_to(&out_path_of(&fx, "a.jpg"), &fx.r);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    let reopened = m.get(&a).unwrap().unwrap();
    assert_eq!(reopened.decision.as_deref(), Some("review"));
    assert_eq!(reopened.status, Status::Placed);

    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    let vetoed = m.get(&a).unwrap().unwrap();
    assert_eq!(vetoed.status, Status::Excluded);
    assert_eq!(
            vetoed.decision.as_deref(),
            Some("review"),
            "out of the library, and the manifest still says who had second thoughts"
        );

    move_to(&out_path_of(&fx, "a.jpg"), &fx.r);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    let undone = m.get(&a).unwrap().unwrap();
    assert_eq!(undone.status, Status::Placed);
    // Back to undecided, so the next run with a model asks about it again
    // rather than the row sitting in review/ with an opinion nobody shares.
    assert_eq!(undone.decision.as_deref(), None);
    assert_eq!(std::fs::read_dir(&fx.r).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(&fx.x).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 0);
  }

  /// An exclusion is about the contents, so it outlives the JPEG: `exclude/`
  /// can be emptied to reclaim space and the no still stands. That is what
  /// makes deleting from that folder mean "confirmed", not "lost".
  #[test]
  fn a_deleted_exclusion_keeps_its_exclusion() {
    let fx = Fixture::new("exclude-gone");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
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

    std::fs::remove_file(out_path_of(&fx, "a.jpg")).unwrap();
    let again =
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    assert_eq!(
      again.todo, 0,
      "an exclusion is terminal, file or no file"
    );
    assert_eq!(
      Manifest::open(&fx.db)
        .unwrap()
        .get(&a)
        .unwrap()
        .unwrap()
        .status,
      Status::Excluded
    );
    assert!(std::fs::read_dir(&fx.r).unwrap().next().is_none());
    assert!(std::fs::read_dir(&fx.f).unwrap().next().is_none());
  }

  /// `check` reads only: it reports the moves `ingest` would apply, the files
  /// it would re-create, and files with no row behind them.
  #[test]
  fn check_reports_what_the_folders_say() {
    let fx = Fixture::new("check");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    let clean = check(&fx.config(), &fx.db).unwrap();
    assert!(
      clean.is_empty(),
      "a fresh library has nothing to report"
    );

    move_to(&out_path_of(&fx, "a.jpg"), &fx.f);
    std::fs::remove_file(out_path_of(&fx, "b.jpg")).unwrap();
    make_jpeg(&fx.f.join("stray.jpg"), 1); // no row: hand-copied in

    let report = check(&fx.config(), &fx.db).unwrap();
    assert_eq!(report.audit.count(MoveKind::Accept), 1);
    assert_eq!(report.audit.missing, vec![key(&fx, "b.jpg")]);
    assert_eq!(report.audit.orphans, vec![fx.f.join("stray.jpg")]);
    // Reading the audit must not have changed any row.
    let a = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(a.decision, None, "check applies nothing");
  }

  /// The comparison a filename cannot make. A keeper's name carries the capture
  /// second and 32 bits of the perceptual hash, so a file swapped in by hand has
  /// to be a photo that still hashes close enough to deserve the name it was
  /// given; `sha=` is what says whether it came from the source the row hashed,
  /// and that is a claim the name can never carry.
  #[test]
  fn check_flags_a_file_that_disagrees_with_its_row() {
    let fx = Fixture::new("check-sha");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    let clean = check(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      clean.origins.agreed, 2,
      "both keepers say what their rows say"
    );
    assert!(clean.origins.swaps.is_empty());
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

    let report = check(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      report.origins.swaps.len(),
      1,
      "{:?}",
      report.origins.swaps
    );
    let swap = &report.origins.swaps[0];
    assert_eq!(swap.out_path, a);
    assert_eq!(swap.src_path, key(&fx, "a.jpg"));
    assert_eq!(swap.fields, vec![Field::Sha]);
    assert_eq!(
      report.origins.agreed, 1,
      "the other keeper still agrees"
    );
    assert!(
      report.audit.is_empty(),
      "the folders themselves have nothing to complain about"
    );
    assert_eq!(
      row_sha(&fx, "a.jpg"),
      recorded,
      "`check` reports and never corrects"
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
  /// what config says now, so `check` reads a `name`-mode keeper against the row
  /// in `name` form even in a library whose config has since moved to `plain`.
  /// Reading the file under the form it does not use would report every file in
  /// the library as swapped.
  #[test]
  fn check_reads_a_file_in_the_form_the_file_is_in() {
    let fx = Fixture::new("check-identity");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    let mut cfg = fx.config();
    cfg.output.identity = IdentityForm::Plain;
    let report = check(&cfg, &fx.db).unwrap();
    assert!(
      report.origins.swaps.is_empty(),
      "the config moved on and the file did not, which is the design"
    );
    assert_eq!(report.origins.agreed, 1);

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
    let report = check(&cfg, &fx.db).unwrap();
    assert_eq!(report.origins.swaps.len(), 1);
    assert_eq!(report.origins.swaps[0].fields, vec![Field::Source]);
  }

  /// A file with no packet and a file that could not be read are different
  /// findings, and neither is the other: `Absent` is evidence about a photo, and
  /// `Unreadable` is evidence about the read.
  #[test]
  fn check_tells_an_unstamped_file_from_one_it_could_not_read() {
    let fx = Fixture::new("check-states");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    // `a`: a real JPEG, ours by name and stamped by nobody.
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    make_jpeg(&a, 0);
    // `b`: bytes that are not a JPEG at all.
    let b = PathBuf::from(out_path_of(&fx, "b.jpg"));
    std::fs::write(&b, b"a text file wearing a photo's name")
      .unwrap();

    let report = check(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      report.origins.unstamped,
      vec![a],
      "no packet, and the file said so"
    );
    assert_eq!(report.origins.unreadable.len(), 1);
    assert_eq!(report.origins.unreadable[0].out_path, b);
    assert!(
      !report.origins.unreadable[0].why.is_empty(),
      "the reason is what the operator acts on"
    );
    assert!(report.origins.swaps.is_empty());
    assert_eq!(report.origins.agreed, 0);
  }

  /// The row `mark_error` writes for a photo that has never been placed records
  /// the failure and no hashes, while the JPEG it leaves in `errors/` is stamped
  /// with both — deliberately, so a failed run's photos stay recognisable without
  /// a source tree. One side making a claim the other does not is not a
  /// disagreement, or every photo a model server was down for reads as a keeper
  /// swapped out from under its row: the finding that teaches an operator to
  /// ignore `check`.
  #[test]
  fn an_errored_photo_is_not_reported_as_a_swap() {
    let fx = Fixture::new("check-error");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    // A server that is not there: the conversion succeeds and only the decision
    // fails, which is the case that leaves both a bare row and a stamped JPEG.
    cfg.model.url = Some("http://127.0.0.1:1".into());

    let summary = run(&cfg, DECIDING, &fx.db).unwrap();
    assert_eq!((summary.errors, summary.error_jpegs), (1, 1));
    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Error);
    assert!(
      row.sha256.is_none() && row.phash.is_none(),
      "the row knows the failure and nothing else the file also claims"
    );

    let report = check(&cfg, &fx.db).unwrap();
    assert!(
      report.origins.swaps.is_empty(),
      "{:?}",
      report.origins.swaps
    );
    assert_eq!(
      report.origins.agreed, 1,
      "the copy in errors/ is still asked, and still answers for itself"
    );
    assert!(report.is_empty(), "{:?}", report.audit);
  }

  /// A `gone` row's JPEG, if it outlived the source, is a keeper no live row is
  /// standing behind: `audit` already calls it what it is, and the sweep neither
  /// asks it nor counts it as looked at.
  #[test]
  fn a_retired_rows_jpeg_is_left_out_of_the_sweep() {
    let fx = Fixture::new("check-gone");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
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

    let report = check(&fx.config(), &fx.db).unwrap();
    assert!(report.origins.swaps.is_empty());
    assert!(report.origins.unstamped.is_empty());
    assert!(report.origins.unreadable.is_empty());
    assert_eq!(
      report.origins.agreed, 0,
      "nothing was asked, and `agreed` says how many files were"
    );
  }

  /// The sweep pulls rows off one cursor, so what the threads hand back comes
  /// back ordered by timing; the sort at the end is what makes the same library
  /// print the same findings twice, which is the only way a `check` in a cron job
  /// is worth diffing against yesterday's.
  #[test]
  fn the_findings_come_back_in_one_order_whatever_the_threads_did() {
    let fx = Fixture::new("check-order");
    // Three keepers to put in an order. The generator only draws two distinct
    // pictures, so `[dedup].near = "keep"` is what lets a third source be placed
    // rather than filed as a burst member: this wants rows claiming files, not a
    // dedup exercise.
    let mut cfg = fx.config();
    cfg.dedup.near = NearPolicy::Keep;
    make_jpeg_sized(&fx.s.join("a.jpg"), 0, 96);
    make_jpeg_sized(&fx.s.join("b.jpg"), 1, 96);
    make_jpeg_sized(&fx.s.join("c.jpg"), 1, 100);
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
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
    let paths: Vec<PathBuf> = check(&cfg, &fx.db)
      .unwrap()
      .origins
      .swaps
      .into_iter()
      .map(|s| s.out_path)
      .collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths.len(), 3);
    assert_eq!(paths, sorted);
  }

  /// `check` names a row whose `status` this build cannot read, and reads the
  /// library as though it were not there.
  ///
  /// That second half is the finding's whole point, and it is what a defaulted
  /// status would have thrown away: an unreadable row read as `placed` would be
  /// weighed by `stats`, grouped by `occasions`, and — because the folders would
  /// then have an opinion to reconcile — *moved*. A row nobody can read is left
  /// for a human, and the one place a human looks is `check`.
  #[test]
  fn check_names_a_row_whose_status_it_cannot_read() {
    let fx = Fixture::new("unreadable-row");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    let unreadable = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();
    m.set_raw_status(&unreadable, "shelved");
    drop(m);

    let report = check(&cfg, &fx.db).unwrap();
    assert_eq!(report.unreadable_rows.len(), 1);
    assert_eq!(report.unreadable_rows[0].src_path, unreadable);
    assert_eq!(report.unreadable_rows[0].status, "shelved");
    assert!(!report.is_empty(), "a finding is a finding");
    // Nothing was moved, and nothing was claimed: the audit has no row to hang
    // either answer on.
    assert!(report.audit.moves.is_empty());
    assert!(report.audit.missing.is_empty());
    // The row's own file is reported as unclaimed, which is the same truth seen
    // from the folders. `check` prints both, in that order.
    assert_eq!(report.audit.orphans.len(), 1);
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
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    let unreadable = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();
    m.set_raw_status(&unreadable, "shelved");
    drop(m);
    make_jpeg(&fx.s.join("c.jpg"), 2);

    let summary = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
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
    let jpegs: usize = [&fx.f, &fx.r, &fx.x]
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

  #[test]
  fn sweep_removes_only_partial_files() {
    let dir = TempDir::new("sweep");
    let partial = dir.0.join("20240714-143022_deadbeef.jpg.part");
    let keeper = dir.0.join("keeper.jpg");
    std::fs::write(&partial, b"half a file").unwrap();
    std::fs::write(&keeper, b"a whole file").unwrap();

    sweep_parts(&dir.0);

    assert!(
      !partial.exists(),
      "a killed run's leftovers are cleared"
    );
    assert!(keeper.exists(), "finished output is untouched");
  }

  /// The point of step 1, end to end: the JPEG a run leaves in a folder says the
  /// same thing about its source as the row does, so the manifest is a copy of what
  /// the files say rather than the only place the facts live.
  #[test]
  fn a_placed_jpeg_carries_the_provenance_the_row_claims() {
    let fx = Fixture::new("stamped");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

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
    // Nothing decided this photo, so the file carries no answer — which is a
    // legitimate keeper and not a broken one.
    assert_eq!(prov.answers, None);
    // The default form: the basename in the clear, its folder as a digest of the
    // canonical spelling `roots()` produced — the same string `row.src_path` is.
    assert_eq!(
      prov.identity,
      Identity::Name {
        dir: dir_digest(&salt_of(&fx.db), &fx.s.to_string_lossy()),
        name: "a.jpg".into(),
      }
    );
  }

  /// The library's salt: the other half of every `dir=` digest, and the reason
  /// two runs of this binary over one folder agree with each other and nobody
  /// else does.
  fn salt_of(db: &Path) -> String {
    Manifest::open(db).unwrap().library().unwrap().salt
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
  /// The `sha=` is asserted across all three too, because that is the field that
  /// makes the other two optional — three files written under three forms of
  /// identity are still provably the same photo.
  #[test]
  fn each_identity_form_reaches_the_jpeg_written_under_it() {
    let mut sha = None;
    for form in
      [IdentityForm::Plain, IdentityForm::Name, IdentityForm::None]
    {
      let fx = Fixture::new(&format!("identity-{}", form.as_str()));
      make_jpeg(&fx.s.join("DSC_0412.jpg"), 0);
      let mut cfg = fx.config();
      cfg.output.identity = form;
      run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();

      let prov = prov_of(&fx, "DSC_0412.jpg");
      let expected = match form {
        IdentityForm::Plain => Identity::Plain(
          fx.s.join("DSC_0412.jpg").to_string_lossy().into_owned(),
        ),
        IdentityForm::Name => Identity::Name {
          dir: dir_digest(&salt_of(&fx.db), &fx.s.to_string_lossy()),
          name: "DSC_0412.jpg".into(),
        },
        IdentityForm::None => Identity::Content,
      };
      assert_eq!(prov.identity, expected, "`{}` mode", form.as_str());
      // Content is recorded whichever form the identity took, which is what
      // makes those forms a convenience rather than a record: three files
      // written under three different ideas of identity are the same photo.
      let this = prov.sha256.expect("`sha=` is always on");
      match sha.clone() {
        None => sha = Some(this),
        Some(first) => {
          assert_eq!(first, this, "three forms, one photo")
        }
      }
    }
  }

  /// A root spelled two ways is one root, and one digest.
  ///
  /// `roots()` canonicalizes once and the walk builds every path underneath that
  /// spelling, so `--source /tmp/x/s/./../s` keys the same rows and stamps the
  /// same `dir=` as the plain spelling. Digesting a freshly canonicalized path
  /// instead of trusting `roots()` is how two runs end up disagreeing about where
  /// a photo came from on macOS, where `/var` and `/private/var` are one folder
  /// with two spellings.
  #[test]
  fn a_root_spelled_two_ways_digests_to_one_dir() {
    let fx = Fixture::new("identity-spelling");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.paths.sources =
      vec![fx.s.join(".").join("..").join(fx.s.file_name().unwrap())];
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();

    // The row is keyed canonically — which is what `key` above has always
    // assumed — and the file agrees with the row rather than with the flag.
    assert!(Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .is_some());
    assert_eq!(
      prov_of(&fx, "a.jpg").identity,
      Identity::Name {
        dir: dir_digest(&salt_of(&fx.db), &fx.s.to_string_lossy()),
        name: "a.jpg".into(),
      }
    );
  }

  /// Both places a JPEG is written get stamped, including the copy left in the
  /// errors folder. That one matters most: it is the file that still exists after a
  /// failed run, so its identity and hashes have to come back out of it.
  #[test]
  fn the_errors_folder_copy_is_stamped_too() {
    let fx = Fixture::new("stamped-errors");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    // A server that is not there: the conversion succeeds and only the decision
    // fails, which is the case that keeps a JPEG behind.
    cfg.model.url = Some("http://127.0.0.1:1".into());

    let summary = run(&cfg, DECIDING, &fx.db).unwrap();
    assert_eq!((summary.errors, summary.error_jpegs), (1, 1));

    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Error);
    let kept =
      std::fs::read(row.out_path.expect("a JPEG of what failed"))
        .unwrap();
    let prov = provenance::from_exif(&kept)
      .unwrap()
      .expect("stamped like any other file");
    // The row records the failure and little else, so on this file the JPEG is
    // the richer record: it still knows the source's sha256, which is what makes
    // the next run recognise the photo without reading it again.
    let mut hasher = Sha256::new();
    hasher.update(&std::fs::read(fx.s.join("a.jpg")).unwrap());
    let source = provenance::hex(&hasher.finalize());
    assert_eq!(prov.sha256.as_deref(), Some(source.as_str()));
    assert!(
      prov.phash.is_some(),
      "and the hash that catches the next copy"
    );
    assert_eq!(
      prov.answers, None,
      "nothing was decided, so nothing was said"
    );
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

    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    let (keeper, dup) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    let names = names_in(&out);
    assert_eq!(names.len(), 1, "one copy, one name");
    assert!(
      names[0].starts_with(dup.sha256.as_deref().unwrap()),
      "the sha leads, because it is what still matches after a rename: {}",
      names[0]
    );
    let basename = Path::new(&dup.src_path)
      .file_name()
      .unwrap()
      .to_string_lossy()
      .into_owned();
    assert!(
      names[0].ends_with(&format!(";name={basename}")),
      "{}",
      names[0]
    );
  }

  /// A keeper whose JPEG was deleted by hand comes back as the keeper, not as a
  /// duplicate of its own copy.
  ///
  /// This is the second outcome step 6 removes, and the easier of the two to hit by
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
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    let (keeper, _) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    std::fs::remove_file(&out).unwrap();
    let again =
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    assert_eq!(
      again.placed, 1,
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
    // from nothing still names the source it stands for, which is the half of step 4
    // that has to survive a keeper being lost. Named in the `name` form the keeper is
    // written in — sha first, then its own digest and basename.
    let names = names_in(&out);
    let sha = dup.sha256.expect("the duplicate's sha");
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(
      names[0].starts_with(&sha) && names[0].ends_with("name=a.jpg"),
      "the keeper names the copy folded into it: {}",
      names[0]
    );
  }

  /// The two dedup indexes agree, which is what makes `--from-files` usable as a check
  /// on a manifest rather than only a way of working around one.
  ///
  /// A run that reads its index out of the JPEGs instead of the manifest has to pick
  /// the same work — here, none at all — because every entry the files hold is a fact
  /// the ingest itself wrote into them. Getting this wrong in either direction is loud:
  /// an index too small re-encodes the library, an index that names a source nobody
  /// stands behind files keepers as duplicates of nothing.
  #[test]
  fn the_index_read_from_the_files_picks_the_same_work() {
    let fx = Fixture::new("from-files");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("b.jpg")).unwrap();
    make_jpeg(&fx.s.join("c.jpg"), 1);
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    // The same library twice: once with the manifest's index, once with the index
    // read out of the JPEGs. Both answer "nothing to do", because every entry the
    // files hold is a fact the ingest wrote into them — and an index built from the
    // folders that came up short would re-encode keepers that are sitting right there.
    let normal =
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    let from_files = run(&fx.config(), FROM_FILES, &fx.db).unwrap();
    assert_eq!(
      (from_files.scanned, from_files.todo),
      (normal.scanned, normal.todo),
      "both indexes see the same library"
    );
    assert_eq!(
      (from_files.placed, from_files.dup_exact, from_files.errors),
      (0, 0, 0),
      "and not one keeper was re-encoded or filed against a row that is not there"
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
    run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

    let (keeper, _) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    let before = std::fs::read(&out).unwrap();

    let again =
      run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(again.todo, 0, "nothing to process");
    assert_eq!(
      std::fs::read(&out).unwrap(),
      before,
      "and nothing rewritten to say what it already said"
    );
  }

  /// Where the records live, spelled the way `export` spells it: the parent of
  /// `exclude/`, and not inside a folder whose contents get deleted on purpose.
  fn record(fx: &Fixture, name: &str) -> PathBuf {
    fx.x.parent().unwrap().join(name)
  }

  /// The three ways a photo can leave this run are three different outcomes in the
  /// folders, and only two of them have a JPEG to carry the story afterwards. So the
  /// record says one line for the exclusion and one for the failure, and nothing at
  /// all for the keeper — whose own file already says everything the line would.
  #[test]
  fn a_run_writes_the_decisions_no_keeper_carries() {
    let fx = Fixture::new("records");
    make_jpeg(&fx.s.join("keeper.jpg"), 0);
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 1, 40);
    std::fs::write(
      fx.s.join("broken.jpg"),
      b"a text file wearing a photo's name",
    )
    .unwrap();

    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    let summary = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!((summary.too_small, summary.errors), (1, 1));

    let text =
      std::fs::read_to_string(record(&fx, "decisions.tsv")).unwrap();
    let lines: Vec<&str> = text.lines().skip(2).collect();
    assert_eq!(lines.len(), 2, "one per row, no more: {lines:?}");
    assert!(
      lines.iter().any(|l| l.starts_with("excluded")
        && l.contains("too small: 40x40")),
      "the size floor's own words: {lines:?}"
    );
    // The failure carries its reason and no hashes, because it never got far
    // enough to have any — an empty cell is the truth, not a gap to paper over.
    let broken = lines
      .iter()
      .find(|l| l.starts_with("error"))
      .unwrap()
      .to_string();
    assert!(broken.contains("\t\t\t"), "no sha, no phash: {broken}");
    assert!(
      !text.contains("keeper.jpg"),
      "a keeper is not in this file: {text}"
    );
    // The identity column is spelled as config says *and* as the JPEG would spell
    // it, from the library's one salt, so one `grep` serves both.
    assert!(
      broken.contains("broken.jpg")
        && text.contains(&format!(
          "dir={};name=tiny.jpg",
          dir_digest(&salt_of(&fx.db), &fx.s.to_string_lossy())
        )),
      "{text}"
    );
    // And the other record exists too, empty of labels rather than missing.
    assert!(record(&fx, "occasions.tsv").exists());
  }

  /// The whole reason `decisions.tsv` exists: emptying `exclude/` is a gesture the
  /// README promises, and an exclusion has to survive the JPEG it was made about.
  /// The row stays put, and so does its line — byte for byte, because a record
  /// rewritten on a run that learned nothing moves the mtime of a file sitting beside
  /// the photos and pulls a backup across a library it had no reason to copy.
  #[test]
  fn an_exclusion_outlives_its_file_and_keeps_its_line() {
    let fx = Fixture::new("records-emptied");
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 0, 40);
    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();

    let path = record(&fx, "decisions.tsv");
    let first = std::fs::read_to_string(&path).unwrap();
    assert!(first.contains("tiny.jpg"));

    for entry in std::fs::read_dir(&fx.x).unwrap().flatten() {
      std::fs::remove_file(entry.path()).unwrap();
    }
    let again = run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();
    assert_eq!(again.too_small, 0, "the decision is terminal");

    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "tiny.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(
      std::fs::read_to_string(&path).unwrap(),
      first,
      "and the record did not move"
    );
  }

  /// `photo-collect export` and the end of a run go through one function, which is
  /// all "a rendering, so it cannot disagree" has to mean in order to be true — and
  /// it is what lets step 6's `rebuild` read this file instead of the database.
  ///
  /// `docs/plan-v3.md` phrases this as deleting the *manifest*; `export` renders the manifest,
  /// so what is deleted here is the record, and what is asserted is that the run's
  /// bytes and the command's bytes are the same bytes.
  #[test]
  fn a_record_written_without_a_run_matches_one_written_with_it() {
    let fx = Fixture::new("records-rendered");
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 0, 40);
    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    run(&cfg, SKIPPING_DECISIONS, &fx.db).unwrap();

    let m = Manifest::open(&fx.db).unwrap();
    let decisions = record(&fx, "decisions.tsv");
    let occasions = record(&fx, "occasions.tsv");
    let from_run = std::fs::read_to_string(&decisions).unwrap();

    std::fs::remove_file(&decisions).unwrap();
    let pass = export::write(&cfg, &m).unwrap();
    assert_eq!(
      std::fs::read_to_string(&decisions).unwrap(),
      from_run,
      "the command's bytes are the run's bytes"
    );
    assert!(
      pass.files.iter().any(|f| f.written && f.path == decisions),
      "the deleted one came back: {pass:?}"
    );
    assert!(
      pass.files.iter().all(|f| f.path != occasions || !f.written),
      "and the one that already said this was left alone: {pass:?}"
    );

    // A label is the one value in this database no pass can recompute, so it goes
    // out beside the photos rather than living only in `db.sqlite3`.
    m.set_name("20240615-180000", "Sample wedding").unwrap();
    m.set_suggestion("20240609-120233", "picnic, dog").unwrap();
    export::write(&cfg, &m).unwrap();
    let named = std::fs::read_to_string(&occasions).unwrap();
    assert!(named.contains("Sample wedding"), "{named}");
    assert!(named.contains("picnic, dog"), "{named}");
    assert!(
      export::write(&cfg, &m).unwrap().is_quiet(),
      "a third pass with nothing new to say writes nothing"
    );
  }

  /// A parent that cannot be written is a startup error naming the path, not a
  /// record that quietly stopped existing — and not one discovered after six hours
  /// and thirty thousand model calls. The manifest is not even opened.
  #[test]
  #[cfg(unix)]
  fn a_run_refuses_a_folder_it_cannot_write_the_record_to() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("records-readonly");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let parent = fx.x.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&parent, Permissions::from_mode(0o500))
      .unwrap();

    let outcome = run(&fx.config(), SKIPPING_DECISIONS, &fx.db);
    // Restored before the asserts below, so a failed assert does not leave a
    // folder `TempDir` cannot delete behind for the next test run to trip over.
    std::fs::set_permissions(&parent, Permissions::from_mode(0o700))
      .unwrap();

    let msg = format!(
      "{:#}",
      outcome
        .err()
        .expect("a read-only destination stops the run")
    );
    assert!(msg.contains("records cannot be written to"), "{msg}");
    assert!(msg.contains(&parent.display().to_string()), "{msg}");
    assert!(
      !fx.db.exists(),
      "refused before the manifest is opened, not midway"
    );
  }

  /// `--dry-run` promises to touch nothing, so it cannot also require somewhere to
  /// write: pricing a run against a destination that is read-only today is a thing
  /// worth being able to do.
  #[test]
  #[cfg(unix)]
  fn a_dry_run_needs_nowhere_to_write() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("records-dry");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let parent = fx.x.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&parent, Permissions::from_mode(0o500))
      .unwrap();

    let outcome = run(&fx.config(), PRICING_DESCRIBING, &fx.db);
    // Restored before the assert, as in the test above.
    std::fs::set_permissions(&parent, Permissions::from_mode(0o700))
      .unwrap();

    let summary = outcome.unwrap();
    assert_eq!((summary.scanned, summary.todo), (1, 1));
  }
}
