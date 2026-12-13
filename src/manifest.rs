use crate::decide::Decision;
use crate::naming;
use crate::provenance::{hex, PAYLOAD_VERSION};
use anyhow::{Context, Result};
use rusqlite::types::Type;
use rusqlite::{params, Connection, Error, OptionalExtension as _};
use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};

/// What a row says about where its photo is, and what a later run may still do
/// about it.
///
/// The `status` column is TEXT and these are its values, spelled the same way:
/// nothing migrates, and a `sqlite3` query a reader has bookmarked keeps working.
/// The type is only the boundary — bind [`Status::as_str`], parse in
/// [`row_to_record`] — so what it changes is what the code can *fail* to ask.
/// Everything README says about terminality is a rule this makes the compiler
/// and [`crate::pipeline::cause`] answer for.
///
/// One value in the wild is spelled none of these ways: `rejected`, what
/// `excluded` was called while only a human could reach it. [`Manifest::open`]
/// rewrites it before anything can read a row, which is now load-bearing rather
/// than tidy — it is the reason the strict parse cannot trip on the one bad
/// status real databases are known to contain. A library holding any *other*
/// such value is not repaired and not guessed at; it is reported, by
/// [`Manifest::unreadable_rows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
  /// In the library, whichever of `final/` or `review/` its file is standing in.
  /// The only status that counts as a photo: it is what `stats` weighs, what
  /// `occasions` groups and what the description pass captions.
  Placed,
  /// The same bytes as another source, decided without asking a model.
  DupExact,
  /// Close enough to another source to be the same moment, per
  /// `[dedup].near_threshold`.
  DupNear,
  /// Source format this build cannot decode: HEIC without `heic`, any RAW
  /// without `raw`. Worth another attempt once the feature is compiled in,
  /// which makes it the one status whose meaning is about the *binary* — and
  /// the reason its row writes `format`, since "which decoder was missing" is
  /// the question a later run has to ask to answer that at all.
  Unsupported,
  /// A failure, with its text in `error`. The default, because it is the status
  /// that claims least: no folder, no placement, no judgement a later run has to
  /// honour. Every writer sets a status explicitly; nothing relies on this.
  #[default]
  Error,
  /// The source is no longer under a root this run searched. A claim about the
  /// *source* and nothing else — which is why [`Manifest::relocate`] may retire
  /// it on its own, and why a photo that comes back is not a new photo.
  Gone,
  /// The photo is out of the library, whether the model excluded it or a human
  /// vetoed it — `decision` says which. It survives both the loss of its JPEG and
  /// the loss of the original.
  Excluded,
}

impl Status {
  /// Every status, in the order the type declares them.
  ///
  /// The one list the SQL membership tests are built from, so a query that
  /// tests `status IN (…)` cannot be holding an older set than the type does.
  pub const ALL: [Status; 7] = [
    Status::Placed,
    Status::DupExact,
    Status::DupNear,
    Status::Unsupported,
    Status::Error,
    Status::Gone,
    Status::Excluded,
  ];

  pub fn as_str(self) -> &'static str {
    match self {
      Status::Placed => "placed",
      Status::DupExact => "dup_exact",
      Status::DupNear => "dup_near",
      Status::Unsupported => "unsupported",
      Status::Error => "error",
      Status::Gone => "gone",
      Status::Excluded => "excluded",
    }
  }

  /// What a later run may not requeue and `--re-ask` may not reopen.
  ///
  /// Both duplicate statuses because a duplicate was decided by its bytes and
  /// needs no model, and `excluded` because it is a decision about the contents
  /// rather than about where a file happens to be — an excluded photo's JPEG may
  /// have been deleted on purpose, and re-creating it would undo that. Everything
  /// else is open: `placed` on `--re-ask` or a missing JPEG, `error` on a retry,
  /// `unsupported` once the build can decode it, and `gone` the moment its source
  /// turns up again.
  ///
  /// The hand is deliberately outside this rule. Dragging a JPEG out of
  /// `exclude/` reopens it, because the folder is an answer the model was never
  /// given; [`crate::pipeline::cause`] is about what a run does unasked.
  pub fn is_terminal(self) -> bool {
    matches!(
      self,
      Status::DupExact | Status::DupNear | Status::Excluded
    )
  }

  /// Whether a row with this status names a file on disk, and so can be shown
  /// to be wrong about it. Duplicates never claim one, and a `gone` row's JPEG,
  /// if it is still there, is a keeper whose source walked off the library
  /// rather than a claim worth checking.
  ///
  /// The cascade's own `owns_no_output` is not the mirror image of this, and the
  /// gap is deliberate: which folder an exclusion sits in is a claim `check` can
  /// test, while an exclusion with *no* file at all is a folder somebody emptied
  /// on purpose — and the whole point of that row is that it survives it.
  pub fn claims_file(self) -> bool {
    matches!(self, Status::Placed | Status::Excluded | Status::Error)
  }

  /// Whether a photo with this status belongs to a session. Only keepers do: a
  /// party is made of the photos kept from it, and one that went to `exclude/` or
  /// was never decoded does not help reach `[occasions].min_photos`.
  pub fn is_groupable(self) -> bool {
    matches!(self, Status::Placed)
  }

  /// `?, ?, …` — one placeholder per status — with the values to bind.
  ///
  /// So that a `WHERE status IN (…)` is built from the type instead of written
  /// out. A `WHERE` that spells seven strings is one nobody updates when an
  /// eighth status arrives, and it fails quietly: the new one is simply
  /// included, or simply excluded, and no test notices.
  fn placeholders(
    statuses: &[Status],
  ) -> (String, Vec<&'static str>) {
    (
      statuses.iter().map(|_| "?").collect::<Vec<_>>().join(", "),
      statuses.iter().map(|s| s.as_str()).collect(),
    )
  }

  /// The statuses whose rows still describe a photo the library holds a live
  /// claim about: all seven except a `gone` row, whose whole claim is that it
  /// holds none, and an exclusion, which left the library by decision and
  /// outlives both its JPEG and its original.
  ///
  /// The one list two rules read off, because they ask the same question twice:
  /// "is this row still one of the library's photos?" is what decides whether a
  /// vanished source may retire it *and* whether what the row says about its own
  /// contents counts as a fact about the library. An eighth status meaning
  /// "still here" joins both at once; one meaning "no longer here" leaves both.
  /// Written as a filter rather than a literal list so that deciding it is a
  /// fact about the new status, not a hunt for the two places that care.
  fn in_library() -> Vec<Status> {
    Status::ALL
      .into_iter()
      .filter(|s| *s != Status::Gone && *s != Status::Excluded)
      .collect()
  }
}

impl Display for Status {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}

impl FromStr for Status {
  type Err = UnknownStatus;

  /// Parse a `status` column. There is no fallback and no unknown variant on
  /// purpose: a value this build has no name for is a finding about the
  /// database, and reading it as any of the seven is how one bad row becomes a
  /// library-wide reclassification nobody notices.
  fn from_str(text: &str) -> Result<Self, Self::Err> {
    Status::ALL
      .into_iter()
      .find(|s| s.as_str() == text)
      .ok_or_else(|| UnknownStatus {
        value: text.to_string(),
        src_path: None,
      })
  }
}

/// A `status` value this build has no name for, and the row that said it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownStatus {
  value: String,
  /// The row holding it, when there was a row to ask: [`FromStr`] has none, and
  /// [`status_column`] fills this in from the one it is standing at.
  src_path: Option<String>,
}

impl Display for UnknownStatus {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    let who = match &self.src_path {
      Some(src) => format!("the row for {src}"),
      None => "a `status` column".to_string(),
    };
    write!(
      f,
      "{who} says `status = {}`, which is not a status ({}); nothing \
       reads, moves or retires such a row until it does",
      self.value,
      Status::ALL
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(", ")
    )
  }
}

impl StdError for UnknownStatus {}

/// A row this build cannot read, and what its `status` column actually says.
///
/// Reported rather than defaulted: the same instinct that keeps `check` from
/// calling an unreadable file an unstamped one. Such a row is left out of every
/// listing and every write, and is not retired by `mark_gone` either — the only
/// thing that happens to it is this finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableRow {
  pub src_path: String,
  /// What the column holds, verbatim.
  pub status: String,
}

/// The `meta` row holding the salt every `dir=` digest is mixed with.
const SALT_KEY: &str = "salt";
/// The `meta` row holding the payload version the library was created under.
const PAYLOAD_KEY: &str = "pc";

/// The two library-wide facts that live in no photo.
///
/// They are the reason the manifest is *nearly* disposable rather than entirely:
/// everything the manifest knows about a given photo is also in that photo's file,
/// but a salt has no photo to live in, and a digest hides a path only while the
/// salt is somewhere else.
#[derive(Debug, Clone)]
pub struct Library {
  /// What `dir=` digests are salted with. Reported by `stats --show-salt`,
  /// because that is the one place to back it up from, and hidden by plain
  /// `stats`, because a digest hides a path only while the salt is somewhere else.
  /// Losing it is not losing photos: every source looks new, every `sha=` still
  /// matches, and the cascade rewrites the digests that no longer resolve on the
  /// next run over the mounted tree.
  pub salt: String,
  /// The provenance payload version this library was created under, which is what
  /// says whether its files predate a format change.
  pub payload_version: u32,
}

/// One manifest row. Used for both inserts and reads.
#[derive(Debug, Clone, Default)]
pub struct Record {
  pub src_path: String,
  pub size: i64,
  pub mtime_ns: i64,
  pub sha256: Option<String>,
  pub phash: Option<String>,
  pub format: Option<String>,
  /// Normalized "20240714-143022" (EXIF date, else mtime), taken at ingest.
  pub taken_at: Option<String>,
  pub status: Status,
  pub decision: Option<String>,
  /// P(true) for each question, as JSON: `{"portrait":0.91,"blur":0.02,...}`.
  /// Written and read by `decide::Answers`, so what a question means lives in
  /// one file. `None` on a row nothing ever decided.
  pub answers: Option<String>,
  /// Source path this photo duplicates (exact or near); for near-duplicates,
  /// `near_dist` is the Hamming distance to it.
  pub near_of: Option<String>,
  pub near_dist: Option<i64>,
  pub out_path: Option<String>,
  /// Byte size of the JPEG this ingest wrote (0 when nothing was written).
  pub out_bytes: i64,
  pub error: Option<String>,
  /// The caption, read from a keeper's own packet by [`crate::rebuild`] and written
  /// back through [`Manifest::set_caption`] rather than by [`Manifest::upsert`].
  ///
  /// It is on `Record` because the row is the thing a rebuild builds, and there is
  /// no second row-shaped type for "a row that also knows its caption"; it is *not*
  /// in `upsert`'s `SET` list because a re-encode must never be the reason a caption
  /// disappears. The asymmetry is the same one that column list exists to express.
  pub alt: Option<String>,
  /// When the row was last recorded, if the caller knows better than to stamp now.
  ///
  /// `None` on every ordinary write, which means "now". The only writer of a value
  /// is a rebuild restoring a row out of `decisions.tsv`, where the timestamp is the
  /// one column a reader cannot check against anything else — so a recovery that
  /// re-dated every restored decision to the minute it ran would quietly rewrite the
  /// record it came to save, and the rebuild's own byte-for-byte check would fail
  /// with nothing wrong in the library.
  pub ingested_at: Option<i64>,
}

/// A photo's session is deliberately not mirrored on `Record`. It is derived
/// from `taken_at` by `occasion::refresh` at the end of every run, and `upsert`
/// clears the column — a row carrying an id through a re-ingest would be claiming
/// the session of a timestamp it no longer has. Read it back with
/// `occasion_rows`, write it with `set_occasions`.
#[derive(Debug, Clone)]
pub struct OccasionRow {
  pub src_path: String,
  pub taken_at: String,
  pub mtime_ns: i64,
  pub occasion_id: Option<String>,
  /// Whether the photo is still in the library. Only placed photos are grouped;
  /// rows that left are read for the sake of clearing the id they still carry.
  pub placed: bool,
}

/// One session, as `photo-collect occasions` prints it: the aggregate over the
/// rows that share an `occasion_id`, plus what those rows say.
#[derive(Debug, Clone)]
pub struct Session {
  /// The session's start: the earliest photo's own `taken_at`, on the axis the
  /// grouping ran on. It is spelled exactly like the JPEGs, which is why the
  /// printed span starts here rather than at `MIN(taken_at)` — in a session that
  /// mixes EXIF stamps with mtime stamps, the minimum is read off a different
  /// clock and can name a time before the session began.
  pub id: String,
  pub photos: i64,
  /// The last photo of the session *on the clock the id is spelled in*; a
  /// different date from the id's means it ran past midnight.
  ///
  /// One clock and not the whole session on purpose: `taken_at` mixes EXIF local
  /// with mtime UTC, and a maximum taken across both prints a length that never
  /// happened. What it cannot fix is a session whose only photo on the id's clock
  /// is also its first, which prints as an instant — honest about that clock,
  /// since it has one data point.
  pub last: Option<String>,
  /// Dominant categories over the session's rows, strongest first — the same
  /// tally `stats` reads out of the answers, over fewer rows.
  pub categories: Vec<(String, i64)>,
  /// Output filenames, sorted the way the filenames sort. Leaving the library
  /// clears a row's id, so nothing here is `gone` or vetoed — which is what makes
  /// one name per row a fair claim after a refresh.
  pub names: Vec<String>,
  /// What a human called this session, if anyone has. `None` is the common case
  /// and it is not a gap to fill: most afternoons are not worth a name.
  pub name: Option<String>,
  /// The label a model proposed for it. Displayed as a guess and never used to
  /// group, filter, or decide anything — the rule every enrichment step obeys.
  pub suggested: Option<String>,
}

/// What `sessions` should select. Three ways of narrowing one listing, so they
/// travel together rather than as three positional arguments a caller can trade
/// places.
///
/// `Default` selects *nothing*: a `limit` of zero prints no sessions, so a caller
/// that means "the newest thirty" has to say so. `..Default::default()` is there to
/// leave the two filters out, not to stand in for a page size.
#[derive(Debug, Clone, Default)]
pub struct Listing {
  /// Keep sessions starting on or after this id prefix.
  pub since: Option<String>,
  /// Keep exactly this session.
  pub session: Option<String>,
  /// How many to print, newest first.
  pub limit: usize,
}

/// A page of sessions, with the totals a footer needs: `grouped` under `placed`
/// is how an operator sees that half the library has timestamps that will not
/// line up, and `sessions_total` is the whole behind the page — the difference
/// between "there are 30 sessions" and "you are looking at 30 of 412".
#[derive(Debug, Default)]
pub struct SessionList {
  pub sessions: Vec<Session>,
  /// Sessions in the library, whatever `since` or `limit` did to the page.
  pub sessions_total: i64,
  pub placed: i64,
  pub grouped: i64,
}

/// A keeper waiting for a caption, plus the JPEG to describe. Like
/// [`OccasionRow`], this is deliberately not mirrored on `Record`: the caption
/// columns are not the ingest's to write, and a struct built for the pass says
/// so in one place.
#[derive(Debug, Clone)]
pub struct CaptionTarget {
  pub src_path: String,
  /// The JPEG we wrote, not the original: it is already resized and oriented,
  /// which is what lets a backfill run without the source tree. It is stamped
  /// now, so the request type takes the packet back off — see
  /// `crate::model::Prompt`.
  pub out_path: String,
}

/// One stored caption, as the keyword scan returns it.
#[derive(Debug, Clone)]
pub struct CaptionHit {
  pub out_path: String,
  pub alt: String,
  pub landmark: Option<String>,
}

/// How far the description pass has reached, over keepers only. The denominator
/// is what makes the number honest: "312 described" beside "8900 keepers" is a
/// progress report, and on its own it is a boast.
#[derive(Debug, Default, Clone, Copy)]
pub struct CaptionCounts {
  pub keepers: i64,
  pub described: i64,
  /// Captions that claimed a recognisable place. The smallest of the three, and
  /// the one to read sceptically: a place name is a small model's guess that a
  /// human can see and correct.
  pub landmarks: i64,
}

/// What a session's photos say about themselves, as the naming pass reads it.
/// Every one of these is a captioner's sentence rather than a fact, which is
/// exactly the material a label has to be made out of: the categories say what
/// kind of afternoon it was and the captions say what was happening in it.
#[derive(Debug, Default)]
pub struct SessionText {
  /// In capture order. All of them, capped by whoever asks.
  pub captions: Vec<String>,
  /// Distinct claims, in the order they first appear. The ones to read
  /// sceptically — a landmark is a small model naming a place it thinks it
  /// recognises — and the ones that turn "a party" into "a graduation".
  pub landmarks: Vec<String>,
}

/// How much of the library has been named, over sessions that still exist.
#[derive(Debug, Default, Clone, Copy)]
pub struct NameCounts {
  /// A human confirmed it.
  pub named: i64,
  /// A model guessed it and nobody has accepted yet.
  pub suggested: i64,
}

pub struct Stats {
  pub by_status: Vec<(String, i64)>,
  pub by_decision: Vec<(String, i64)>,
  /// How many rows call a photo by each category, most common first.
  pub by_category: Vec<(String, i64)>,
  /// Bytes of the originals behind placed photos.
  pub placed_source_bytes: i64,
  /// Bytes actually written to the output folders.
  pub placed_out_bytes: i64,
  pub near_flagged: i64,
}

/// The whole schema, run on every open.
///
/// `occasion_names` is the one table beside `photos`, and the reason it is a
/// table is drift: a label belongs to a session, and a session is four hundred
/// rows. Kept as a column on `photos` it would repeat four hundred times and
/// disagree with itself the first time one of them was edited. One row per
/// session, keyed by the same human-readable id, is the whole problem — and
/// `name` in it is the only value in this database that no pass can recompute,
/// which is why nothing writes it but a human.
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS photos (
  id          INTEGER PRIMARY KEY,
  src_path    TEXT NOT NULL UNIQUE,
  size        INTEGER NOT NULL DEFAULT 0,
  mtime_ns    INTEGER NOT NULL DEFAULT 0,
  sha256      TEXT,
  phash       TEXT,
  format      TEXT,
  taken_at    TEXT,
  status      TEXT NOT NULL,
  decision    TEXT,
  answers     TEXT,
  near_of     TEXT,
  near_dist   INTEGER,
  out_path    TEXT,
  out_bytes   INTEGER NOT NULL DEFAULT 0,
  error       TEXT,
  occasion_id TEXT,
  alt         TEXT,
  landmark    TEXT,
  ingested_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS occasion_names (
  occasion_id  TEXT PRIMARY KEY,
  name         TEXT,
  suggested    TEXT,
  confirmed_at INTEGER
);
CREATE TABLE IF NOT EXISTS meta (
  key         TEXT PRIMARY KEY,
  value       TEXT NOT NULL,
  regenerate  INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS photos_status ON photos(status);
CREATE INDEX IF NOT EXISTS photos_decision ON photos(decision);
"#;

/// The two `meta` rows, each minted only if this library does not already have one.
///
/// `regenerate = 0` is the column that makes a row more than a cache entry: it
/// says the value may not be minted a second time, because something already
/// written depends on it. The salt is that row — a library re-salted stops
/// resolving every `dir=` digest in it, which turns one run into the pass that
/// re-reads 120 GB of sources. The rule that honours the column is v3 step 6's:
/// anything writing a fresh database over an old one copies these rows across
/// rather than letting `open` mint new ones. `stats` reports them under names
/// that say as much, because a value nobody may regenerate needs exactly one
/// place to be backed up from.
fn seed_meta(conn: &Connection) -> Result<()> {
  seed(conn, SALT_KEY, mint_salt)?;
  // The payload version is not secret, but it is history: rewriting it to the
  // version this build writes would erase the only record of which format the
  // files on disk are in.
  seed(conn, PAYLOAD_KEY, || Ok(PAYLOAD_VERSION.to_string()))
}

/// Insert a `meta` row unless this library already has one.
///
/// The value comes from a closure rather than as an argument because the only
/// interesting one costs a `/dev/urandom` read, and `open` runs for read-only
/// commands too: handed in directly, a salt would be minted on every open just to
/// be thrown away, and "minted on the first open of an empty database" would be
/// true of the SQL but not of the code.
///
/// `INSERT OR IGNORE` stays as the guard against two processes opening the same
/// new database at once — first one in wins, which is exactly what a row nobody
/// may regenerate asks for.
fn seed(
  conn: &Connection,
  key: &str,
  value: impl FnOnce() -> Result<String>,
) -> Result<()> {
  let have: Option<String> = conn
    .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| {
      r.get(0)
    })
    .ok();
  if have.is_some() {
    return Ok(());
  }
  conn.execute(
    "INSERT OR IGNORE INTO meta (key, value, regenerate) VALUES (?1, ?2, 0)",
    params![key, value()?],
  )?;
  Ok(())
}

/// 128 bits of salt, hex: the value mixed into every `dir=` digest.
///
/// `/dev/urandom`, because what it protects is a *hash of a path* and a salt
/// somebody could predict hides nothing — a bare path digest is reversible by
/// dictionary attack, and photo paths are close to the worst input for one: a
/// username plus ordinary words (`Pictures`, `Dropbox`, `2024`) confirms a
/// candidate, and the year is already in the filename. `std` has no RNG and one
/// for sixteen bytes is not worth carrying, while both platforms this runs on
/// have the file. Failing to read it is an error, not a quietly guessable salt.
///
/// Losing the salt is survivable, and that is why minting it needs no flag:
/// every source looks new, every `sha=` still matches, and one read pass rewrites
/// the digests that no longer resolve. That is what the cascade does for free on
/// the next run, and what `rebuild --salt` is for when there is no database left to
/// inherit from. A library stuck with the *wrong* salt is the one that hurts: every
/// `dir=` in it resolves to nothing forever, which is why `rebuild` refuses to mint
/// one rather than guess.
fn mint_salt() -> Result<String> {
  let mut bytes = [0u8; 16];
  File::open("/dev/urandom")
    .and_then(|mut f| f.read_exact(&mut bytes))
    .context("reading /dev/urandom for the library salt")?;
  Ok(hex(&bytes))
}

const SELECT_COLS: &str = "src_path, size, mtime_ns, sha256, phash, format, taken_at, status, \
                           decision, answers, near_of, near_dist, out_path, out_bytes, error";

/// The dedup index: everything needed to test a new photo against what has
/// already been ingested.
#[derive(Default)]
pub struct HashIndex {
  /// `(phash, src_path)`, scanned brute force — one Hamming distance per entry per
  /// photo — while holding the index's one mutex.
  ///
  /// No size is quoted for this because nobody has measured one: the honest statement
  /// is the shape, which is O(library) per photo read, plus two more O(library) `retain`
  /// passes when a photo fails and gives its claim back. What would make it the run's
  /// bottleneck is a library where the `[n/total]` cadence falls slower than the server
  /// answers — the queue draining at the lock's speed rather than the model's — and
  /// that has not been observed. The fix when it is is not a fancier index but two
  /// indexes: the one loaded at startup, immutable for the run and so needing no lock at
  /// all, and the handful of hashes this run adds, with a claim released by key instead
  /// of by scan. Until someone measures it, that is carried work, not this comment's.
  pub near: Vec<(u64, String)>,
  /// sha256 -> src_path.
  pub sha: HashMap<String, String>,
}

impl HashIndex {
  /// Re-point everything the index knows about a row at the path it just moved to.
  ///
  /// Called by the cascade after a rename, because the index is the reason a second
  /// copy of one photo is filed against the first: left naming the path the row no
  /// longer has, the next copy of those bytes in the same run would be filed
  /// `dup_exact` of a row that stopped existing mid-run — the same defect v3 step 6
  /// exists to remove, reproduced inside the run that fixes it.
  ///
  /// Both halves are handed in rather than looked up. `phash` is dropped from the
  /// index whatever it holds, and a row can move without one (an undersized photo
  /// stores no hash on purpose), so a lookup that could fail would leave a stale
  /// entry behind with nothing left to argue for removing it.
  pub fn repoint(
    &mut self,
    old: &str,
    new: &str,
    sha: &str,
    phash: Option<u64>,
  ) {
    self.sha.insert(sha.to_string(), new.to_string());
    self.near.retain(|(_, path)| path != old);
    if let Some(h) = phash {
      self.near.push((h, new.to_string()));
    }
  }
}

/// One row as the cluster pass needs it: the two links that make a duplicate, the
/// hash a name is built out of, and whatever file the row claims.
///
/// Its own struct rather than [`Record`], for the same reason [`OccasionRow`] is:
/// a pass that reads four columns and writes none of them should not be handed a
/// row-shaped thing that looks writable.
#[derive(Debug)]
pub struct ClusterRow {
  pub src_path: String,
  pub status: Status,
  /// The source's own content hash, which is the half of a `dup=` line that still
  /// matches after the source has been renamed, moved, or copied without its
  /// timestamps.
  pub sha256: Option<String>,
  /// The row this one was filed as a duplicate of — the link a cluster is made of,
  /// and not the keeper. See [`crate::cluster`].
  pub near_of: Option<String>,
  /// Set on a near-duplicate and NULL on an exact one, which is why one pair of
  /// columns carries both what a duplicate was and how far off it was.
  pub near_dist: Option<i64>,
  pub out_path: Option<String>,
}

/// One row as the decisions export needs it: everything a decision with no keeper
/// can be remembered by.
///
/// Its own struct rather than [`Record`] for the same reason [`ClusterRow`] is, plus
/// one column `Record` has no room for: `ingested_at`, which is the only timestamp
/// here that says when the decision was made rather than when the photo was taken.
#[derive(Debug, Clone, Default)]
pub struct DecisionRow {
  /// The row's key, and the thing the `identity` column is rendered from. Read for
  /// that and for nothing else — it is also what the rows are sorted by, which is
  /// what makes two renders of one database byte-identical.
  pub src_path: String,
  pub status: Status,
  /// The two hashes, which under `[output] identity = "none"` are the whole record:
  /// enough to recognise the photo again, not enough to remember it.
  pub sha256: Option<String>,
  pub phash: Option<String>,
  /// Who put the photo out of the library: the model's answer, or whatever else a
  /// hand left behind. `answers` says what it was about.
  pub decision: Option<String>,
  /// The stored probabilities, so the export says `exclude(blur)` and not merely
  /// `excluded` — derived every time it is printed, never recorded, exactly as
  /// `photo-collect review` does it.
  pub answers: Option<String>,
  /// A failure's text, or the size floor's.
  pub error: Option<String>,
  /// When the manifest last wrote this row, in Unix seconds.
  pub ingested_at: i64,
}

/// One session's labels, as the occasions export writes them out.
///
/// Both columns travel together because they are two different kinds of claim: one a
/// human agreed to, one a model made and nobody has read yet. `confirmed_at` is the
/// reason a name can be told from a guess when there is no listing on screen to say
/// which is which.
#[derive(Debug, Clone)]
pub struct SessionLabel {
  pub occasion_id: String,
  pub name: Option<String>,
  pub suggested: Option<String>,
  pub confirmed_at: Option<i64>,
}

/// Which decision a listing should show: all of them, one of the three the
/// model can produce, or the rows nothing has decided yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DecisionFilter<'a> {
  #[default]
  Any,
  Is(&'a str),
  /// `decision IS NULL`: converted by `--no-decide`, or never decided.
  Undecided,
}

pub struct Manifest {
  conn: Mutex<Connection>,
}

impl Manifest {
  /// Open (creating if needed) the manifest database. `:memory:` works for tests.
  pub fn open(path: &Path) -> Result<Self> {
    if let Some(parent) = path.parent() {
      std::fs::create_dir_all(parent)
        .with_context(|| format!("creating {}", parent.display()))?;
    }
    let conn = Connection::open(path).with_context(|| {
      format!("opening manifest {}", path.display())
    })?;
    conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;",
        )?;
    conn.execute_batch(SCHEMA)?;
    seed_meta(&conn)?;
    // Databases written before `out_bytes` existed need the column; the
    // schema above already includes it for new ones.
    let has_out_bytes: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('photos') WHERE name = 'out_bytes'",
            [],
            |r| r.get(0),
        )?;
    if has_out_bytes == 0 {
      conn.execute_batch(
                "ALTER TABLE photos ADD COLUMN out_bytes INTEGER NOT NULL DEFAULT 0;",
            )?;
    }
    // The three-question build stored one REAL per question. Questions are a
    // map now (see `decide::Answers`), so old databases gain the column and lose
    // the trio: probabilities for questions nobody asks any more cannot answer
    // "what is this a photo of", and the `decision` beside them — the thing that
    // says where the JPEG belongs — is left exactly as it was. Such a row simply
    // has no categories until it is asked again (`ingest --re-ask`).
    let has_answers: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('photos') WHERE name = 'answers'",
            [],
            |r| r.get(0),
        )?;
    if has_answers == 0 {
      conn.execute_batch(
        "ALTER TABLE photos ADD COLUMN answers TEXT;",
      )?;
    }
    for retired in ["p_keep", "p_sensitive", "p_blur"] {
      let present: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('photos') WHERE name = ?1",
        [retired],
        |r| r.get(0),
      )?;
      if present > 0 {
        conn.execute_batch(&format!(
          "ALTER TABLE photos DROP COLUMN {retired};"
        ))?;
      }
    }
    // Occasions are derived, so a database from before them is simply a library
    // nothing has grouped yet: the column arrives NULL and the first refresh
    // fills it in. It is not in the batch above because that batch runs before
    // the column exists in an old database, and an index on a missing column is
    // an error rather than a no-op.
    let has_occasion: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('photos') WHERE name = 'occasion_id'",
            [],
            |r| r.get(0),
        )?;
    if has_occasion == 0 {
      conn.execute_batch(
        "ALTER TABLE photos ADD COLUMN occasion_id TEXT;",
      )?;
    }
    conn.execute_batch(
      "CREATE INDEX IF NOT EXISTS photos_occasion ON photos(occasion_id);",
    )?;
    // The two caption columns arrive the same way — NULL means never asked, so
    // a database from before the description pass is simply a library nobody has
    // described yet, and `alt IS NULL` selects every keeper, which is exactly the
    // backfill `ingest --describe` is meant to run. No index: the caption lookup
    // is a substring scan no index can serve.
    for column in ["alt", "landmark"] {
      let present: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('photos') WHERE name = ?1",
        [column],
        |r| r.get(0),
      )?;
      if present == 0 {
        conn.execute_batch(&format!(
          "ALTER TABLE photos ADD COLUMN {column} TEXT;"
        ))?;
      }
    }
    // `rejected` was this state's name while only a human could reach it.
    // The folder and the meaning both widened, so the value follows.
    conn.execute_batch("UPDATE photos SET status = 'excluded' WHERE status = 'rejected';")?;
    Ok(Self {
      conn: Mutex::new(conn),
    })
  }

  fn conn(&self) -> MutexGuard<'_, Connection> {
    self.conn.lock().unwrap_or_else(|e| e.into_inner())
  }

  pub fn get(&self, src_path: &str) -> Result<Option<Record>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(&format!(
      "SELECT {SELECT_COLS} FROM photos WHERE src_path = ?1"
    ))?;
    let mut rows =
      stmt.query_map(params![src_path], row_to_record)?;
    Ok(rows.next().transpose()?)
  }

  /// Record where a photo's file is now, and what that means. A human who
  /// moves a JPEG between the output folders has said something the model
  /// could not, so this overwrites `decision` — the probabilities stay put,
  /// which is what makes the disagreement visible later.
  ///
  /// `ingested_at` moves too, because it means "when the manifest last wrote
  /// this row" and this is such a write. `decisions.tsv` prints it as when the
  /// decision was recorded, and a photo dragged into `exclude/` today that
  /// still carried the timestamp of the ingest that placed it would date the
  /// hand's gesture to the wrong day — the one column of that record a reader
  /// cannot check against anything else. Only reached on a real change: the
  /// audit that calls this has already compared status, decision and path and
  /// left rows that agree alone.
  pub fn set_state(
    &self,
    src_path: &str,
    status: Status,
    decision: Option<&str>,
    out_path: &str,
  ) -> Result<()> {
    let conn = self.conn();
    conn.execute(
            "UPDATE photos SET status = ?1, decision = ?2, out_path = ?3, ingested_at = ?4 WHERE src_path = ?5",
            params![status.as_str(), decision, out_path, naming::now_secs(), src_path],
        )?;
    Ok(())
  }

  /// Write a `status` the type has no name for.
  ///
  /// Test-only on purpose: after this step there is no way left to *put* such a
  /// value in through the API, which is the point, and the test that asks what
  /// happens to one still has to be able to make one. It stands in for the three
  /// ways a library really acquires it — a row written by a build since retired,
  /// a hand in `sqlite3`, and a column that has rotted.
  #[cfg(test)]
  pub(crate) fn set_raw_status(&self, src_path: &str, status: &str) {
    let conn = self.conn();
    conn
      .execute(
        "UPDATE photos SET status = ?1 WHERE src_path = ?2",
        params![status, src_path],
      )
      .unwrap();
  }

  /// Every row that claims an output file, with the path it claims. Used to
  /// check the manifest against the folders.
  pub fn outputs(&self) -> Result<Vec<Record>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(&format!(
      "SELECT {SELECT_COLS} FROM photos WHERE out_path IS NOT NULL"
    ))?;
    let rows = stmt
      .query_map([], row_to_record)?
      .filter_map(|r| r.ok())
      .collect();
    Ok(rows)
  }

  /// Insert a row, or update every column the ingest owns on the existing one.
  ///
  /// `ON CONFLICT DO UPDATE` rather than `INSERT OR REPLACE`, and the list in the
  /// `SET` is the whole point: it is the set of columns a re-encode is allowed to
  /// overwrite, and everything else on the row survives being reprocessed.
  ///
  /// `occasion_id` is in the list *as NULL*, which is what `INSERT OR REPLACE`
  /// did before and is still right: this statement just rewrote `taken_at`, the
  /// one thing the session is derived from, so the id beside it describes a
  /// timestamp that may no longer exist. Clearing it is honest — "not grouped
  /// yet" — and the refresh at the end of the same run puts it back. A run that
  /// dies halfway therefore leaves a missing id rather than a wrong one.
  ///
  /// `alt` and `landmark` are absent from the list on purpose, and the
  /// asymmetry is the reason this statement exists: a session id can be
  /// recomputed from the row in milliseconds, and a caption cannot be recomputed
  /// at all short of paying for another generation. So a touched mtime, a
  /// `--re-ask`, or a JPEG that went missing and was re-created must not throw
  /// away the sentence the description pass spent real time writing.
  pub fn upsert(&self, r: &Record) -> Result<()> {
    let conn = self.conn();
    conn.execute(
            "INSERT INTO photos (src_path, size, mtime_ns, sha256, phash, format, taken_at, \
             status, decision, answers, near_of, near_dist, out_path, out_bytes, error, ingested_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) \
             ON CONFLICT(src_path) DO UPDATE SET \
             size = excluded.size, mtime_ns = excluded.mtime_ns, sha256 = excluded.sha256, \
             phash = excluded.phash, format = excluded.format, taken_at = excluded.taken_at, \
             status = excluded.status, decision = excluded.decision, answers = excluded.answers, \
             near_of = excluded.near_of, near_dist = excluded.near_dist, \
             out_path = excluded.out_path, out_bytes = excluded.out_bytes, \
             error = excluded.error, ingested_at = excluded.ingested_at, \
             occasion_id = NULL",
            params![
                &r.src_path, &r.size, &r.mtime_ns, &r.sha256, &r.phash, &r.format, &r.taken_at,
                r.status.as_str(), &r.decision, &r.answers, &r.near_of, &r.near_dist,
                &r.out_path,
                &r.out_bytes, &r.error,
                r.ingested_at.unwrap_or_else(naming::now_secs),
            ],
        )?;
    Ok(())
  }

  /// Record a failure for `src_path` while keeping whatever an earlier
  /// successful run learned (hashes, probabilities). A replace would lose the
  /// output path and orphan the file on disk — but when the caller passes a
  /// new `out_path` (the JPEG kept in the errors folder) it takes over,
  /// because that is the copy this photo now owns: the old path is dead, or
  /// there would have been nothing to keep.
  pub fn mark_error(&self, r: &Record) -> Result<()> {
    let conn = self.conn();
    // The size travels with the output path and nowhere else: a failure that kept a
    // new copy moves both numbers, and a failure that left the previous output alone
    // keeps the pair the last good pass wrote. `None` here is not "zero bytes" — it
    // is the `COALESCE` below saying *this row's file has not changed*.
    let bytes = r.out_path.is_some().then_some(r.out_bytes);
    let updated = conn.execute(
            "UPDATE photos SET status = ?1, size = ?2, mtime_ns = ?3, error = ?4, ingested_at = ?5, \
             out_path = COALESCE(?6, out_path), out_bytes = COALESCE(?7, out_bytes) \
             WHERE src_path = ?8",
            params![
                Status::Error.as_str(),
                &r.size,
                &r.mtime_ns,
                &r.error,
                naming::now_secs(),
                &r.out_path,
                &bytes,
                &r.src_path,
            ],
        )?;
    drop(conn);
    if updated == 0 {
      // Never seen before: insert the failure as a fresh row.
      self.upsert(r)?;
    }
    Ok(())
  }

  /// Record the size of a JPEG a later pass rewrote.
  ///
  /// `out_bytes` is written when the photo is encoded, and three passes go on to
  /// rewrite a finished file after that: the cluster names, the caption, and the
  /// retitle that follows a renamed source. A row that keeps quoting the encoder's
  /// number while the file on disk is bigger is not merely untidy — `rebuild` reads
  /// the file, so a library recovered from its files comes back with a different
  /// `out_bytes` than the library it replaced. One statement, so the rule "the row's
  /// `out_bytes` is the size of the JPEG it points at" survives every pass that
  /// changes one.
  pub fn set_out_bytes(
    &self,
    src_path: &str,
    bytes: i64,
  ) -> Result<()> {
    let conn = self.conn();
    conn.execute(
      "UPDATE photos SET out_bytes = ?1 WHERE src_path = ?2",
      params![bytes, src_path],
    )?;
    Ok(())
  }

  /// Everything the dedup index needs: all known perceptual hashes (for
  /// near-duplicate comparison) and all known content hashes.
  ///
  /// Several rows can carry one sha — a keeper and the copies folded into it — and
  /// which of them answers decides what happens to a source that turns up with
  /// those bytes again. Ordered `out_path IS NULL` with first-write-wins, the
  /// answer is *the row that has a file*, which is the only answer worth having:
  /// keyed by whichever row happened to come last, a keeper whose JPEG had been
  /// deleted by hand came back filed `dup_exact` of one of its own copies, two rows
  /// pointing at each other and nobody standing behind the photo. Step 6's cascade
  /// resolves by sha for the same reason and needs the same preference; this is the
  /// one place it is expressed.
  pub fn load_hashes(&self) -> Result<HashIndex> {
    let conn = self.conn();
    let mut index = HashIndex::default();
    let mut stmt = conn.prepare(
            "SELECT phash, src_path FROM photos WHERE phash IS NOT NULL AND phash != ''",
        )?;
    for (hex, path) in stmt
      .query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
      })?
      .flatten()
    {
      if let Ok(v) = u64::from_str_radix(&hex, 16) {
        index.near.push((v, path));
      }
    }
    let mut stmt = conn.prepare(
            "SELECT sha256, src_path FROM photos WHERE sha256 IS NOT NULL AND sha256 != '' ORDER BY (out_path IS NULL), src_path",
        )?;
    for (hex, path) in stmt
      .query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
      })?
      .flatten()
    {
      index.sha.entry(hex).or_insert(path);
    }
    Ok(index)
  }

  /// Every row that claims these bytes, the ones with something to show first.
  ///
  /// A sha is rarely unique: a keeper and the copies folded into it carry the same
  /// content hash, so a source that turns up with those bytes again has to choose
  /// between them, and the choice belongs here rather than in whichever row a table
  /// happened to store last. `ORDER BY (out_path IS NULL)` puts the rows that name a
  /// JPEG first and `src_path` breaks the rest, so two runs over the same library
  /// pick the same row — a cascade that chose differently between runs would rename
  /// a folder back and forth forever.
  ///
  /// Rows with no hash at all are not in the table for this question, and a caller
  /// that wanted them wanted `get`.
  pub fn rows_for_sha(&self, sha: &str) -> Result<Vec<Record>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(&format!(
            "SELECT {SELECT_COLS} FROM photos WHERE sha256 = ?1 AND sha256 != '' ORDER BY (out_path IS NULL), src_path"
        ))?;
    let rows = stmt.query_map(params![sha], row_to_record)?;
    Ok(rows.filter_map(|r| r.ok()).collect())
  }

  /// Move a row to a new source path — the whole of what a renamed parent
  /// directory *should* have meant.
  ///
  /// Everything else on the row survives untouched: the hashes, the decision, the
  /// probabilities, the caption, the output path, the session id (it is derived
  /// from a `taken_at` that has not moved). `size` and `mtime_ns` are the exception
  /// and the point: they are the cascade's cache key, and a row renamed without
  /// them would mismatch on the very next run and re-pay the pass the rename just
  /// avoided. `ingested_at` moves because it means "when the manifest last wrote
  /// this row", the same reading `set_state` gives it.
  ///
  /// A `gone` row comes back as `placed`, which is the one status this write owns:
  /// `gone` is a claim about the *source* — that it is not here — and the move has
  /// just demonstrated that it is. A row retired by an earlier run and renamed by
  /// this one is the same photo, and leaving it `gone` would keep it invisible to
  /// `stats`, `occasions` and `grep` for a rename nobody undone. Nothing else about
  /// the row is invented.
  ///
  /// The duplicates that name the old path in `near_of` are re-pointed in the same
  /// statement pair, or the cluster pass would follow a link into nothing and report
  /// a keeper that has never moved an inch as an ownerless cluster.
  ///
  /// `false` when the old path no longer has a row: two copies of one moved photo
  /// can both ask, and only the first rename means anything. The other file is left
  /// for rule 3, where the dedup index — read after this ran — files it as the
  /// duplicate it is.
  pub fn relocate(
    &self,
    old: &str,
    new: &str,
    size: i64,
    mtime_ns: i64,
  ) -> Result<bool> {
    let conn = self.conn();
    // A path is a primary key, and two sources can arrive at one in the same run —
    // the bytes of a renamed photo plus a *changed* file already sitting at the
    // destination. Refuse rather than let the `UPDATE` fail over it: the second file
    // is then processed normally, which is the only honest answer about two files
    // that disagree about one name.
    if old != new {
      let taken: i64 = conn.query_row(
        "SELECT COUNT(*) FROM photos WHERE src_path = ?1",
        params![new],
        |r| r.get(0),
      )?;
      if taken > 0 {
        return Ok(false);
      }
    }
    let moved = conn.execute(
            "UPDATE photos SET src_path = ?1, size = ?2, mtime_ns = ?3, ingested_at = ?4, \
             status = CASE WHEN status = ?6 THEN ?7 ELSE status END \
             WHERE src_path = ?5",
            params![
                new,
                size,
                mtime_ns,
                naming::now_secs(),
                old,
                Status::Gone.as_str(),
                Status::Placed.as_str()
            ],
        )?;
    if moved > 0 {
      conn.execute(
        "UPDATE photos SET near_of = ?1 WHERE near_of = ?2",
        params![new, old],
      )?;
    }
    Ok(moved > 0)
  }

  /// Every row the cluster pass can stand on, in one read.
  ///
  /// Two kinds, and the `WHERE` says which. Rows that name a source they duplicate:
  /// every link of every chain, whatever they have become since, because a
  /// duplicate that errored or went `gone` on a later run still carries the `near_of`
  /// the next link points at. And rows that claim a file: the only places a chain
  /// can land, `gone` ones included — a keeper whose source walked off the library
  /// has to read as *gone*, which is a finding, rather than as a row that never
  /// existed, which is a dead end with nothing to say about itself.
  ///
  /// Everything else is neither a link nor a landing, and a library of seventy-five
  /// thousand photos has no reason to hand over seventy-five thousand rows to answer
  /// a question about the ten thousand that were folded into something.
  pub fn cluster_rows(&self) -> Result<Vec<ClusterRow>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT src_path, status, sha256, near_of, near_dist, out_path \
         FROM photos \
        WHERE near_of IS NOT NULL OR out_path IS NOT NULL",
    )?;
    let rows = stmt
      .query_map([], |r| {
        Ok(ClusterRow {
          src_path: r.get(0)?,
          status: status_column(r, 1)?,
          sha256: r.get(2)?,
          near_of: r.get(3)?,
          near_dist: r.get(4)?,
          out_path: r.get(5)?,
        })
      })?
      .filter_map(|r| r.ok())
      .collect();
    Ok(rows)
  }

  /// Every row whose decision has no keeper to carry it: excluded and errored, and
  /// nothing else.
  ///
  /// These are the two states v3 step 6 cannot re-derive from a JPEG. A keeper's whole
  /// record is inside its file; an exclusion's is the decision plus the reason, and
  /// an error's is the error text — neither of which survives its JPEG being emptied
  /// out of `exclude/`, or never having been written at all. Duplicates are left out
  /// on purpose: they self-heal through the cluster pass, which names every folded
  /// source in the keeper that stands for it. `unsupported` is left out for the same
  /// reason with a different mechanism: the row says what this *binary* cannot read,
  /// which the next `ingest` of a mounted tree writes again off one `stat`. It is the
  /// one status a rebuild is allowed to lose outright, and the only one nobody would
  /// think to keep — a record beside the folders holds decisions, and this is not one.
  /// Which is also why the number that matters is not exported either: how many rows
  /// are waiting is counted off the rows ([`Manifest::count_status`]) rather than
  /// carried out beside them, so a rebuild that lost every one of them costs the next
  /// run a re-`stat` and the operator nothing they could have read in the record.
  ///
  /// Ordered by `src_path` because the export compares bytes before it writes, and a
  /// row order that varied between two renders of one database would rewrite the
  /// record on every run. It is the manifest's `UNIQUE` column, and the only column
  /// that gives a total order on its own: under `[output] identity = "none"` nothing
  /// else on a line is unique, and `sha256` is NULL on every row that failed before
  /// it was hashed.
  pub fn decisions(&self) -> Result<Vec<DecisionRow>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT src_path, status, sha256, phash, decision, answers, error, \
              ingested_at \
         FROM photos \
        WHERE status IN (?1, ?2) \
        ORDER BY src_path",
    )?;
    let rows = stmt.query_map(
      params![Status::Excluded.as_str(), Status::Error.as_str()],
      |r| {
        Ok(DecisionRow {
          src_path: r.get(0)?,
          status: status_column(r, 1)?,
          sha256: r.get(2)?,
          phash: r.get(3)?,
          decision: r.get(4)?,
          answers: r.get(5)?,
          error: r.get(6)?,
          ingested_at: r.get(7)?,
        })
      },
    )?;
    // Propagated rather than `filter_map`-ed away like the read-only listings:
    // every row here is a decision, and a row that failed to parse and was
    // dropped anyway is an exclusion that quietly left the record. It cannot
    // happen as written — the `WHERE` above selects two of the seven statuses,
    // both of which parse — which is exactly why it is worth spelling out.
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
  }

  /// Mark rows under `root` whose source file vanished as `gone`. Outputs
  /// are never deleted; this only records reality in the manifest. Excluded
  /// rows are skipped: that decision is about the contents, so it outlives
  /// the original.
  ///
  /// The list of what *may* be retired comes from [`Status::in_library`] rather
  /// than from a pair of `!=`, so a `status` this build has no name for is left
  /// exactly as it is. Retiring a row is a reclassification, and reclassifying a
  /// row nobody can read is the one way a bad value could stop being a finding.
  pub fn mark_gone(
    &self,
    root: &str,
    seen: &[String],
  ) -> Result<usize> {
    let root = root.trim_end_matches('/');
    let prefix = format!("{root}/");
    let seen: HashSet<&str> =
      seen.iter().map(|s| s.as_str()).collect();
    let conn = self.conn();
    let (placeholders, retire) =
      Status::placeholders(&Status::in_library());
    let sql = format!(
      "SELECT src_path FROM photos \
         WHERE status IN ({placeholders})"
    );
    let mut stmt = conn.prepare(&sql)?;
    let paths: Vec<String> = stmt
      .query_map(rusqlite::params_from_iter(retire.iter()), |r| {
        r.get(0)
      })?
      .filter_map(|r| r.ok())
      .collect();
    let mut n = 0;
    for p in paths {
      if p.starts_with(&prefix) && !seen.contains(p.as_str()) {
        conn.execute(
          "UPDATE photos SET status = ?1 WHERE src_path = ?2",
          params![Status::Gone.as_str(), p],
        )?;
        n += 1;
      }
    }
    Ok(n)
  }

  /// How many rows hold `status`.
  ///
  /// For the places that report a standing fact about the library rather than
  /// one thing a run did. Those have no number of their own, and remembering one
  /// per run is how a count goes stale: the row is the record, so the count
  /// comes out of the row. One indexed scan, and the caller that needs it is the
  /// run with nothing else to do.
  pub fn count_status(&self, status: Status) -> Result<usize> {
    let conn = self.conn();
    let n: i64 = conn.query_row(
      "SELECT COUNT(*) FROM photos WHERE status = ?1",
      params![status.as_str()],
      |r| r.get(0),
    )?;
    Ok(n as usize)
  }

  /// Every row whose `status` column holds something this build has no name
  /// for, in `src_path` order.
  ///
  /// The finding behind [`Status::from_str`] having no fallback. Nothing else
  /// can be said about such a row and nothing else is done to it: it is left out
  /// of every listing, never weighed by `stats`, never requeued, never retired,
  /// and the whole library is not held hostage to it — which is why this is a
  /// query of its own rather than a variant on [`Status`] that everything would
  /// then have to tolerate.
  ///
  /// [`ingest`] asks it once, before building the queue, so that one unreadable
  /// row costs the run one photo rather than every photo in it.
  ///
  /// Tested against [`Status::ALL`] in SQL, not by reading every row: a library
  /// of seventy-five thousand photos answers this in one scan either way, and a
  /// row that failed to parse could not be handed back to be reported.
  pub fn unreadable_rows(&self) -> Result<Vec<UnreadableRow>> {
    let conn = self.conn();
    let (placeholders, statuses) = Status::placeholders(&Status::ALL);
    let sql = format!(
      "SELECT src_path, status FROM photos \
         WHERE status NOT IN ({placeholders}) \
        ORDER BY src_path"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
      rusqlite::params_from_iter(statuses.iter()),
      |r| {
        Ok(UnreadableRow {
          src_path: r.get(0)?,
          status: r.get(1)?,
        })
      },
    )?;
    Ok(rows.filter_map(|r| r.ok()).collect())
  }

  /// The library-wide facts, both minted once and both marked `regenerate = 0`.
  ///
  /// Reading them is cheap and everyone can do it; *minting* them is what only
  /// an empty database may do. Anything that writes a fresh manifest over an old
  /// one inherits these rows — which is how v3 step 6's `rebuild` avoids minting a
  /// second salt and orphaning every digest in the library.
  ///
  /// It is a `Result` rather than a default because the one caller that *writes*
  /// must not proceed without a salt: a run that minted its own would stamp
  /// digests no later run can reproduce. A caller that only reports — `stats` —
  /// prints the failure instead of `?`-ing out of the rest of its own report.
  pub fn library(&self) -> Result<Library> {
    let conn = self.conn();
    let get = |key: &str| -> Result<String> {
      conn
        .query_row(
          "SELECT value FROM meta WHERE key = ?1",
          [key],
          |r| r.get::<_, String>(0),
        )
        .with_context(|| format!("no `{key}` in the manifest"))
    };
    Ok(Library {
      salt: get(SALT_KEY)?,
      payload_version: get(PAYLOAD_KEY)?.parse().with_context(
        || format!("`{PAYLOAD_KEY}` is not a number"),
      )?,
    })
  }

  /// Write the two library facts into a database that has just been created,
  /// instead of letting `open` mint its own.
  ///
  /// This is the rule [`Library`] exists to state, applied: `rebuild` writes a fresh
  /// manifest on purpose, and "generated on first open" applied to a rebuild would
  /// mint a second salt — after which every `dir=` digest in the library stops
  /// resolving, every source looks new, and the one run this plan declares
  /// unacceptable is the run the plan shipped. So the values come from the database
  /// that was renamed aside, and `regenerate` is written `0` again rather than left
  /// at the table's default, which is what keeps a *third* generation from happening
  /// by accident.
  ///
  /// Deliberately not automatic on open: minting belongs to an empty database and
  /// `open` cannot tell a new library from a rebuilt one. The caller knows, and says
  /// so here.
  pub fn inherit(&self, library: &Library) -> Result<()> {
    let conn = self.conn();
    let write = |key: &str, value: String| -> Result<()> {
      conn.execute(
            "INSERT INTO meta (key, value, regenerate) VALUES (?1, ?2, 0) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, regenerate = 0",
            params![key, value],
          )?;
      Ok(())
    };
    write(SALT_KEY, library.salt.clone())?;
    write(PAYLOAD_KEY, library.payload_version.to_string())?;
    Ok(())
  }

  /// Write session labels back, with the timestamp that says a human agreed to
  /// them.
  ///
  /// The one write that keeps `confirmed_at` from the file rather than stamping
  /// now, because this is a restore: a name accepted in 2024 that comes back dated
  /// today has lost the only fact distinguishing it from something the recovery
  /// invented. `set_name` remains the only statement that dates a label to the
  /// present, and it remains the only one a human's answer goes through.
  ///
  /// Both columns are written as the file has them, and a row with neither is
  /// skipped — an empty label is not a thing to restore, and writing one over a
  /// real name would delete it in the name of recovering it.
  pub fn restore_labels(
    &self,
    rows: &[SessionLabel],
  ) -> Result<usize> {
    let conn = self.conn();
    let mut restored = 0;
    for row in rows {
      if row.name.is_none() && row.suggested.is_none() {
        continue;
      }
      restored += conn.execute(
        "INSERT INTO occasion_names (occasion_id, name, suggested, confirmed_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(occasion_id) DO UPDATE SET \
         name = COALESCE(excluded.name, name), \
         suggested = COALESCE(excluded.suggested, suggested), \
         confirmed_at = COALESCE(excluded.confirmed_at, confirmed_at)",
        params![
          row.occasion_id,
          row.name,
          row.suggested,
          row.confirmed_at
        ],
      )?;
    }
    Ok(restored)
  }

  /// Counts for `photo-collect stats`. `min_category` is the probability at
  /// which a question counts as a category a photo has, so the breakdown uses
  /// exactly the floor the rest of the tool uses.
  pub fn stats(&self, min_category: f64) -> Result<Stats> {
    let conn = self.conn();
    // Every row, under the name its own column holds: a status this build has no
    // name for shows up there under that name rather than folded into one of the
    // seven — which is why this is the one breakdown carrying no status guard.
    let by_status = group_counts(
      &conn,
      "SELECT status, COUNT(*) FROM photos \
         GROUP BY status ORDER BY status",
      &[],
    )?;
    // Every guard from here on asks the type first: a row nobody can read is
    // reported by `check`, not weighed here as a photo. `by_decision` spans the
    // whole library — keepers, exclusions and retired rows all had one — so it is
    // bounded by the seven rather than by [`Status::in_library`]. A row outside
    // the seven is a decision this build cannot name, so it belongs in no count
    // of them.
    let (named, all) = Status::placeholders(&Status::ALL);
    let by_decision = group_counts(
      &conn,
      &format!(
        "SELECT decision, COUNT(*) FROM photos \
                 WHERE decision IS NOT NULL AND status IN ({named}) \
                 GROUP BY decision ORDER BY decision"
      ),
      &all,
    )?;
    let (placed_source_bytes, placed_out_bytes): (i64, i64) = conn.query_row(
            "SELECT COALESCE(SUM(size), 0), COALESCE(SUM(out_bytes), 0) FROM photos WHERE status = ?1",
            params![Status::Placed.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
    // Exact duplicates also record `near_of`; only near-duplicates record
    // the distance to it.
    let near_flagged: i64 = conn.query_row(
            "SELECT COUNT(*) FROM photos WHERE near_of IS NOT NULL AND near_dist IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
    // Categories are not a column of their own: they are read back out of the
    // answers, so a retired question never leaves a stale label behind and a new
    // one appears in the breakdown the moment the code asks for it. Rows whose
    // JSON has nothing in them (`--no-decide`, or a run from before the current
    // questions) are simply not counted.
    //
    // Nor are rows that are out of the library. An excluded photo keeps its
    // answers — its `decision` and those numbers are the story of why it was
    // thrown out — and counting them would make `categories:` describe the pile
    // in `exclude/` beside the keepers, right above a `placed:` line that counts
    // only what is left. Duplicates never reached the model, so they have no
    // answers to contribute either.
    //
    // The list is [`Status::in_library`], which is the same one `mark_gone` asks,
    // rather than a pair of statuses to exclude: that way a status this build has
    // no name for falls outside as a matter of course, on the ground that a row
    // nobody can read gets reported rather than weighed — not because somebody
    // added it to a list of things to leave out.
    let (library, library_values) =
      Status::placeholders(&Status::in_library());
    let by_category = {
      let sql = format!(
        "SELECT answers FROM photos \
         WHERE answers IS NOT NULL AND status IN ({library})"
      );
      let mut stmt = conn.prepare(&sql)?;
      let rows: Vec<String> = stmt
        .query_map(
          rusqlite::params_from_iter(library_values.iter()),
          |r| r.get(0),
        )?
        .filter_map(|r| r.ok())
        .collect();
      crate::decide::tally(&rows, min_category)
    };
    Ok(Stats {
      by_status,
      by_decision,
      by_category,
      placed_source_bytes,
      placed_out_bytes,
      near_flagged,
    })
  }

  /// Photos awaiting a human: whatever is actually sitting in the review
  /// folder. Keyed off the output path rather than the decision, because the
  /// decision is not the whole story — a `--no-decide` photo has no decision
  /// yet, and one that was left there and then failed still has its JPEG on
  /// disk — while the folder is exactly what a human will see when they open
  /// it. `review_dir` must be spelled the way `run` spells it (canonical).
  pub fn review_list(
    &self,
    review_dir: &Path,
    limit: usize,
    filter: DecisionFilter,
  ) -> Result<Vec<Record>> {
    let prefix = format!(
      "{}/",
      review_dir.to_string_lossy().trim_end_matches('/')
    );
    let conn = self.conn();
    // A prefix test, not LIKE: `%` and `_` in a path are not wildcards here.
    // Rows without an output path fall out on their own (NULL compares false).
    // The decision filter is interpolated because only `Is` binds a
    // parameter; the value it binds comes from an allow-list in `main`.
    let (clause, decision) = match filter {
      DecisionFilter::Any => ("", None),
      DecisionFilter::Is(d) => ("AND decision = ?3 ", Some(d)),
      DecisionFilter::Undecided => ("AND decision IS NULL ", None),
    };
    let mut stmt = conn.prepare(&format!(
      "SELECT {SELECT_COLS} FROM photos \
             WHERE substr(out_path, 1, length(?1)) = ?1 {clause}\
             ORDER BY COALESCE(taken_at, ''), src_path LIMIT ?2"
    ))?;
    // `params!` cannot take a variable arity, so the bound-parameter case
    // is its own arm.
    let rows: Vec<Record> = match decision {
      Some(d) => stmt
        .query_map(params![prefix, limit as i64, d], row_to_record)?
        .filter_map(|r| r.ok())
        .collect(),
      None => stmt
        .query_map(params![prefix, limit as i64], row_to_record)?
        .filter_map(|r| r.ok())
        .collect(),
    };
    Ok(rows)
  }

  /// Everything the occasion grouper reads: `(src_path, taken_at, mtime_ns)` for
  /// rows that are placed **or** already carry a session id, and whether each is
  /// still placed. The second half is what clears a photo that left the library
  /// — dragged into `exclude/`, retired as `gone`, reprocessed and not yet put
  /// back — instead of leaving it a member of an afternoon it has left. Those
  /// rows are read and then ignored by the grouping itself: a photo you threw out
  /// does not belong to the party, and it must not help reach `min_photos`.
  ///
  /// Both halves of that are the same question — [`Status::is_groupable`] — so
  /// the `WHERE` is built from the statuses that answer it rather than from one
  /// constant, and `placed` is asked of the type on the way out. A third status
  /// that meant "in the library" would join both lists at once, or neither, but
  /// could not be grouped by this query and ungrouped by the pass reading it.
  ///
  /// Rows with no `taken_at` are left out entirely: nothing can be derived from
  /// them, and an id would be a guess wearing a timestamp.
  pub fn occasion_rows(&self) -> Result<Vec<OccasionRow>> {
    let conn = self.conn();
    let groupable: Vec<Status> = Status::ALL
      .into_iter()
      .filter(|s| s.is_groupable())
      .collect();
    let (placeholders, values) = Status::placeholders(&groupable);
    let sql = format!(
      "SELECT src_path, taken_at, mtime_ns, occasion_id, status \
         FROM photos \
        WHERE taken_at IS NOT NULL \
          AND (status IN ({placeholders}) \
               OR occasion_id IS NOT NULL)"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
      .query_map(rusqlite::params_from_iter(values.iter()), |r| {
        let status: String = r.get(4)?;
        Ok(OccasionRow {
          src_path: r.get(0)?,
          taken_at: r.get(1)?,
          mtime_ns: r.get(2)?,
          occasion_id: r.get(3)?,
          // A status nothing can read is not groupable, and is not *hidden* by
          // that either: [`Manifest::unreadable_rows`] is where a value nobody
          // has a name for gets reported.
          placed: Status::from_str(&status)
            .is_ok_and(|s| s.is_groupable()),
        })
      })?
      .filter_map(|r| r.ok())
      .collect();
    Ok(rows)
  }

  /// Write computed session ids, in one transaction. Half a library grouped is
  /// worse than none grouped: the next pass derives its offset from whatever is
  /// there, so a refresh has to land whole or not at all.
  pub fn set_occasions(
    &self,
    changes: &[(String, Option<String>)],
  ) -> Result<()> {
    let mut conn = self.conn();
    let tx = conn.transaction()?;
    for (src_path, occasion_id) in changes {
      tx.execute(
        "UPDATE photos SET occasion_id = ?1 WHERE src_path = ?2",
        params![occasion_id, src_path],
      )?;
    }
    tx.commit()?;
    Ok(())
  }

  /// Which sessions to list, and how many.
  ///
  /// `since` is a prefix of a session id — `2024`, `202406`, `20240615` — and
  /// ids are timestamps, so a plain string comparison is the date filter. A day
  /// at most: an id has a `-` in the ninth place and `-` sorts before any digit,
  /// so a longer prefix would sort after every session on the day it names
  /// (`occasion::since_filter` is what cuts the value). An unbound `since`
  /// compares a session id against itself, which is true for every row and costs
  /// nothing.
  ///
  /// `session` is an exact id: one afternoon read in full. It is also how a
  /// write is aimed, so the rule "the label applies to the session you are
  /// looking at" needs nothing beyond this filter.
  ///
  /// The queries are on purpose: the aggregate picks and orders the page, and
  /// only the sessions actually being printed pay for what they print — their
  /// answers, and their labels. Joined instead, the aggregate would have to
  /// group by `n.name` and `n.suggested` alongside the id, and
  /// `EXPLAIN QUERY PLAN` says what that costs: a `USE TEMP B-TREE FOR GROUP BY`
  /// and a second one for the ordering, so the whole library is read and sorted
  /// before `LIMIT` can stop anything. Grouped on the id alone it walks
  /// `photos_occasion` in order and stops at the page, which is why the label is
  /// a lookup in the loop below rather than a join up here.
  pub fn sessions(
    &self,
    listing: &Listing,
    category_min: f64,
  ) -> Result<SessionList> {
    let conn = self.conn();
    let mut select = conn.prepare(
      "SELECT occasion_id, COUNT(*) FROM photos \
             WHERE occasion_id IS NOT NULL \
             AND occasion_id >= COALESCE(?1, occasion_id) \
             AND occasion_id = COALESCE(?2, occasion_id) \
             GROUP BY occasion_id ORDER BY occasion_id DESC LIMIT ?3",
    )?;
    let heads: Vec<(String, i64)> = select
      .query_map(
        params![listing.since, listing.session, listing.limit as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
      )?
      .filter_map(|r| r.ok())
      .collect();

    // One primary-key read per printed session, so at most `limit` of them —
    // the join's other half, paid by the page that needed it instead of by
    // every grouped row in the library.
    let mut label = conn.prepare(
      "SELECT name, suggested FROM occasion_names WHERE occasion_id = ?1",
    )?;

    let mut details = conn.prepare(
      "SELECT taken_at, mtime_ns, out_path, answers FROM photos \
             WHERE occasion_id = ?1 \
             ORDER BY COALESCE(taken_at, ''), src_path",
    )?;
    let mut sessions = Vec::with_capacity(heads.len());
    for (head_id, head_photos) in heads {
      // No row is the ordinary case — most afternoons nobody has named — but
      // any *other* failure has to surface rather than print a named session as
      // an unnamed one.
      let (name, suggested) =
        match label.query_row(params![&head_id], |r| {
          Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
          ))
        }) {
          Ok(both) => both,
          Err(Error::QueryReturnedNoRows) => (None, None),
          Err(e) => return Err(e.into()),
        };
      let rows: Vec<SessionRow> = details
        .query_map(params![&head_id], |r| {
          Ok(SessionRow {
            taken_at: r.get(0)?,
            mtime_ns: r.get(1)?,
            out_path: r.get(2)?,
            answers: r.get(3)?,
          })
        })?
        .filter_map(|r| r.ok())
        .collect();
      let answers: Vec<String> =
        rows.iter().filter_map(|r| r.answers.clone()).collect();
      // Filenames, not paths: one session came off one camera into one folder,
      // so the folder is the part the id already says.
      let names = rows
        .iter()
        .filter_map(|r| r.out_path.as_deref())
        .map(|p| {
          Path::new(p)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.to_string())
        })
        .collect();
      let last = span_end(&head_id, &rows);
      sessions.push(Session {
        id: head_id,
        photos: head_photos,
        last,
        categories: crate::decide::tally(&answers, category_min),
        names,
        name,
        suggested,
      });
    }

    // `grouped` under `placed` is the honest half of the footer: a library whose
    // timestamps disagree about the timezone groups poorly, and that shows up
    // only as photos belonging to no session at all. The session count is over
    // the whole library, not the page, because `--limit` hides the total and a
    // page of 30 out of 412 has to be able to say so.
    let (placed, grouped, sessions_total) = conn.query_row(
      "SELECT COUNT(*), COUNT(occasion_id), \
             (SELECT COUNT(DISTINCT occasion_id) FROM photos \
              WHERE occasion_id IS NOT NULL) \
             FROM photos WHERE status = ?1",
      params![Status::Placed.as_str()],
      |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(SessionList {
      sessions,
      sessions_total,
      placed,
      grouped,
    })
  }

  /// What one session's keepers say about themselves, for the pass that names
  /// them: every caption in capture order, and the distinct landmark claims among
  /// them in the order they first appear.
  ///
  /// Everything rather than a sample, because how many to quote is the naming
  /// pass's decision (`occasion` takes an even spread) and because "the first
  /// twelve" is the worst sample of a session there is: the cake, the cake, and
  /// the cake. A caption on a row that has since left `final/` is quoted too — it
  /// was true of the photo when it was written, and the session, not the row, is
  /// what is being described.
  pub fn session_text(
    &self,
    occasion_id: &str,
  ) -> Result<SessionText> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT alt, landmark FROM photos \
             WHERE occasion_id = ?1 AND alt IS NOT NULL \
             ORDER BY COALESCE(taken_at, ''), src_path",
    )?;
    let mut text = SessionText::default();
    let mut seen: HashSet<String> = HashSet::new();
    for (alt, landmark) in stmt
      .query_map(params![occasion_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
      })?
      .flatten()
    {
      text.captions.push(alt);
      // First spelling wins: `Sydney Opera House` and `sydney opera house` are
      // one claim, and a prompt that lists both reads like two sightings.
      if let Some(claim) = landmark {
        if seen.insert(claim.to_ascii_lowercase()) {
          text.landmarks.push(claim);
        }
      }
    }
    Ok(text)
  }

  /// Record a human's label for one session.
  ///
  /// The only statement in the tool that writes `name`, and its only caller is
  /// `occasions --name`.
  ///
  /// `confirmed_at` is when that person last said so. Nothing reads it: no
  /// listing prints it, no filter uses it, and the epoch sits there unread until
  /// someone wants it. It is written anyway because it is free at the moment of
  /// the write and impossible to recover afterwards, and "was this label agreed
  /// to last week or in 2024?" is the one question about a name that this tool
  /// cannot otherwise answer. Today its only reader is the `sqlite3` escape hatch
  /// the README points at for orphaned labels.
  ///
  /// There is no matching delete, and no pruning of rows whose id a later refresh
  /// stopped producing: a session that regains an earlier photo gets a new id and
  /// its name stays behind with the old one, so removing it would destroy the only
  /// value in this database that nothing can recompute. The orphan costs a few
  /// bytes, and an id that comes back brings the label with it.
  pub fn set_name(
    &self,
    occasion_id: &str,
    name: &str,
  ) -> Result<()> {
    let conn = self.conn();
    conn.execute(
            "INSERT INTO occasion_names (occasion_id, name, confirmed_at) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(occasion_id) DO UPDATE SET \
             name = excluded.name, confirmed_at = excluded.confirmed_at",
            params![occasion_id, name, naming::now_secs()],
        )?;
    Ok(())
  }

  /// Record what the model proposed. `name` is absent from the `SET` list for the
  /// same reason `alt` is absent from [`Manifest::upsert`]'s: this statement has
  /// nothing to say about it, and a pass that could overwrite a human's answer
  /// would eventually overwrite every one of them.
  pub fn set_suggestion(
    &self,
    occasion_id: &str,
    suggested: &str,
  ) -> Result<()> {
    let conn = self.conn();
    conn.execute(
            "INSERT INTO occasion_names (occasion_id, suggested) VALUES (?1, ?2) \
             ON CONFLICT(occasion_id) DO UPDATE SET suggested = excluded.suggested",
            params![occasion_id, suggested],
        )?;
    Ok(())
  }

  /// How much of the library has been named. `named` is a human's answer;
  /// `suggested` is a model's guess nobody has accepted yet, counted separately so
  /// the two never add up to one number that reads as finished work.
  ///
  /// Over sessions that still exist: a label left behind by a regrouped session is
  /// kept, but it is on no listing either, so claiming it here would report work
  /// nobody can see.
  pub fn name_counts(&self) -> Result<NameCounts> {
    let conn = self.conn();
    let (named, suggested) = conn.query_row(
            "SELECT COUNT(name), \
             SUM(CASE WHEN name IS NULL AND suggested IS NOT NULL THEN 1 ELSE 0 END) \
             FROM occasion_names n \
             WHERE EXISTS (SELECT 1 FROM photos p WHERE p.occasion_id = n.occasion_id)",
            [],
            |r| {
              Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
              ))
            },
        )?;
    Ok(NameCounts { named, suggested })
  }

  /// Every session anyone has written anything about, named or guessed, for the
  /// occasions export.
  ///
  /// The one value in this database no pass can recompute, and the one a `rebuild`
  /// therefore has to be handed rather than derive: `occasion_id` comes back from
  /// `taken_at`, which now lives in the filename, the manifest and
  /// `DateTimeOriginal`, but a label comes from a human.
  ///
  /// Deliberately *not* filtered the way [`Manifest::name_counts`] filters it. That
  /// query counts what is on a listing, and a label left behind when a session
  /// regrouped under a new id is on none; this one writes out what exists, orphans
  /// included, because dropping them is how a regroup loses a name outright. The
  /// filter is only "does it say anything": a row with neither column set is a row
  /// that was written by nothing.
  pub fn session_labels(&self) -> Result<Vec<SessionLabel>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT occasion_id, name, suggested, confirmed_at \
         FROM occasion_names \
        WHERE name IS NOT NULL OR suggested IS NOT NULL \
        ORDER BY occasion_id",
    )?;
    let rows = stmt.query_map([], |r| {
      Ok(SessionLabel {
        occasion_id: r.get(0)?,
        name: r.get(1)?,
        suggested: r.get(2)?,
        confirmed_at: r.get(3)?,
      })
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
  }

  /// Keepers waiting for a caption, oldest first — and oldest-first
  /// really is the order the description pass consumes them, because
  /// `describe::drain` takes from the *front* of the queue, which
  /// `the_pool_works_through_the_queue_in_order` pins. Worth stating
  /// outright: a `Vec::pop` here would quietly reverse it, and since
  /// `alt` is the resume marker, which end of a 30000-photo backfill you
  /// have when you stop the run is exactly what this ordering decides.
  ///
  /// Keepers only, and only rows that have an output to describe. A photo in
  /// `review/` is a question someone has not answered yet — captioning it means
  /// paying a generation for the pile that is about to be thrown out, which is
  /// the waste this step is built to avoid. A row with `status = placed` and no
  /// decision came from `--no-decide` and has had no keeper declared.
  ///
  /// `all` is `--re-describe`: it drops the `alt IS NULL` test and revisits
  /// every keeper, which is how a changed prompt reaches a library that was
  /// captioned under the old one. Note that the JPEG is what is read, not the
  /// original — the output is already resized and oriented, so a backfill never
  /// needs the source tree. It is stamped, so `crate::model::Prompt` takes the
  /// packet off before the bytes go anywhere.
  pub fn caption_targets(
    &self,
    all: bool,
  ) -> Result<Vec<CaptionTarget>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT src_path, out_path FROM photos \
             WHERE status = ?1 AND decision = ?2 AND out_path IS NOT NULL \
             AND (?3 OR alt IS NULL) \
             ORDER BY COALESCE(taken_at, ''), src_path",
    )?;
    let rows = stmt.query_map(
      params![Status::Placed.as_str(), Decision::Keep.as_str(), all],
      |r| {
        Ok(CaptionTarget {
          src_path: r.get(0)?,
          out_path: r.get(1)?,
        })
      },
    )?;
    Ok(rows.filter_map(|r| r.ok()).collect())
  }

  /// Store one caption. Returns false when no row was updated — the photo left
  /// the library while its caption was being generated, which is worth knowing
  /// rather than assuming, because it means the generation was spent on nothing.
  pub fn set_caption(
    &self,
    src_path: &str,
    alt: &str,
    landmark: Option<&str>,
  ) -> Result<bool> {
    let conn = self.conn();
    let updated = conn.execute(
      "UPDATE photos SET alt = ?1, landmark = ?2 WHERE src_path = ?3",
      params![alt, landmark, src_path],
    )?;
    Ok(updated > 0)
  }

  /// The one place a caption is *kept* across a rewrite rather than written.
  ///
  /// Its own statement rather than a column of [`SELECT_COLS`], for the reason
  /// spelled out there: a row fetch should not look like it knows the caption,
  /// because the passes that fetch rows must not touch it. This is the one pass
  /// that must: a photo being encoded again is coming off a source that holds no
  /// sentence, and the packet it is written with has to carry the one somebody
  /// paid for, or the file — where a rebuild looks — goes quiet while the column
  /// goes on claiming a caption and retires the photo from every later
  /// `--describe`.
  ///
  /// `Manifest::captions` reads the column too, and that one is a keyword scan for
  /// `grep`; this is the read that means "what does this row say".
  pub fn caption_of(&self, src_path: &str) -> Result<Option<String>> {
    let conn = self.conn();
    let alt = conn
      .query_row(
        "SELECT alt FROM photos WHERE src_path = ?1",
        params![src_path],
        |row| row.get::<_, Option<String>>(0),
      )
      .optional()?;
    Ok(alt.flatten())
  }

  /// How far the description pass has reached: the denominator every caption
  /// number is quoted against, so "312 described" is never read as "everything".
  pub fn caption_counts(&self) -> Result<CaptionCounts> {
    let conn = self.conn();
    let (keepers, described, landmarks) = conn.query_row(
      "SELECT COUNT(*), COUNT(alt), COUNT(landmark) FROM photos \
             WHERE status = ?1 AND decision = ?2",
      params![Status::Placed.as_str(), Decision::Keep.as_str()],
      |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(CaptionCounts {
      keepers,
      described,
      landmarks,
    })
  }

  /// A keyword scan over the captions: photos whose alt text or landmark contains
  /// every one of `terms`.
  ///
  /// A keyword scan, and named for what it is. Matching on meaning wants an
  /// embedding of `alt` scanned by cosine distance — the same shape as the
  /// perceptual-hash index — and that wants an embedding source this build does
  /// not have yet, so this is the stopgap and it is called `grep` rather than
  /// `search` so nobody mistakes a word match for a thought.
  ///
  /// `instr` and not `LIKE`: `%` and `_` are ordinary characters in a phrase a
  /// human typed, and `instr` needs no escaping to treat them that way. Both
  /// sides are lowered with `lower`, which in SQLite means ASCII only, so the
  /// terms are lowered the same way rather than with Rust's Unicode one.
  ///
  /// Every term has to appear (`sandcastle dusk` means a dusk sandcastle, not
  /// either), which is the stricter reading and the one that fails loudly: an
  /// `OR` would return the whole beach and look like a working search.
  pub fn captions(
    &self,
    terms: &[String],
    limit: usize,
  ) -> Result<(Vec<CaptionHit>, CaptionCounts)> {
    // One placeholder per term, reused inside each arm of the pair: a numbered
    // parameter can appear twice in a statement, which is what keeps the arity
    // countable in the string built below.
    let mut sql = String::from(
      "SELECT out_path, alt, landmark FROM photos \
             WHERE status = ?1 AND decision = ?2 AND alt IS NOT NULL",
    );
    for i in 0..terms.len() {
      sql.push_str(&format!(
        " AND (instr(lower(alt), ?{p}) > 0 \
                 OR instr(lower(COALESCE(landmark, '')), ?{p}) > 0)",
        p = i + 3
      ));
    }
    // The limit is interpolated rather than bound: LIMIT wants an integer and
    // this is a `usize` off clap, so there is no operator text to inject, and
    // binding it as text instead would leave the statement relying on SQLite's
    // idea of when a string is a number.
    sql.push_str(&format!(
      " ORDER BY COALESCE(taken_at, '') DESC, src_path LIMIT {limit}"
    ));
    let mut args: Vec<String> = vec![
      Status::Placed.as_str().into(),
      Decision::Keep.as_str().into(),
    ];
    args.extend(terms.iter().map(|t| t.to_ascii_lowercase()));
    // The guard goes before the counts: `caption_counts` takes the same lock, and
    // the connection behind it is not re-entrant.
    let hits = {
      let conn = self.conn();
      let mut stmt = conn.prepare(&sql)?;
      let rows = stmt.query_map(
        rusqlite::params_from_iter(args.iter()),
        |r| {
          Ok(CaptionHit {
            out_path: r.get(0)?,
            alt: r.get(1)?,
            landmark: r.get(2)?,
          })
        },
      )?;
      rows.filter_map(|r| r.ok()).collect::<Vec<_>>()
    };
    Ok((hits, self.caption_counts()?))
  }
}

/// One row of a session, as the listing reads it: enough to name the photo, to
/// tally what it is a photo *of*, and to tell which clock stamped it.
struct SessionRow {
  taken_at: Option<String>,
  mtime_ns: i64,
  out_path: Option<String>,
  answers: Option<String>,
}

/// The end of a session's span, measured on the clock the id is spelled on.
///
/// `taken_at` mixes two clocks — EXIF stamps are local, the mtime fallback is
/// UTC — so a plain `MAX(taken_at)` picks whichever family sits further right on
/// the wall rather than whichever photo went in last. With the library's offset
/// to the west the mtime family runs ahead of the camera's, and a thirty-minute
/// evening prints as a five-hour one. The id names one clock, so the span is
/// taken over the rows that share it, using the same test the grouper votes on.
///
/// This cannot stretch a session whose only photo on the id's clock is also its
/// first: that session prints as an instant, which is the truth about that clock.
/// The `or` covers a session with nothing at all on the id's clock — which a
/// refreshed library does not have, the id being one of these rows — where the
/// answer across both is better than printing a hole.
fn span_end(id: &str, rows: &[SessionRow]) -> Option<String> {
  let latest = |from_fallback: bool| {
    rows
      .iter()
      .filter(|r| match r.taken_at.as_deref() {
        Some(t) => {
          naming::from_fallback(t, r.mtime_ns) == from_fallback
        }
        None => false,
      })
      .filter_map(|r| r.taken_at.as_deref())
      .max()
      .map(str::to_string)
  };
  // Whichever clock the row whose `taken_at` became the id used.
  let id_is_fallback = rows.iter().any(|r| {
    r.taken_at.as_deref() == Some(id)
      && naming::from_fallback(id, r.mtime_ns)
  });
  if id_is_fallback {
    latest(true).or_else(|| latest(false))
  } else {
    latest(false).or_else(|| latest(true))
  }
}

fn row_to_record(row: &rusqlite::Row) -> rusqlite::Result<Record> {
  Ok(Record {
    src_path: row.get(0)?,
    size: row.get(1)?,
    mtime_ns: row.get(2)?,
    sha256: row.get(3)?,
    phash: row.get(4)?,
    format: row.get(5)?,
    taken_at: row.get(6)?,
    status: status_column(row, 7)?,
    decision: row.get(8)?,
    answers: row.get(9)?,
    near_of: row.get(10)?,
    near_dist: row.get(11)?,
    out_path: row.get(12)?,
    out_bytes: row.get(13)?,
    error: row.get(14)?,
    // `alt` and `ingested_at` are not in `SELECT_COLS`: the first is written by
    // `set_caption` and read by `session_text`, never by a row fetch, and the second
    // is only ever *supplied*, by a rebuild restoring a timestamp. A `Record` read
    // back from the database therefore carries neither, which is what keeps a fetch
    // from looking like it knows the caption.
    ..Default::default()
  })
}

/// Read a `status` column as a [`Status`], naming the row when it cannot.
///
/// The SQL boundary in both directions: rows go out as [`Status::as_str`] and
/// come back through here. Column 0 is `src_path` in every statement that reads
/// one, which is what lets the failure point at the row to fix rather than at a
/// value to go and look for.
fn status_column(
  row: &rusqlite::Row,
  index: usize,
) -> rusqlite::Result<Status> {
  let value: String = row.get(index)?;
  Status::from_str(&value).map_err(|mut unknown| {
    unknown.src_path = Some(row.get(0).unwrap_or_default());
    Error::FromSqlConversionFailure(
      index,
      Type::Text,
      Box::new(unknown),
    )
  })
}

/// A `SELECT col, COUNT(*) … GROUP BY … ORDER BY …` into pairs.
///
/// `statuses` fills a `status IN (…)` the caller built with
/// [`Status::placeholders`]; pass `&[]` for a breakdown that weighs no status at
/// all, which is exactly one of the three below and is the exception rather than
/// the default.
fn group_counts(
  conn: &Connection,
  sql: &str,
  statuses: &[&'static str],
) -> Result<Vec<(String, i64)>> {
  let mut stmt = conn.prepare(sql)?;
  let rows = stmt
    .query_map(rusqlite::params_from_iter(statuses.iter()), |r| {
      Ok((r.get(0)?, r.get(1)?))
    })?
    .filter_map(|r| r.ok())
    .collect();
  Ok(rows)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::Occasions;
  use crate::decide::Decision;
  use crate::occasion;
  use crate::provenance::dir_digest;
  use std::path::PathBuf;

  fn mem() -> Manifest {
    Manifest::open(Path::new(":memory:")).unwrap()
  }

  fn rec(path: &str, status: Status) -> Record {
    Record {
      src_path: path.into(),
      size: 100,
      mtime_ns: 42,
      status,
      ..Default::default()
    }
  }

  #[test]
  fn upsert_get_replace() {
    let m = mem();
    assert!(m.get("/a.jpg").unwrap().is_none());
    m.upsert(&rec("/a.jpg", Status::Placed)).unwrap();
    let r = m.get("/a.jpg").unwrap().unwrap();
    assert_eq!(r.status, Status::Placed);
    m.upsert(&rec("/a.jpg", Status::DupNear)).unwrap();
    let r = m.get("/a.jpg").unwrap().unwrap();
    assert_eq!(r.status, Status::DupNear);
  }

  /// Every status is a string out and the same status back, and the seven are
  /// all there is.
  ///
  /// The one test the "no migration" decision needs: the column is TEXT, these
  /// are its values, and nothing but [`Status::as_str`] and
  /// [`Status::from_str`] stands between them. If a variant is added and the
  /// round trip is not asked of it, this is the test that says so.
  #[test]
  fn every_status_round_trips_through_the_column() {
    let mut spelled: Vec<&str> =
      Status::ALL.iter().map(|s| s.as_str()).collect();
    assert_eq!(spelled.len(), 7, "the seven, no more");
    spelled.sort_unstable();
    spelled.dedup();
    assert_eq!(spelled.len(), 7, "one spelling each");
    for status in Status::ALL {
      let word = status.as_str();
      assert_eq!(
        word.parse::<Status>(),
        Ok(status),
        "`{word}` must read back as {status}"
      );
      assert_eq!(status.to_string(), word);
      let m = mem();
      m.upsert(&rec("/a.jpg", status)).unwrap();
      assert_eq!(
        m.get("/a.jpg").unwrap().unwrap().status,
        status,
        "{status} must survive the column it is written to"
      );
    }
  }

  /// A value the type has no name for fails, and says which one it was.
  ///
  /// There is no `Status::Unknown`, and reading a nonsense value as any of the
  /// seven is what this rules out: `placed` would re-weigh a row as a photo,
  /// `gone` would hide it, and both would look like a normal run.
  #[test]
  fn a_status_nobody_knows_fails_naming_itself() {
    let error = "shelved".parse::<Status>().unwrap_err();
    let message = error.to_string();
    assert!(message.contains("shelved"), "{message}");
    // And enumerates what it wanted, from the type: an operator reading this
    // has no reason to have opened this file.
    for status in Status::ALL {
      assert!(
        message.contains(status.as_str()),
        "{message} should list {status}"
      );
    }
  }

  /// The standing count comes out of the rows, which is the only place it lives.
  ///
  /// Worth a test on its own because the alternative — a run remembering how
  /// many it refused — is a number that goes wrong the moment a rebuild drops a
  /// row or a second library is added to `sources`, and nobody looking at it has
  /// any way to tell.
  #[test]
  fn counting_a_status_counts_the_rows() {
    let m = mem();
    assert_eq!(m.count_status(Status::Unsupported).unwrap(), 0);
    for name in ["/a.heic", "/b.heic", "/c.cr2"] {
      m.upsert(&rec(name, Status::Unsupported)).unwrap();
    }
    m.upsert(&rec("/d.jpg", Status::Placed)).unwrap();
    m.upsert(&rec("/e.jpg", Status::Error)).unwrap();
    assert_eq!(m.count_status(Status::Unsupported).unwrap(), 3);
    assert_eq!(m.count_status(Status::Placed).unwrap(), 1);
    // A row that moves out of the status leaves the count on the same run,
    // because there was never a count to update.
    m.upsert(&rec("/c.cr2", Status::Placed)).unwrap();
    assert_eq!(m.count_status(Status::Unsupported).unwrap(), 2);
    assert_eq!(m.count_status(Status::Placed).unwrap(), 2);
  }

  /// A row whose `status` this build cannot read is a finding, and is otherwise
  /// left alone.
  ///
  /// Every one of these is the alternative to the one bad default: counting it
  /// as a photo, grouping it, retiring it, exporting it, or handing it to a run
  /// that would then overwrite it. `check` is where such a row surfaces, and
  /// `get` — the read that every write is guarded by — refuses to answer rather
  /// than guess, which is why the row cannot be requeued either.
  #[test]
  fn a_row_nobody_can_read_is_reported_and_left_alone() {
    let m = mem();
    let mut row = rec("/src/a.jpg", Status::Placed);
    row.taken_at = Some("20240615-132000".into());
    row.decision = Some("keep".into());
    row.answers = Some(r#"{"screenshot":0.91}"#.into());
    row.out_path = Some("/out/final/20240615-132000.jpg".into());
    m.upsert(&row).unwrap();
    m.set_raw_status("/src/a.jpg", "shelved");

    assert_eq!(
      m.unreadable_rows().unwrap(),
      vec![UnreadableRow {
        src_path: "/src/a.jpg".into(),
        status: "shelved".into()
      }],
      "the row is reported, with the value that made it unreadable"
    );
    // Not read, so not requeued, not rewritten, not reclassified.
    let error = format!("{:#}", m.get("/src/a.jpg").unwrap_err());
    assert!(error.contains("shelved"), "{error}");
    assert!(error.contains("/src/a.jpg"), "{error}");

    // Not a photo, in the one number that weighs them; and not hidden either,
    // since the breakdown lists it under the name the column actually has.
    let stats = m.stats(0.5).unwrap();
    assert_eq!(stats.placed_source_bytes, 0);
    assert_eq!(stats.placed_out_bytes, 0);
    assert_eq!(stats.by_status, vec![("shelved".to_string(), 1)]);
    // And weighed by nothing else it has to be *in* to be counted. Both of these
    // are the row's own columns, which is what makes them easy to read without
    // asking the status first — and a `keep` folded into `decisions:` or a
    // `screenshot` folded into `categories:` is a photo the library is being
    // described as holding, on the strength of a value nobody could read.
    assert_eq!(stats.by_decision, Vec::new());
    assert_eq!(stats.by_category, Vec::new());

    // Not in an occasion. It is read — a row carrying a session id has to be,
    // so that the id can be cleared — but it is not groupable, and the refresh
    // takes the id away rather than deriving a new one from the timestamp.
    m.set_occasions(&[(
      "/src/a.jpg".into(),
      Some("20240615-132000".into()),
    )])
    .unwrap();
    let rows = m.occasion_rows().unwrap();
    assert_eq!(rows.len(), 1, "read for the id it carries");
    assert!(!rows[0].placed, "not groupable");
    let grouped =
      occasion::refresh(&m, &Occasions::default()).unwrap();
    assert_eq!(grouped.photos, 0, "it groups nothing");
    assert!(
      m.occasion_rows().unwrap().is_empty(),
      "and the id it was holding is gone"
    );

    // Not exported: `decisions.tsv` is the record of decisions this build can
    // name, and a row it cannot read is not one it should be rendering.
    assert!(m.decisions().unwrap().is_empty());
    // Not standing behind a cluster, and not a keeper awaiting a caption.
    assert!(m.cluster_rows().unwrap().is_empty());
    assert!(m.caption_targets(true).unwrap().is_empty());
    // And not retired by a run that saw its source go missing: retiring it
    // would be a reclassification made out of a parse failure.
    assert_eq!(m.mark_gone("/src", &[]).unwrap(), 0);
  }

  #[test]
  fn hashes_roundtrip() {
    let m = mem();
    let mut r = rec("/a.jpg", Status::Placed);
    r.phash = Some("a1b2c3d4e5f60708".into());
    r.sha256 = Some("deadbeef".into());
    m.upsert(&r).unwrap();
    let index = m.load_hashes().unwrap();
    assert_eq!(
      index.near,
      vec![(0xa1b2c3d4e5f60708, "/a.jpg".to_string())]
    );
    assert_eq!(
      index.sha.get("deadbeef").map(String::as_str),
      Some("/a.jpg")
    );
  }

  #[test]
  fn mark_gone_only_under_root() {
    let m = mem();
    m.upsert(&rec("/src/kept.jpg", Status::Placed)).unwrap();
    m.upsert(&rec("/src/deleted.jpg", Status::Placed)).unwrap();
    m.upsert(&rec("/other/photo.jpg", Status::Placed)).unwrap();
    let n =
      m.mark_gone("/src", &["/src/kept.jpg".to_string()]).unwrap();
    assert_eq!(n, 1);
    assert_eq!(
      m.get("/src/deleted.jpg").unwrap().unwrap().status,
      Status::Gone
    );
    assert_eq!(
      m.get("/src/kept.jpg").unwrap().unwrap().status,
      Status::Placed
    );
    assert_eq!(
      m.get("/other/photo.jpg").unwrap().unwrap().status,
      Status::Placed
    );
  }

  #[test]
  fn stats_and_review() {
    let m = mem();
    let mut keep = rec("/a.jpg", Status::Placed);
    keep.decision = Some("keep".into());
    keep.out_bytes = 20;
    keep.out_path =
      Some("/out/final/20240714-143022_aaaaaaaa.jpg".into());
    let mut review = rec("/b.jpg", Status::Placed);
    review.decision = Some(Decision::Review.as_str().into());
    review.out_bytes = 30;
    review.answers =
      Some(r#"{"portrait":0.52,"blur":0.44,"sensitive":0.1}"#.into());
    review.out_path =
      Some("/out/review/20240714-143023_bbbbbbbb.jpg".into());
    // Placed by a --no-decide pass: nothing decided it, so a human has to.
    m.upsert(&keep).unwrap();
    m.upsert(&review).unwrap();
    let mut undecided = rec("/d.jpg", Status::Placed);
    undecided.out_path =
      Some("/out/review/20240714-143024_cccccccc.jpg".into());
    m.upsert(&undecided).unwrap();
    // An exact duplicate records near_of but no distance; only the
    // near-duplicate should count as flagged.
    let mut exact = rec("/c.jpg", Status::DupExact);
    exact.near_of = Some("/a.jpg".into());
    let mut near = rec("/e.jpg", Status::DupNear);
    near.near_of = Some("/a.jpg".into());
    near.near_dist = Some(3);
    m.upsert(&exact).unwrap();
    m.upsert(&near).unwrap();
    // An exclusion keeps its answers — they are the story of why it went out —
    // but it is no longer in the library, so it must not be counted as one of
    // the library's categories.
    let mut excluded = rec("/g.jpg", Status::Excluded);
    excluded.decision = Some(Decision::Exclude.as_str().into());
    excluded.answers =
      Some(r#"{"screenshot":0.94,"document":0.6}"#.into());
    m.upsert(&excluded).unwrap();
    let s = m.stats(0.5).unwrap();
    assert_eq!(
      s.by_status
        .iter()
        .find(|(k, _)| k == Status::Placed.as_str())
        .map(|(_, v)| *v),
      Some(3)
    );
    assert_eq!(s.by_decision.len(), 3);
    // Source bytes and written bytes are different numbers; do not conflate.
    assert_eq!(s.placed_source_bytes, 300);
    assert_eq!(s.placed_out_bytes, 50);
    assert_eq!(s.near_flagged, 1);
    assert_eq!(
      s.by_category,
      vec![("portrait".to_string(), 1)],
      "the one in-library row with answers, and `blur` is a condition rather \
       than a category — the excluded screenshot is not counted at all"
    );
    let list = m
      .review_list(Path::new("/out/review"), 10, DecisionFilter::Any)
      .unwrap();
    let paths: Vec<&str> =
      list.iter().map(|r| r.src_path.as_str()).collect();
    assert_eq!(paths, vec!["/b.jpg", "/d.jpg"]);
    assert_eq!(
      crate::decide::Answers::from_json(
        list[0].answers.as_deref().unwrap()
      )
      .unwrap()
      .categories(0.5),
      ["portrait"]
    );
  }

  /// The review listing is the folder, not a query on the decision. That is
  /// the only way it cannot disagree with `ls`: a `--no-decide` photo that
  /// later errored has no decision at all but its JPEG is still sitting
  /// there, and a keeper that was moved away is not awaiting anyone.
  #[test]
  fn review_list_follows_the_folder() {
    let m = mem();
    let mut excluded = rec("/a.jpg", Status::Placed);
    excluded.decision = Some(Decision::Exclude.as_str().into());
    excluded.out_path =
      Some("/out/review/20240714-143022_aaaaaaaa.jpg".into());
    // A no-decide pass placed it, then a run with a broken model errored on
    // it. Neither the decision nor `placed` describes this row any more.
    let mut failed = rec("/b.jpg", Status::Error);
    failed.error = Some("http status: 400".into());
    failed.out_path =
      Some("/out/review/20240714-143023_bbbbbbbb.jpg".into());
    // Same prefix, different folder.
    let mut elsewhere = rec("/c.jpg", Status::Placed);
    elsewhere.decision = Some(Decision::Review.as_str().into());
    elsewhere.out_path =
      Some("/out/reviewer/20240714-143024_cccccccc.jpg".into());
    // A kept error copy lives in the errors folder, not here.
    let mut kept = rec("/d.jpg", Status::Error);
    kept.out_path =
      Some("/out/errors/20240714-143025_dddddddd.jpg".into());
    // Duplicates have no output at all.
    let dup = rec("/e.jpg", Status::DupExact);
    for r in [&excluded, &failed, &elsewhere, &kept, &dup] {
      m.upsert(r).unwrap();
    }

    let list = m
      .review_list(Path::new("/out/review/"), 10, DecisionFilter::Any)
      .unwrap();
    let paths: Vec<&str> =
      list.iter().map(|r| r.src_path.as_str()).collect();
    assert_eq!(paths, vec!["/a.jpg", "/b.jpg"]);
    // The limit still applies on top of the prefix.
    assert_eq!(
      m.review_list(Path::new("/out/review"), 1, DecisionFilter::Any)
        .unwrap()
        .len(),
      1
    );
  }

  /// Filtering by decision is how an operator separates the confident
  /// exclusions from the ones the model actually asked for help with.
  #[test]
  fn review_list_can_narrow_to_one_decision() {
    let m = mem();
    let mut excluded = rec("/a.jpg", Status::Placed);
    excluded.decision = Some(Decision::Exclude.as_str().into());
    excluded.out_path =
      Some("/out/review/20240714-143022_aaaaaaaa.jpg".into());
    let mut unsure = rec("/b.jpg", Status::Placed);
    unsure.decision = Some(Decision::Review.as_str().into());
    unsure.out_path =
      Some("/out/review/20240714-143023_bbbbbbbb.jpg".into());
    let mut undecided = rec("/c.jpg", Status::Placed);
    undecided.out_path =
      Some("/out/review/20240714-143024_cccccccc.jpg".into());
    for r in [&excluded, &unsure, &undecided] {
      m.upsert(r).unwrap();
    }
    let dir = Path::new("/out/review");
    let srcs = |filter| {
      m.review_list(dir, 10, filter)
        .unwrap()
        .iter()
        .map(|r| r.src_path.clone())
        .collect::<Vec<_>>()
    };
    assert_eq!(srcs(DecisionFilter::Is("exclude")), vec!["/a.jpg"]);
    assert_eq!(srcs(DecisionFilter::Is("review")), vec!["/b.jpg"]);
    assert_eq!(srcs(DecisionFilter::Undecided), vec!["/c.jpg"]);
    assert_eq!(srcs(DecisionFilter::Any).len(), 3);
    // A decision nothing in the folder has is an empty list, not an error.
    assert!(srcs(DecisionFilter::Is("keep")).is_empty());
  }

  /// The description pass works over keepers — what is in `final/` — and over the
  /// JPEG we wrote rather than the original, so a backfill needs no source tree.
  /// A photo still in `review/` is a question nobody has answered, and paying a
  /// generation for the pile that may be thrown out tomorrow is the waste the
  /// whole step is built to avoid.
  #[test]
  fn captions_are_queued_for_keepers_only() {
    let m = mem();
    let mut keeper = rec("/k.jpg", Status::Placed);
    keeper.decision = Some(Decision::Keep.as_str().into());
    keeper.out_path =
      Some("/out/final/20240615-180000_aaaaaaaa.jpg".into());
    let mut unsure = rec("/r.jpg", Status::Placed);
    unsure.decision = Some(Decision::Review.as_str().into());
    unsure.out_path =
      Some("/out/review/20240615-180100_bbbbbbbb.jpg".into());
    // Placed by `--no-decide`: nobody has declared this one a keeper.
    let mut undecided = rec("/u.jpg", Status::Placed);
    undecided.out_path =
      Some("/out/review/20240615-180200_cccccccc.jpg".into());
    // A keeper with no output has no JPEG to read.
    let mut no_output = rec("/n.jpg", Status::Placed);
    no_output.decision = Some(Decision::Keep.as_str().into());
    // Out of the library, and never in one.
    let mut excluded = rec("/e.jpg", Status::Excluded);
    excluded.decision = Some(Decision::Exclude.as_str().into());
    excluded.out_path =
      Some("/out/exclude/20240615-180300_dddddddd.jpg".into());
    let dup = rec("/d.jpg", Status::DupExact);
    for r in
      [&keeper, &unsure, &undecided, &no_output, &excluded, &dup]
    {
      m.upsert(r).unwrap();
    }
    let queued = |all: bool| -> Vec<String> {
      m.caption_targets(all)
        .unwrap()
        .iter()
        .map(|t| t.src_path.clone())
        .collect()
    };
    assert_eq!(queued(false), vec!["/k.jpg"]);
    assert_eq!(
      m.caption_targets(false).unwrap()[0].out_path,
      "/out/final/20240615-180000_aaaaaaaa.jpg",
      "the description is generated from the JPEG we wrote"
    );
    assert_eq!(queued(true), vec!["/k.jpg"]);

    // The resume marker: a keeper whose `alt` is set is not asked again, and
    // `--re-describe` is precisely the flag that drops that filter.
    let mut twice = keeper.clone();
    twice.src_path = "/k2.jpg".into();
    twice.out_path =
      Some("/out/final/20240615-180400_eeeeeeee.jpg".into());
    m.upsert(&twice).unwrap();
    m.set_caption(
      "/k2.jpg",
      "A bench on a headland over grey water.",
      None,
    )
    .unwrap();
    assert_eq!(queued(false), vec!["/k.jpg"]);
    assert_eq!(
      queued(true).len(),
      2,
      "--re-describe revisits what has already been described"
    );
    // A row that is not there gets nothing written, and says so: the generation
    // was spent on a photo that left the library.
    assert!(
      !m.set_caption("/gone.jpg", "Nothing.", None).unwrap(),
      "the caller has to be able to tell a write from a no-op"
    );
    let counts = m.caption_counts().unwrap();
    assert_eq!(
      (counts.keepers, counts.described, counts.landmarks),
      (3, 1, 0),
      "the denominator counts keepers, not every row — including `/n.jpg`, \
       which has no JPEG to describe and so sits in the denominator and never \
       in the queue"
    );
  }

  /// The order is the contract rather than an accident of the query: the pass
  /// works through this list from the front, so oldest first means an
  /// interrupted backfill has covered the past instead of last weekend.
  #[test]
  fn the_caption_queue_is_oldest_first() {
    let m = mem();
    let keeper = |src: &str, taken: Option<&str>| {
      let mut r = rec(src, Status::Placed);
      r.decision = Some(Decision::Keep.as_str().into());
      r.taken_at = taken.map(|t| t.to_string());
      r.out_path = Some(format!("/f/{src}.jpg"));
      m.upsert(&r).unwrap();
    };
    keeper("/yesterday.jpg", Some("20240615-180000"));
    keeper("/today.jpg", Some("20240616-090000"));
    keeper("/last-year.jpg", Some("20230802-161203"));
    // `COALESCE(taken_at, '')` sorts an undated photo to the head, so a keeper
    // with no timestamp is described before the library rather than never.
    keeper("/undated.jpg", None);
    let queued: Vec<String> = m
      .caption_targets(false)
      .unwrap()
      .iter()
      .map(|t| t.src_path.clone())
      .collect();
    assert_eq!(
      queued,
      vec![
        "/undated.jpg",
        "/last-year.jpg",
        "/yesterday.jpg",
        "/today.jpg"
      ],
      "consumed from the front, so it has to arrive oldest first"
    );
  }

  /// A caption costs a generation and a session id costs nothing, so a reprocess
  /// treats the two differently: `alt` and `landmark` ride through the rewrite,
  /// `occasion_id` is cleared because the rewrite just changed the `taken_at` the
  /// session is derived from.
  #[test]
  fn a_reprocess_keeps_the_caption_and_drops_the_derived_id() {
    let m = mem();
    let mut keeper = rec("/a.jpg", Status::Placed);
    keeper.decision = Some(Decision::Keep.as_str().into());
    keeper.taken_at = Some("20240615-180000".into());
    keeper.out_path =
      Some("/out/final/20240615-180000_aaaaaaaa.jpg".into());
    keeper.out_bytes = 4242;
    m.upsert(&keeper).unwrap();
    m.set_caption(
      "/a.jpg",
      "A boy rides a bicycle down a gravel drive.",
      Some("the old church tower".into()),
    )
    .unwrap();
    m.set_occasions(&[(
      "/a.jpg".into(),
      Some("20240615-180000".into()),
    )])
    .unwrap();

    // A fresh whole-row write, which is how every re-encode ends: new sizes, new
    // output, not one word about the caption.
    let mut again = keeper.clone();
    again.size = 999_999;
    again.out_bytes = 5150;
    m.upsert(&again).unwrap();
    let row = m.get("/a.jpg").unwrap().unwrap();
    assert_eq!(row.size, 999_999, "the ingest owns its own columns");
    assert_eq!(row.out_bytes, 5150);
    assert_eq!(
      m.caption_counts().unwrap().described,
      1,
      "the sentence the description pass paid for is still there"
    );
    assert_eq!(
      m.caption_counts().unwrap().landmarks,
      1,
      "and so is the claim beside it"
    );
    assert_eq!(
      m.occasion_rows().unwrap()[0].occasion_id,
      None,
      "the id describes a timestamp this rewrite replaced"
    );

    // A failed attempt, then a run that places it again: the caption outlives
    // both, because neither one can produce a better sentence.
    m.mark_error(&rec("/a.jpg", Status::Error)).unwrap();
    m.upsert(&keeper).unwrap();
    let (hits, counts) = m.captions(&["bicycle".into()], 10).unwrap();
    assert_eq!(hits.len(), 1, "still findable by what it says");
    assert_eq!(
      hits[0].landmark.as_deref(),
      Some("the old church tower")
    );
    assert_eq!(counts.described, 1);
  }

  /// A keyword scan, with nothing about it pretending to understand the question:
  /// every word has to appear, `%` is a character, and both the description and
  /// the landmark are searched.
  #[test]
  fn the_caption_scan_wants_every_word_and_no_wildcards() {
    let m = mem();
    let described =
      |src: &str, taken: &str, alt: &str, landmark: Option<&str>| {
        let mut r = rec(src, Status::Placed);
        r.decision = Some(Decision::Keep.as_str().into());
        r.taken_at = Some(taken.into());
        r.out_path = Some(format!("/f/{taken}.jpg"));
        m.upsert(&r).unwrap();
        m.set_caption(src, alt, landmark).unwrap();
      };
    described(
      "/a.jpg",
      "20240615-180000",
      "A woman and a child build a sandcastle at dusk.",
      None,
    );
    described(
      "/b.jpg",
      "20240616-110000",
      "Two gulls over a harbour wall.",
      Some("Golden Gate Bridge".into()),
    );
    // A keeper nothing has described yet, and a caption belonging to a photo that
    // is no longer in the library.
    let mut quiet = rec("/c.jpg", Status::Placed);
    quiet.decision = Some(Decision::Keep.as_str().into());
    quiet.out_path =
      Some("/out/final/20240617-090000_cccccccc.jpg".into());
    m.upsert(&quiet).unwrap();
    let mut vetoed = rec("/e.jpg", Status::Excluded);
    vetoed.out_path =
      Some("/out/exclude/20240618-090000_dddddddd.jpg".into());
    m.upsert(&vetoed).unwrap();
    m.set_caption("/e.jpg", "A sandcastle, but in the bin.", None)
      .unwrap();

    let found = |terms: &[&str]| -> Vec<String> {
      m.captions(
        &terms.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
        10,
      )
      .unwrap()
      .0
      .iter()
      .map(|h| h.out_path.clone())
      .collect()
    };
    let one = "/f/20240615-180000.jpg";
    assert_eq!(found(&["sandcastle"]), vec![one]);
    assert_eq!(
      found(&["sandcastle", "dusk"]),
      vec![one],
      "both words are about the same photo"
    );
    assert!(
      found(&["sandcastle", "harbour"]).is_empty(),
      "one word each across two photos is not a match"
    );
    assert_eq!(
      found(&["SANDCASTLE"]).len(),
      1,
      "the query is not case-sensitive"
    );
    assert_eq!(
      found(&["harbour", "bridge"]).len(),
      1,
      "the landmark is searched beside the description"
    );
    assert!(
      found(&["%"]).is_empty(),
      "a percent sign is a character, not a wildcard"
    );
    assert!(
      found(&["sandcastle", "bin"]).is_empty(),
      "an excluded photo's caption is not the library's"
    );
    // Newest first: a scan is a browse, and the photos you took last week are the
    // ones you are trying to find.
    assert_eq!(found(&["a"]), vec!["/f/20240616-110000.jpg", one],);
    // The counts the footer quotes. Three keepers, two with alt text: the third
    // is in the denominator precisely so the line says how much of the library is
    // still waiting.
    let counts = m.captions(&["sandcastle".into()], 10).unwrap().1;
    assert_eq!(
      (counts.keepers, counts.described, counts.landmarks),
      (3, 2, 1)
    );
    // `--limit` is honoured, and a page as long as the limit is the signal that
    // there may be more.
    assert_eq!(m.captions(&["a".into()], 1).unwrap().0.len(), 1);
  }

  #[test]
  fn mark_error_keeps_previous_result() {
    let m = mem();
    let mut placed = rec("/a.jpg", Status::Placed);
    placed.sha256 = Some("deadbeef".into());
    placed.phash = Some("a1b2c3d4e5f60708".into());
    placed.decision = Some("keep".into());
    placed.out_path =
      Some("/out/20240714-143022_a1b2c3d4.jpg".into());
    placed.out_bytes = 4242;
    m.upsert(&placed).unwrap();

    let mut failed = rec("/a.jpg", Status::Error);
    failed.size = 999;
    failed.error = Some("model unreachable".into());
    m.mark_error(&failed).unwrap();

    let r = m.get("/a.jpg").unwrap().unwrap();
    assert_eq!(r.status, Status::Error);
    assert_eq!(r.error.as_deref(), Some("model unreachable"));
    assert_eq!(
      r.size, 999,
      "the row should track the file as seen now"
    );
    // The earlier output still exists on disk, so the row must still point at it.
    assert_eq!(r.out_path.as_deref(), placed.out_path.as_deref());
    assert_eq!(r.out_bytes, 4242);
    assert_eq!(r.sha256.as_deref(), Some("deadbeef"));
    assert_eq!(r.phash.as_deref(), Some("a1b2c3d4e5f60708"));

    // A kept JPEG in the errors folder takes over. The old output is gone
    // (that is why this photo was being reprocessed), so the row has to
    // point at the copy or the next attempt cannot clean it up.
    let mut failed = rec("/a.jpg", Status::Error);
    failed.out_path =
      Some("/out/errors/20240714-143022_a1b2c3d4.jpg".into());
    m.mark_error(&failed).unwrap();
    assert_eq!(
      m.get("/a.jpg").unwrap().unwrap().out_path.as_deref(),
      Some("/out/errors/20240714-143022_a1b2c3d4.jpg")
    );

    // A brand-new path with no row gets the failure inserted instead.
    m.mark_error(&rec("/brand-new.jpg", Status::Error)).unwrap();
    assert_eq!(
      m.get("/brand-new.jpg").unwrap().unwrap().status,
      Status::Error
    );
  }

  /// A folder move is a write, so it dates the row — which is the whole `recorded`
  /// column of `decisions.tsv`, and the only date on a hand's gesture. Leaving it at
  /// the ingest that placed the photo would date tonight's veto to last spring, and a
  /// reader has nothing else to check it against.
  #[test]
  fn a_folder_move_dates_the_row() {
    let m = mem();
    let mut placed = rec("/a.jpg", Status::Placed);
    placed.decision = Some("keep".into());
    placed.out_path = Some("/out/final/a.jpg".into());
    m.upsert(&placed).unwrap();

    // Backdated, because `upsert` and `set_state` both stamp the current second and
    // the two writes would otherwise be indistinguishable.
    m.conn()
      .execute(
        "UPDATE photos SET ingested_at = ?1",
        params![1_720_967_422],
      )
      .unwrap();
    assert!(
      m.decisions().unwrap().is_empty(),
      "a keeper has no line: only the residue is exported"
    );

    // Exactly what the folder audit does when a JPEG turns up in `exclude/`.
    m.set_state(
      "/a.jpg",
      Status::Excluded,
      Some("keep"),
      "/out/exclude/a.jpg",
    )
    .unwrap();

    let rows = m.decisions().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
      rows[0].ingested_at > 1_720_967_422,
      "the move has to be the last thing that wrote this row"
    );
  }

  /// Two generations of manifest are opened without a rebuild: the one written
  /// before `out_bytes`, and the three-question one whose probabilities have no
  /// questions to answer any more.
  #[test]
  fn opens_a_database_written_by_older_builds() {
    // Simulate an older manifest: the columns are absent until `open` adds them.
    let dir = std::env::temp_dir().join(format!(
      "pc-migrate-{}-{}",
      std::process::id(),
      naming::now_secs()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite3");
    {
      let conn = Connection::open(&path).unwrap();
      conn.execute_batch(
                "CREATE TABLE photos (
                   id INTEGER PRIMARY KEY, src_path TEXT NOT NULL UNIQUE,
                   size INTEGER NOT NULL DEFAULT 0, mtime_ns INTEGER NOT NULL DEFAULT 0,
                   sha256 TEXT, phash TEXT, format TEXT, taken_at TEXT,
                   status TEXT NOT NULL, decision TEXT, p_keep REAL, p_sensitive REAL,
                   p_blur REAL, near_of TEXT, near_dist INTEGER, out_path TEXT,
                   error TEXT, ingested_at INTEGER NOT NULL);
                 INSERT INTO photos (src_path, status, decision, p_keep, p_sensitive, p_blur,
                                     ingested_at)
                     VALUES ('/old.jpg', 'placed', 'keep', 0.9, 0.1, 0.05, 0);",
            )
            .unwrap();
    }
    let m = Manifest::open(&path).unwrap();
    let r = m.get("/old.jpg").unwrap().unwrap();
    assert_eq!(r.out_bytes, 0);
    // The decision says where the JPEG belongs, so it outlives the questions
    // that produced it. The probabilities do not: they describe a question set
    // nothing asks, and keeping them would mean a category nobody asked for.
    assert_eq!(r.decision.as_deref(), Some("keep"));
    assert_eq!(r.answers, None);
    let left: Vec<String> = m
      .stats(0.5)
      .unwrap()
      .by_category
      .into_iter()
      .map(|(id, _)| id)
      .collect();
    assert!(
      left.is_empty(),
      "a pre-question row claims no category: {left:?}"
    );
    // `occasion_id` arrives the same way, and a database that old is simply a
    // library nothing has grouped yet: reading it for the grouper works, and
    // finds nothing, rather than failing on a missing column.
    assert!(m.occasion_rows().unwrap().is_empty());
    occasion::refresh(&m, &Occasions::default()).unwrap();
    // So do the caption columns. The old row is a keeper, so it is already a
    // photo `--describe` would queue — with no output to read, which is the
    // other half of the filter, and why the queue is empty rather than wrong.
    let counts = m.caption_counts().unwrap();
    assert_eq!(
      (counts.keepers, counts.described, counts.landmarks),
      (1, 0, 0),
      "a database from before the description pass is one nothing has described"
    );
    assert!(
      m.caption_targets(true).unwrap().is_empty(),
      "no JPEG, nothing to caption"
    );
    // And so does the naming table. It is a table rather than a column, so the
    // migration is `CREATE TABLE IF NOT EXISTS` — but a database from before it
    // still has to answer a read and a write, because the listing reads the
    // labels before anyone has ever written one.
    assert_eq!(
      (
        m.name_counts().unwrap().named,
        m.name_counts().unwrap().suggested
      ),
      (0, 0)
    );
    m.set_name("20240615-130000", "a name typed in").unwrap();
    assert_eq!(
      m.name_counts().unwrap().named,
      0,
      "on a session this \
      library does not have, the label is kept but not claimed"
    );
    drop(m);
    // Reopening is the same question twice over: the migration must not try to
    // add a column that is there or drop one that is not.
    let m = Manifest::open(&path).unwrap();
    assert_eq!(
      m.get("/old.jpg").unwrap().unwrap().decision.as_deref(),
      Some("keep")
    );
    drop(m);
    std::fs::remove_dir_all(&dir).unwrap();
  }

  /// A database on disk, for the two facts that are only interesting across a
  /// re-open: the salt, and the payload version beside it.
  fn temp_db(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
      "pc-{tag}-{}-{}",
      std::process::id(),
      naming::now_secs()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("db.sqlite3");
    (dir, db)
  }

  /// The two `meta` rows are minted on the first open of an empty database, and
  /// a second open reads them rather than making new ones.
  ///
  /// The column is asserted as well as the value: `regenerate = 0` is the promise
  /// that a future `rebuild` — which opens a *fresh* database on purpose — copies
  /// the salt across instead of minting a second one, and a salt nobody can point
  /// at is a library that silently re-reads itself.
  #[test]
  fn the_salt_and_the_payload_version_are_minted_once() {
    let (dir, db) = temp_db("salt");
    let first = Manifest::open(&db).unwrap().library().unwrap();
    assert_eq!(
      first.salt.len(),
      32,
      "128 bits, hex: enough that a dictionary attack on a path digest has \
       nothing to check a candidate against"
    );
    assert!(
      first.salt.chars().all(|c| c.is_ascii_hexdigit()),
      "{}",
      first.salt
    );
    assert_eq!(
      first.payload_version, PAYLOAD_VERSION,
      "a new library is on the current format"
    );

    // Re-opening is not re-minting: the digest written into thirty thousand
    // JPEGs has to mean the same thing next month.
    let again = Manifest::open(&db).unwrap().library().unwrap();
    assert_eq!(again.salt, first.salt);
    assert_eq!(again.payload_version, first.payload_version);

    // And both rows say they may not be regenerated.
    let m = Manifest::open(&db).unwrap();
    let frozen: Vec<String> = m
      .conn()
      .prepare(
        "SELECT key FROM meta WHERE regenerate = 0 ORDER BY key",
      )
      .unwrap()
      .query_map([], |r| r.get(0))
      .unwrap()
      .map(|r| r.unwrap())
      .collect();
    assert_eq!(frozen, vec!["pc".to_string(), "salt".to_string()]);
    drop(m);
    std::fs::remove_dir_all(&dir).unwrap();
  }

  /// A digest is only an identity handle if the same library keeps producing it,
  /// and only *that* library keeps producing it.
  #[test]
  fn a_dir_digest_is_stable_and_changes_with_the_salt() {
    let (dir, db) = temp_db("digest");
    let salt = Manifest::open(&db).unwrap().library().unwrap().salt;
    let zoo = "/photos/event-a";
    let once = dir_digest(&salt, zoo);
    assert_eq!(once.len(), 16, "sixteen hex digits");

    // Re-opened: the same salt, so the same digest — which is what lets a file
    // stamped last month still name the folder it came out of.
    let reopened =
      Manifest::open(&db).unwrap().library().unwrap().salt;
    assert_eq!(
      dir_digest(&reopened, zoo),
      once,
      "the same library digests the same folder to the same value"
    );
    // A different salt, which is what losing the row costs: every `dir=` in the
    // library stops resolving, and one read pass puts them right.
    assert_ne!(
      dir_digest(&format!("{:0>32}", "other"), zoo),
      once,
      "a re-salted library does not"
    );
    assert_ne!(
      dir_digest(&salt, "/photos/source-b/Pictures"),
      once,
      "and two folders are not one digest"
    );
    std::fs::remove_dir_all(&dir).unwrap();
  }

  /// A scratch folder that outlives the assertions in a test that wants a real
  /// file on disk, which the cascade insists on before it moves a row.
  struct Scratch(PathBuf);

  impl Scratch {
    fn new(tag: &str) -> Self {
      let p = std::env::temp_dir().join(format!(
        "pc-{}-{}-{}",
        tag,
        std::process::id(),
        naming::now_secs()
      ));
      std::fs::create_dir_all(&p).unwrap();
      Self(p)
    }

    fn file(&self, name: &str) -> String {
      let path = self.0.join(name);
      std::fs::write(&path, b"jpeg").unwrap();
      path.to_string_lossy().into_owned()
    }
  }

  impl Drop for Scratch {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  /// A sha answers with the rows in the order the cascade has to try them: the one
  /// with a file on disk first, then the rest.
  ///
  /// A keeper and the copies folded into it share one content hash, so which of them
  /// answers decides what happens to a source that turns up with those bytes again.
  /// The duplicate is deliberately filed second and sorts first by name here, so an
  /// unordered read and a plain alphabetical one would both answer with the row that
  /// has nothing to show — which is the defect whose two outcomes v3 step 6 removes.
  #[test]
  fn a_sha_answers_with_the_row_that_has_a_live_file() {
    let out = Scratch::new("keeper-sha");
    let live = out.file("20240714-143022_aaaaaaaa.jpg");
    let m = mem();
    let mut dup = rec("/src/A-copy.jpg", Status::DupExact);
    dup.sha256 = Some("deadbeef".into());
    m.upsert(&dup).unwrap();
    let mut keeper = rec("/src/a.jpg", Status::Placed);
    keeper.sha256 = Some("deadbeef".into());
    keeper.out_path = Some(live.clone());
    m.upsert(&keeper).unwrap();

    let rows = m.rows_for_sha("deadbeef").unwrap();
    assert_eq!(
      rows.iter()
        .map(|r| r.src_path.as_str())
        .collect::<Vec<_>>(),
      vec!["/src/a.jpg", "/src/A-copy.jpg"],
      "the row standing behind the JPEG first, whatever the names sort to"
    );
    assert!(m.rows_for_sha("nothing").unwrap().is_empty());

    // With the JPEG gone the answer is the same two rows, and the cascade walks
    // past both: a sha that only answers with a duplicate, or only with a row whose
    // file is gone, gets no claim on the new source, which is processed for real.
    std::fs::remove_file(&live).unwrap();
    let rows = m.rows_for_sha("deadbeef").unwrap();
    assert!(rows.iter().all(|r| {
      !r.out_path
        .as_deref()
        .is_some_and(|p| std::path::Path::new(p).exists())
    }));
  }

  /// Renaming a source renames its row and keeps everything else about the photo:
  /// the hashes, the decision, the output path, and the duplicates that name it.
  ///
  /// The duplicate's `near_of` is the half a rename silently breaks. Left pointing at
  /// the path the keeper no longer has, the cluster pass follows a link into nothing
  /// and reports a keeper that has not moved an inch as a group of sources with no
  /// file standing for them.
  #[test]
  fn a_renamed_source_takes_its_row_and_its_cluster_with_it() {
    let m = mem();
    let mut keeper = rec("/mnt/share/2008/a.jpg", Status::Placed);
    keeper.sha256 = Some("deadbeef".into());
    keeper.phash = Some("a1b2c3d4e5f60708".into());
    keeper.taken_at = Some("20080324-143022".into());
    keeper.decision = Some("keep".into());
    keeper.answers = Some(r#"{"portrait":0.9}"#.into());
    keeper.out_path =
      Some("/out/final/20080324-143022_a1b2c3d4.jpg".into());
    m.upsert(&keeper).unwrap();
    let mut dup = rec("/mnt/share/2008/a-copy.jpg", Status::DupExact);
    dup.sha256 = Some("other".into());
    dup.near_of = Some("/mnt/share/2008/a.jpg".into());
    m.upsert(&dup).unwrap();

    assert!(
      m.relocate(
        "/mnt/share/2008/a.jpg",
        "/mnt/backup/example-event-a/a.jpg",
        4242,
        99
      )
      .unwrap(),
      "the row was there, so the rename means something"
    );
    assert!(
      m.get("/mnt/share/2008/a.jpg").unwrap().is_none(),
      "the old key stops existing, or the next walk reports it gone"
    );
    let moved = m
      .get("/mnt/backup/example-event-a/a.jpg")
      .unwrap()
      .expect("the row, under the new path");
    assert_eq!(moved.sha256.as_deref(), Some("deadbeef"));
    assert_eq!(moved.taken_at.as_deref(), Some("20080324-143022"));
    assert_eq!(moved.decision.as_deref(), Some("keep"));
    assert_eq!(moved.answers, keeper.answers);
    assert_eq!(
      moved.out_path, keeper.out_path,
      "the JPEG does not move; only the row's key does"
    );
    assert_eq!((moved.size, moved.mtime_ns), (4242, 99));
    assert_eq!(
      m.get("/mnt/share/2008/a-copy.jpg")
        .unwrap()
        .unwrap()
        .near_of
        .as_deref(),
      Some("/mnt/backup/example-event-a/a.jpg"),
      "and the duplicate still names the row that owns its bytes"
    );

    // Asking twice is not a second rename: two copies of one moved photo can both
    // resolve to the same row, and only the first claim means anything.
    assert!(!m
      .relocate("/mnt/share/2008/a.jpg", "/elsewhere/a.jpg", 1, 1)
      .unwrap());
  }

  /// A `gone` row whose source turns up under a new name is not a lost photo that
  /// happens to have a new one: `gone` is a claim about the source, and the source has
  /// just been shown to exist.
  ///
  /// This is the outcome the cascade exists to erase. Left `gone`, the keeper stays out
  /// of `stats`, `occasions` and `grep`, shows in `check` as a file no live row claims,
  /// and is not recovered by `--re-ask` either, because the row it was filed against
  /// was terminal.
  #[test]
  fn a_source_that_moved_back_is_not_gone_any_more() {
    let m = mem();
    let mut row = rec("/src/a.jpg", Status::Gone);
    row.sha256 = Some("deadbeef".into());
    m.upsert(&row).unwrap();
    m.relocate("/src/a.jpg", "/src/moved/a.jpg", 7, 8).unwrap();
    assert_eq!(
      m.get("/src/moved/a.jpg").unwrap().unwrap().status,
      Status::Placed,
      "found again is the whole of what this write knows how to say"
    );

    // And a status that is not `gone` is left exactly as it was: a rename is not a
    // re-decision, and an exclusion in particular outlives both its original and its
    // new address.
    let mut vetoed = rec("/src/b.jpg", Status::Excluded);
    vetoed.decision = Some("exclude".into());
    m.upsert(&vetoed).unwrap();
    m.relocate("/src/b.jpg", "/src/moved/b.jpg", 7, 8).unwrap();
    let kept = m.get("/src/moved/b.jpg").unwrap().unwrap();
    assert_eq!(kept.status, Status::Excluded);
    assert_eq!(kept.decision.as_deref(), Some("exclude"));
  }

  /// A fresh database inherits the library's facts instead of minting its own.
  ///
  /// `open` mints on an empty database because a *new library* is owed a salt; a
  /// rebuild opens one on purpose, and the difference is not visible from inside
  /// `open`. So the caller says so, and the rows come back saying `regenerate = 0`
  /// again — which is the column that stops a third generation happening by accident.
  #[test]
  fn a_rebuilt_database_inherits_the_salt_rather_than_minting_one() {
    let (dir, db) = temp_db("inherit");
    let prior = Manifest::open(&db).unwrap().library().unwrap();

    let fresh = Manifest::open(&dir.join("fresh.sqlite3")).unwrap();
    assert_ne!(
      fresh.library().unwrap().salt,
      prior.salt,
      "opening really does mint, which is exactly why a rebuild may not rely on it"
    );
    fresh.inherit(&prior).unwrap();
    let after = fresh.library().unwrap();
    assert_eq!(after.salt, prior.salt);
    assert_eq!(after.payload_version, prior.payload_version);

    let frozen: i64 = fresh
      .conn()
      .query_row(
        "SELECT COUNT(*) FROM meta WHERE regenerate = 0",
        [],
        |r| r.get(0),
      )
      .unwrap();
    assert_eq!(
      frozen, 2,
      "both inherited rows still say nobody may regenerate them"
    );
    std::fs::remove_dir_all(&dir).unwrap();
  }

  /// A renamed row is renamed in the index too.
  ///
  /// The index is why a second copy of one photo is filed against the first, so an
  /// entry left on the path the row no longer has files the next copy of those bytes
  /// against a row that stopped existing mid-run: the same defect v3 step 6 removes,
  /// reproduced inside the run that removes it.
  #[test]
  fn repointing_the_index_follows_the_row() {
    let mut index = HashIndex::default();
    index
      .sha
      .insert("deadbeef".into(), "/old/a.jpg".to_string());
    index.near.push((0xa1b2, "/old/a.jpg".to_string()));

    index.repoint(
      "/old/a.jpg",
      "/new/a.jpg",
      "deadbeef",
      Some(0xa1b2),
    );
    assert_eq!(
      index.sha.get("deadbeef").map(String::as_str),
      Some("/new/a.jpg")
    );
    assert_eq!(
      index.near,
      vec![(0xa1b2u64, "/new/a.jpg".to_string())]
    );

    // A row with no perceptual hash — an undersized photo keeps one out of the index
    // on purpose — loses its entry rather than keeping a stale one, and does not grow
    // one back.
    index.repoint("/new/a.jpg", "/newer/a.jpg", "deadbeef", None);
    assert!(index.near.is_empty());
    assert_eq!(
      index.sha.get("deadbeef").map(String::as_str),
      Some("/newer/a.jpg")
    );
  }
}
