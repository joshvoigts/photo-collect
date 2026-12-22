use crate::decide::Decision;
use crate::naming;
use crate::provenance::{PENDING, SWAP};
use anyhow::{Context, Result};
use rusqlite::types::Type;
use rusqlite::{
  params, Connection, Error, OptionalExtension as _, Statement,
};
use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter};
use std::path::Path;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex, MutexGuard};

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
/// One value a database *could* hold is spelled none of these ways: `rejected`,
/// the name `excluded` carried in an earlier design, when only a human could reach
/// that folder. Nothing this build writes spells it, and there is no migration for
/// it — `Manifest::open` runs this build's schema and nothing else — so a library
/// holding it, or holding any other word outside these seven, is a `rebuild`
/// finding rather than a row to repair in place. [`Manifest::unreadable_rows`] is
/// that report, and `Status::ALL` is the vocabulary it checks against, so the list
/// here cannot fall behind the type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
  /// In the library: its file is standing in `final/`. The only status that
  /// counts as a photo: it is what `stats` weighs, what `occasions` groups and
  /// what the description pass captions.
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
  /// honour, and no file of its own — a failed request is not an answer about the
  /// photo, so it gets none. Every writer sets a status explicitly; nothing relies
  /// on this.
  #[default]
  Error,
  /// The source is no longer under a root this run searched. A claim about the
  /// *source* and nothing else — which is why [`Manifest::relocate`] may retire
  /// it on its own, and why a photo that comes back is not a new photo.
  Gone,
  /// The photo is out of the library, whether the model excluded it or a human
  /// vetoed it — `decision` says which. It keeps a JPEG in `exclude/`, which is
  /// what makes the folder the record of what is out; the original surviving or
  /// not is a separate question.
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

  /// Whether the row already holds the whole answer, so that an ordinary run
  /// leaves the photo alone.
  ///
  /// Both duplicate statuses because a duplicate was decided by its bytes and
  /// needs no model. `placed` and `excluded` are settled in the same sense: the
  /// row carries the probabilities, the word and the folder, and anything that
  /// can put the photo back on a queue is outside the status — the JPEG left the
  /// folder it names (both), the question set grew past the stored answers
  /// (`placed`), a hand moved the file (both). None of those is the status
  /// changing its mind, which is why [`crate::pipeline::cause`] answers every one
  /// of them out of the row instead of out of a model. `error`, `unsupported` and
  /// `gone` are open in a way none of those are: each is a row that has not
  /// answered at all, and every one of them is owed another attempt on sight.
  ///
  /// This is one side of an invariant; the other is the queue's own transition
  /// table, and [`crate::pipeline`] names the test that makes them argue rather
  /// than drift.
  pub fn is_terminal(self) -> bool {
    matches!(
      self,
      Status::Placed
        | Status::DupExact
        | Status::DupNear
        | Status::Excluded
    )
  }

  /// Whether a photo with this status belongs to an occasion. Only keepers do: a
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
  /// outlives the original.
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

/// A photo a run could not decide, and the text the run said why.
///
/// A failure gets no folder — a refused connection is not an answer about the
/// photo — so the row is the only record it has, and this is how it is read out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
  pub src_path: String,
  /// The recorded reason, blank when the row has none.
  pub reason: String,
}

/// A row this build cannot read, and what its `status` column actually says.
///
/// Reported rather than defaulted: the same instinct that keeps the report from
/// calling an unreadable file an unstamped one. Such a row is left out of every
/// listing and every write, and is not retired by `mark_gone` either — the only
/// thing that happens to it is this finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableRow {
  pub src_path: String,
  /// What the column holds, verbatim.
  pub status: String,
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
}

/// A photo's occasion is deliberately not mirrored on `Record`. It is derived
/// from `taken_at` by `occasion::refresh` at the end of every run, and `upsert`
/// clears the column — a row carrying an id through a re-ingest would be claiming
/// the occasion of a timestamp it no longer has. Read it back with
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

/// One occasion, as `photo-collect occasions` prints it: the aggregate over the
/// rows that share an `occasion_id`, plus what those rows say.
#[derive(Debug, Clone)]
pub struct Occasion {
  /// The occasion's start: the earliest photo's own `taken_at`, on the axis the
  /// grouping ran on. It is spelled exactly like the JPEGs, which is why the
  /// printed span starts here rather than at `MIN(taken_at)` — in an occasion that
  /// mixes EXIF stamps with mtime stamps, the minimum is read off a different
  /// clock and can name a time before the occasion began.
  pub id: String,
  pub photos: i64,
  /// The last photo of the occasion *on the clock the id is spelled in*; a
  /// different date from the id's means it ran past midnight.
  ///
  /// One clock and not the whole occasion on purpose: `taken_at` mixes EXIF local
  /// with mtime UTC, and a maximum taken across both prints a length that never
  /// happened. What it cannot fix is an occasion whose only photo on the id's clock
  /// is also its first, which prints as an instant — honest about that clock,
  /// since it has one data point.
  pub last: Option<String>,
  /// Dominant categories over the occasion's rows, strongest first — the same
  /// tally `stats` reads out of the answers, over fewer rows.
  pub categories: Vec<(String, i64)>,
  /// Output filenames, sorted the way the filenames sort. Leaving the library
  /// clears a row's id, so nothing here is `gone` or vetoed — which is what makes
  /// one name per row a fair claim after a refresh.
  pub names: Vec<String>,
  /// What this occasion is called, if anything has called it yet. `None` is the
  /// common case and it is not a gap to fill: most afternoons are not worth a
  /// name. What a name *is* is in
  /// [design.md](../docs/design.md#why-a-name-is-asked-of-the-library-not-the-photographs):
  /// derived from the categories and captions under the occasion, by the pass
  /// `[occasions].name` turns on, and never overwritten while it stands.
  pub name: Option<String>,
}

/// What `occasions` should select. Three ways of narrowing one listing, so they
/// travel together rather than as three positional arguments a caller can trade
/// places.
///
/// `Default` selects *nothing*: a `limit` of zero prints no occasions, so a caller
/// that means "the newest thirty" has to say so. `..Default::default()` is there to
/// leave the two filters out, not to stand in for a page size.
#[derive(Debug, Clone, Default)]
pub struct Listing {
  /// Keep occasions starting on or after this id prefix.
  pub since: Option<String>,
  /// Keep exactly this occasion.
  pub occasion: Option<String>,
  /// How many to print, newest first.
  pub limit: usize,
}

/// A page of occasions, with the totals a footer needs: `grouped` under `placed`
/// is how an operator sees that half the library has timestamps that will not
/// line up, and `occasions_total` is the whole behind the page — the difference
/// between "there are 30 occasions" and "you are looking at 30 of 412".
#[derive(Debug, Default)]
pub struct OccasionList {
  pub occasions: Vec<Occasion>,
  /// Occasions in the library, whatever `since` or `limit` did to the page.
  pub occasions_total: i64,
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

/// A keeper one question has never been asked about, plus the JPEG to ask it of.
///
/// The same shape as [`CaptionTarget`] for the same reason: it is a queue for a
/// pass, not a view of a row, and the answers it carries are the *merge target*
/// rather than something the ingest owns.
#[derive(Debug, Clone)]
pub struct BackfillTarget {
  pub src_path: String,
  /// The JPEG we wrote, not the original — see [`CaptionTarget::out_path`].
  pub out_path: String,
  /// What the row says today, so the new number is added to the stored ones
  /// instead of replacing them. `None` is a keeper the model never answered (the
  /// size floor and a rebuilt packet that ran out of room are the two ways), and it
  /// merges into an object holding only what this pass brings.
  pub answers: Option<String>,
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

/// What an occasion's photos say about themselves, as the naming pass reads it.
/// Every one of these is a captioner's sentence rather than a fact, which is
/// exactly the material a label has to be made out of: the categories say what
/// kind of afternoon it was and the captions say what was happening in it.
#[derive(Debug, Default)]
pub struct OccasionText {
  /// In capture order. All of them, capped by whoever asks.
  pub captions: Vec<String>,
  /// Distinct claims, in the order they first appear. The ones to read
  /// sceptically — a landmark is a small model naming a place it thinks it
  /// recognises — and the ones that turn "a party" into "a graduation".
  pub landmarks: Vec<String>,
}

/// How much of the library has been named. The denominator is what makes the
/// number honest, in the same way [`CaptionCounts`]' is: "412 named" beside
/// "480 occasions" is a progress report, and on its own it reads as a finished one.
#[derive(Debug, Default, Clone, Copy)]
pub struct NameCounts {
  /// Occasions the grouping makes right now.
  pub occasions: i64,
  /// How many of them carry a label.
  pub named: i64,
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
  /// Retired rows that still name a JPEG. A `gone` row claims only that its
  /// *source* is away, so its keeper can go on standing in `final/` — the one
  /// number here a person can contradict with `ls`, and the reason `placed:`,
  /// `occasions` and `grep` come up short beside a file that is plainly there.
  pub gone_with_output: i64,
}

/// The whole schema, run on every open.
///
/// `occasion_names` is the one table beside `photos`, and the reason it is a
/// table is drift: a label belongs to an occasion, and an occasion is four hundred
/// rows. Kept as a column on `photos` it would repeat four hundred times and
/// disagree with itself the first time one of them was edited. One row per
/// occasion, keyed by the same human-readable id, is the whole problem.
///
/// `name` is a cache entry, and `photos` is the source of truth for what an occasion
/// *is*: [`Manifest::set_occasions`] writes the ids a regroup produced and drops
/// the labels whose id it no longer makes, in one transaction, so a row here never
/// outlives the afternoon it describes.
///
/// `NOT NULL` is load-bearing rather than tidiness. [`Manifest::unnamed`] finds the
/// queue by the *absence of a row* and not by a null column, so a row holding nothing
/// would hide its afternoon from every later pass while the listing printed it
/// unnamed: an occasion nameless for good, and looking healthy.
///
/// Two tables and a scratch pad. The `meta` table is what step 6 deleted and step 7
/// put back, and the two are not in contradiction: step 6 removed the one value the
/// photos could not be made to carry — a salt only the operator could produce — and
/// what goes in here now is the opposite kind of value. Both rows record what the
/// library was *told*, not what it is: the criteria its stored answers were read
/// under, and the caption prompt its stored sentences were written under. Neither is
/// a fact worth recovering, and both are why no flag is needed to reopen old work —
/// see [`Manifest::meta`] and [`crate::pipeline`]'s reclassification pass.
///
/// So README's last sentence needs its exact form again rather than the sweeping
/// one: a lost database costs a read pass plus the labels plus, until the next run
/// records them again, the two `meta` rows. Losing them costs re-running arithmetic
/// that had already been done — reclassifying rows from the answers in the JPEGs, and
/// re-reading captions the files already carry. It costs no judgement, because every
/// judgement still travels inside the photo it is about. That is the whole
/// distinction step 6 was drawing, and these two rows sit on the right side of it.
///
/// Four of the five indexes serve a listing, and two serve a run. `photos_sha` is
/// [`Manifest::rows_for_sha`], which the cascade asks once for every file whose cache
/// key moved — so a `touch` over a seventy-five thousand photo tree asks it
/// seventy-five thousand times, and without the index every one of those is a scan of
/// all seventy-five thousand rows. `photos_out` is [`Manifest::output_claimed`], asked
/// before the tool deletes a JPEG: a lookup by output name, which no listing ever did
/// before the run grew a rule about which files are its own to remove.
///
/// Both are held to their plans by tests — `a_sha_lookup_is_not_a_full_scan` and
/// `an_output_claim_is_not_a_full_scan` — because an index no test asks for is an
/// index a later schema edit drops quietly, and the two queries whose plans are checked
/// are named in [`ROWS_FOR_SHA_SQL`] and [`OUTPUT_CLAIMED_SQL`] so the tests hold *the
/// statements the code runs* rather than a hand-retyped copy.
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
  name         TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS meta (
  key    TEXT PRIMARY KEY,
  value  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS photos_status ON photos(status);
CREATE INDEX IF NOT EXISTS photos_decision ON photos(decision);
CREATE INDEX IF NOT EXISTS photos_occasion ON photos(occasion_id);
CREATE INDEX IF NOT EXISTS photos_sha ON photos(sha256);
CREATE INDEX IF NOT EXISTS photos_out ON photos(out_path);
"#;

/// The `meta` key holding [`crate::decide::Criteria::fingerprint`]: the criteria the
/// rows' stored answers were last read under.
pub const CRITERIA: &str = "criteria";
/// The `meta` key holding [`crate::describe::PROMPT`]: the prompt the rows' stored
/// captions were last written under.
pub const CAPTION_PROMPT: &str = "caption_prompt";

const SELECT_COLS: &str = "src_path, size, mtime_ns, sha256, phash, format, taken_at, status, \
                           decision, answers, near_of, near_dist, out_path, out_bytes, error";

/// The whole of [`Manifest::rows_for_sha`], named so the test that holds it to the
/// `photos_sha` index asks about *this* statement rather than a copy of it. A plan
/// test over a hand-retyped query passes happily while the real query degrades.
static ROWS_FOR_SHA_SQL: LazyLock<String> = LazyLock::new(|| {
  format!(
    "SELECT {SELECT_COLS} FROM photos \
       WHERE sha256 = ?1 AND sha256 != '' \
       ORDER BY (out_path IS NULL), src_path"
  )
});

/// The whole of [`Manifest::output_claimed`], for the same reason
/// [`ROWS_FOR_SHA_SQL`] exists: this is a lookup by output name, which no listing in
/// this tool ever did before a run grew a rule about deleting files, so nothing else
/// in the schema would notice the index go.
static OUTPUT_CLAIMED_SQL: LazyLock<String> = LazyLock::new(|| {
  "SELECT EXISTS(SELECT 1 FROM photos WHERE out_path = ?1 \
     AND src_path != ?2)"
    .to_string()
});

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

  /// Trade the two paths the index knows about, after [`Manifest::exchange`]
  /// traded the rows behind them.
  ///
  /// The pair version of [`HashIndex::repoint`], and it cannot be two of those:
  /// `repoint` drops the moved row's perceptual entry whatever it holds, which is
  /// right for a single row that may legitimately have none, and wrong for an
  /// exchange — applying the second half would erase the first. Both rows here keep
  /// their own hashes, so both are dropped and then both re-put. `sha_a` and
  /// `phash_a` belong to the row that left `a` for `b`.
  ///
  /// Re-put means *entered if nobody took it first*, exactly as [`HashIndex::repoint`]
  /// and the rest of the index do. Both `retain` calls above clear only the entries
  /// that named `a` or `b`, so a hash still claimed by a third source survived — and
  /// overwriting that would hand a third photo's bytes to one of these two, filing
  /// every later copy of it a duplicate of the wrong photo. A pair move is allowed to
  /// move its own two claims and nothing else.
  pub fn swap_paths(
    &mut self,
    a: &str,
    b: &str,
    sha_a: &str,
    phash_a: Option<u64>,
    sha_b: &str,
    phash_b: Option<u64>,
  ) {
    self.sha.retain(|_, path| path != a && path != b);
    self.near.retain(|(_, path)| path != a && path != b);
    self
      .sha
      .entry(sha_a.to_string())
      .or_insert_with(|| b.to_string());
    self
      .sha
      .entry(sha_b.to_string())
      .or_insert_with(|| a.to_string());
    if let Some(h) = phash_a {
      self.near.push((h, b.to_string()));
    }
    if let Some(h) = phash_b {
      self.near.push((h, a.to_string()));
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

pub struct Manifest {
  conn: Mutex<Connection>,
}

impl Manifest {
  /// Open (creating if needed) the manifest database. `:memory:` works for tests.
  ///
  /// The schema is this build's and there are no migrations: `SCHEMA` is the whole
  /// of it. A database this build cannot read is a finding for `rebuild` and a job
  /// for `rebuild`, not something to guess column by column.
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
  /// this row" and this is such a write: a photo dragged into `exclude/` today
  /// that still carried the timestamp of the ingest that placed it would date the
  /// hand's gesture to the wrong day, and that column is the only date a hand's
  /// move has. Only reached on a real change: the
  /// read that calls this has already compared status, decision and path and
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
  /// Test-only on purpose: every writer here takes a [`Status`], so there is no way
  /// left to *put* such a value in through the API at all — which is the point, and
  /// leaves the test that asks what happens to one with no way to make one. It stands
  /// in for the three ways a library really acquires it: a row written by a build
  /// since retired, a hand in `sqlite3`, and a column that has rotted.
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

  /// How many rows are keyed by a [`crate::provenance`] placeholder rather than by a
  /// path: how much of this library is waiting for an ingest to meet its source again
  /// by content hash.
  ///
  /// Asked of the finished database rather than added up while writing it, because
  /// two passes write rows and either can write a placeholder — the keepers read out
  /// of the folders, and the duplicates named on a keeper's list. A caller that
  /// counts in one of them reports what it remembered instead of what the library
  /// holds, which is the difference between a `none` library's count and a number
  /// that happens to be short by every duplicate in it.
  ///
  /// The pattern comes from [`PENDING`] rather than the SQL's own text, so this and
  /// [`crate::provenance::is_pending`] are one rule asked of one row and of all of
  /// them.
  pub fn pending_sources(&self) -> Result<usize> {
    let conn = self.conn();
    let n = conn.query_row(
      "SELECT COUNT(*) FROM photos WHERE src_path LIKE ?1",
      [format!("{PENDING}%")],
      |r| r.get::<_, i64>(0),
    )?;
    Ok(n as usize)
  }

  /// Insert a row, or update every column the ingest owns on the existing one.
  ///
  /// `ON CONFLICT DO UPDATE` rather than `INSERT OR REPLACE`, and the list in the
  /// `SET` is the whole point: it is the set of columns a re-encode is allowed to
  /// overwrite, and everything else on the row survives being reprocessed.
  ///
  /// `occasion_id` is in the list *as NULL*, which is what `INSERT OR REPLACE`
  /// did before and is still right: this statement just rewrote `taken_at`, the
  /// one thing the occasion is derived from, so the id beside it describes a
  /// timestamp that may no longer exist. Clearing it is honest — "not grouped
  /// yet" — and the refresh at the end of the same run puts it back. A run that
  /// dies halfway therefore leaves a missing id rather than a wrong one.
  ///
  /// `alt` and `landmark` are absent from the list on purpose, and the
  /// asymmetry is the reason this statement exists: an occasion id can be
  /// recomputed from the row in milliseconds, and a caption cannot be recomputed
  /// at all short of paying for another generation. So a touched mtime, a re-ask
  /// over a question the row never answered, or a JPEG that went missing and was
  /// re-created must not throw away the sentence the description pass spent real
  /// time writing.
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
                naming::now_secs(),
            ],
        )?;
    Ok(())
  }

  /// Record a failure for `src_path` while keeping whatever an earlier successful
  /// run learned — hashes, probabilities, and the output path with them, so a
  /// photo that had a JPEG keeps the row's claim to it and a later success clears
  /// the file rather than orphaning it.
  ///
  /// A failure writes no file of its own, so there is no new `out_path` to take
  /// over: the two columns a failure could move are `status` and `error`.
  pub fn mark_error(&self, r: &Record) -> Result<()> {
    let conn = self.conn();
    let updated = conn.execute(
            "UPDATE photos SET status = ?1, size = ?2, mtime_ns = ?3, error = ?4, ingested_at = ?5 \
             WHERE src_path = ?6",
            params![
                Status::Error.as_str(),
                &r.size,
                &r.mtime_ns,
                &r.error,
                naming::now_secs(),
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
    let mut stmt = conn.prepare(&ROWS_FOR_SHA_SQL)?;
    let rows = stmt.query_map(params![sha], row_to_record)?;
    Ok(rows.filter_map(|r| r.ok()).collect())
  }

  /// Whether any row besides `except` names `out_path` as its output.
  ///
  /// Asked before a run deletes the JPEG an earlier run wrote for a photo it is
  /// redoing. "We replaced it" is only a reason to delete when the file is still
  /// *ours* — and a row can hand one over mid-run: two sources that trade places
  /// move a row, and with it its claim, onto the path another worker is working
  /// from. Deleting what another row still points at is the one way this tool
  /// takes a keeper out of `final/` without a verdict behind it.
  ///
  /// The manifest is a cache of what has been done to the photos, and this is the
  /// one question it is asked about a file rather than about a source: the rows are
  /// the register of which JPEGs are still spoken for, and an outstanding claim
  /// settles whether the folder is allowed to shrink. A file nobody claims is
  /// nobody's loss; a file somebody claims is theirs to keep.
  pub fn output_claimed(
    &self,
    out_path: &str,
    except: &str,
  ) -> Result<bool> {
    let conn = self.conn();
    let claimed: bool = conn.query_row(
      &OUTPUT_CLAIMED_SQL,
      params![out_path, except],
      |r| r.get(0),
    )?;
    Ok(claimed)
  }

  /// Move a row to a new source path — the whole of what a renamed parent
  /// directory *should* have meant.
  ///
  /// Everything else on the row survives untouched: the hashes, the decision, the
  /// probabilities, the caption, the output path, the occasion id (it is derived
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
    // is then processed normally, and a row that owns a JPEG refuses the duplicate
    // verdict that would have taken it — which is the honest answer about two files
    // that disagree about one name. See `not_my_bytes` in `pipeline::process_one`.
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

  /// Trade two rows' source paths, and the JPEG claims and cache keys that come
  /// with them: the pair move two sources that swapped places needs, and the one
  /// write that cannot be two [`Manifest::relocate`] calls.
  ///
  /// `at` and `with` are the two paths; `*_file` is the `(size, mtime_ns)` of the
  /// file *now* standing at each of them, and `*_sha` the `sha256` the row currently
  /// keyed by that path records. Each row follows the bytes it owns to the other
  /// path, so each takes the cache key of the file it lands on: the row at `at`
  /// leaves for `with` carrying `with_file`, and the row at `with` arrives at `at`
  /// carrying `at_file`. Everything else travels untouched, which is the whole point
  /// — a caption, a decision and a JPEG survive the exchange; only the answer to
  /// "which file are you" changes. Both of the follow-ups `relocate` owes come
  /// along: a `gone` row is proved placed by a source standing at either path, and
  /// the `near_of` links that name one of them are re-pointed in the same
  /// transaction.
  ///
  /// `false` unless the pair is still exactly as described, which is the whole of the
  /// safety here. Half a swap would leave two rows each recording the other's photo
  /// as its own — the state this exists to repair, written down as fact — and so is a
  /// *whole* swap of two rows that no longer hold the bytes the caller proved, which
  /// is what a second worker on the same pair does to a swap the first one already
  /// took: it trades the two rows straight back, and leaves the library with rows and
  /// packets pointing at each other's sources. So the guard is the two content hashes
  /// as well as the two paths.
  ///
  /// That is also why the caller needs no lock of its own. The proof is read some time
  /// before this runs — it costs a file read the single-row rename never does — and
  /// between the two the other worker may already have moved both rows. Re-checking
  /// the hashes here, inside the one transaction, on this connection's one mutex,
  /// makes the write validate the state it was proved against instead of trusting that
  /// nothing happened since. A `false` answer therefore means either "no such pair"
  /// or "already settled": the caller tells those apart by reading the row, which is
  /// the same reading it started from.
  ///
  /// This method reads no source file, so the hashes it is handed are the entire
  /// difference between a rename and a guess.
  pub fn exchange(
    &self,
    at: &str,
    with: &str,
    at_file: (i64, i64),
    with_file: (i64, i64),
    at_sha: &str,
    with_sha: &str,
  ) -> Result<bool> {
    let mut conn = self.conn();
    let tx = conn.transaction()?;
    let both: i64 = tx.query_row(
      "SELECT COUNT(*) FROM photos \
         WHERE (src_path = ?1 AND sha256 = ?3) \
            OR (src_path = ?2 AND sha256 = ?4)",
      params![at, with, at_sha, with_sha],
      |r| r.get(0),
    )?;
    if both != 2 {
      return Ok(false);
    }
    // A unique key cannot be traded in one statement: whichever row moves first
    // lands on the other's, so a single `UPDATE` fails on its own second half.
    // The scratch prefix is the third name neither path has, and the transaction
    // is what keeps it invisible — an abort leaves both paths where they were.
    // It starts with [`PENDING`] for the sake of the argument that nothing can
    // leak here: a row caught mid-exchange would claim nothing, not somewhere.
    tx.execute(
      "UPDATE photos SET src_path = ?3 || src_path \
        WHERE src_path IN (?1, ?2)",
      params![at, with, SWAP],
    )?;
    let tmp = |p: &str| format!("{SWAP}{p}");
    tx.execute(
      "UPDATE photos SET \
         src_path = CASE src_path WHEN ?1 THEN ?3 ELSE ?4 END, \
         size = CASE src_path WHEN ?1 THEN ?5 ELSE ?6 END, \
         mtime_ns = CASE src_path WHEN ?1 THEN ?7 ELSE ?8 END, \
         ingested_at = ?9, \
         status = CASE WHEN status = ?10 THEN ?11 ELSE status END \
       WHERE src_path IN (?1, ?2)",
      params![
        tmp(at),
        tmp(with),
        with,
        at,
        with_file.0,
        at_file.0,
        with_file.1,
        at_file.1,
        naming::now_secs(),
        Status::Gone.as_str(),
        Status::Placed.as_str()
      ],
    )?;
    tx.execute(
      "UPDATE photos SET near_of = CASE near_of WHEN ?1 THEN ?2 ELSE ?1 END \
        WHERE near_of IN (?1, ?2)",
      params![at, with],
    )?;
    tx.commit()?;
    Ok(true)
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

  /// Every photo a run could not decide, with the reason it left behind.
  ///
  /// A failure has no folder, so this is the only place one can be read: the
  /// source is untouched and always openable, the reason lives here and nowhere
  /// else. Ordered by `src_path` so two runs over an unchanged library print the
  /// same list — the same reason every other listing sorts.
  pub fn failures(&self) -> Result<Vec<Failure>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT src_path, error FROM photos WHERE status = ?1 \
        ORDER BY src_path",
    )?;
    let rows =
      stmt.query_map(params![Status::Error.as_str()], |r| {
        Ok(Failure {
          src_path: r.get(0)?,
          reason: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        })
      })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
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
    // reported by a rebuild, not weighed here as a photo. `by_decision` spans the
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
    // Retired rows that go on naming a JPEG, which is what makes the `gone` count
    // on the line above it legible: see [`Stats::gone_with_output`] and the
    // sentence `Cmd::Stats` prints from it. `out_path != ''` because a row from
    // before the empty-string cleanup exists too, and naming nothing is not
    // naming a file.
    let gone_with_output: i64 = conn.query_row(
            "SELECT COUNT(*) FROM photos WHERE status = ?1 AND out_path IS NOT NULL AND out_path != ''",
            params![Status::Gone.as_str()],
            |r| r.get(0),
        )?;
    // Categories are not a column of their own: they are read back out of the
    // answers, so a retired question never leaves a stale label behind and a new
    // one appears in the breakdown the moment the code asks for it. A row with
    // nothing in its JSON is simply not counted rather than counted as a zero.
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
      gone_with_output,
    })
  }

  /// Everything the occasion grouper reads: `(src_path, taken_at, mtime_ns)` for
  /// rows that are placed **or** already carry an occasion id, and whether each is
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

  /// Write the ids a regroup produced, and drop the labels whose occasion it no
  /// longer makes, in one transaction.
  ///
  /// Half a library grouped is worse than none grouped: the next pass derives its
  /// offset from whatever is there, so a refresh has to land whole or not at all.
  ///
  /// The `DELETE` belongs in the same breath as the ids because an occasion id is a
  /// *derived* key. An occasion that gains an earlier photo has a different id, and a
  /// row left behind at the old one describes an afternoon nothing lists any more —
  /// while the afternoon itself, under its new id, has no label and will be named
  /// again. That is what a name is now: a cache entry keyed by a value the grouping
  /// hands out, so when the key goes the entry goes, and one regrouped afternoon
  /// costs one request rather than a table that only ever grows. Doing it here and
  /// not in a separate pass is what keeps `occasion_names` a list of the library's
  /// occasions, which is the only reason [`Manifest::name_counts`] can count it
  /// plainly.
  ///
  /// The count it gives back is how many labels that deleted, which a caller prints
  /// rather than swallows: with `[occasions].name` off a label is the one value in
  /// this database nothing recomputes, so a regroup that quietly retires three of
  /// them has cost a person's typing and left no trace of having done it.
  pub fn set_occasions(
    &self,
    changes: &[(String, Option<String>)],
  ) -> Result<usize> {
    let mut conn = self.conn();
    let tx = conn.transaction()?;
    for (src_path, occasion_id) in changes {
      tx.execute(
        "UPDATE photos SET occasion_id = ?1 WHERE src_path = ?2",
        params![occasion_id, src_path],
      )?;
    }
    let dropped = tx.execute(
      "DELETE FROM occasion_names WHERE NOT EXISTS \
             (SELECT 1 FROM photos p \
              WHERE p.occasion_id = occasion_names.occasion_id)",
      [],
    )?;
    tx.commit()?;
    Ok(dropped)
  }

  /// Which occasions to list, and how many.
  ///
  /// `since` is a prefix of an occasion id — `2024`, `202406`, `20240615` — and
  /// ids are timestamps, so a plain string comparison is the date filter. A day
  /// at most: an id has a `-` in the ninth place and `-` sorts before any digit,
  /// so a longer prefix would sort after every occasion on the day it names
  /// (`occasion::since_filter` is what cuts the value). An unbound `since`
  /// compares an occasion id against itself, which is true for every row and costs
  /// nothing.
  ///
  /// `occasion` is an exact id: one afternoon read in full.
  ///
  /// The queries are on purpose: the aggregate picks and orders the page, and
  /// only the occasions actually being printed pay for what they print — their
  /// answers, and their label. Joined instead, the aggregate would have to
  /// group by `n.name` alongside the id, and `EXPLAIN QUERY PLAN` says what that
  /// costs: a `USE TEMP B-TREE FOR GROUP BY` and a second one for the ordering, so
  /// the whole library is read and sorted before `LIMIT` can stop anything.
  /// Grouped on the id alone it walks `photos_occasion` in order and stops at the
  /// page, which is why the label is a lookup in the loop below rather than a join
  /// up here. [`Manifest::unnamed`] is the other half of the same rule: it filters
  /// on the label instead of reading it, which is what lets it run unpaginated over
  /// a library that has been named already for the cost of one indexed scan.
  pub fn occasions(
    &self,
    listing: &Listing,
    category_min: f64,
  ) -> Result<OccasionList> {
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
        params![
          listing.since,
          listing.occasion,
          listing.limit as i64
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
      )?
      .filter_map(|r| r.ok())
      .collect();

    // One primary-key read per printed occasion, so at most `limit` of them —
    // the join's other half, paid by the page that needed it instead of by
    // every grouped row in the library.
    let mut label = conn.prepare(
      "SELECT name FROM occasion_names WHERE occasion_id = ?1",
    )?;

    let mut details = conn.prepare(OCCASION_ROWS)?;
    let mut occasions = Vec::with_capacity(heads.len());
    for (head_id, head_photos) in heads {
      // No row is the ordinary case — most afternoons nobody has named — but
      // any *other* failure has to surface rather than print a named occasion as
      // an unnamed one. A row that holds nothing is not a third case: `name` is
      // `NOT NULL`, so the absence of a row is the only way an occasion reads
      // unnamed, here and in [`Manifest::unnamed`] alike.
      let name = match label
        .query_row(params![&head_id], |r| r.get::<_, String>(0))
      {
        Ok(name) => Some(name),
        Err(Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e.into()),
      };
      let rows = rows_of(&mut details, &head_id)?;
      occasions.push(occasion_of(
        head_id,
        head_photos,
        &rows,
        category_min,
        name,
      ));
    }

    // `grouped` under `placed` is the honest half of the footer: a library whose
    // timestamps disagree about the timezone groups poorly, and that shows up
    // only as photos belonging to no occasion at all. The occasion count is over
    // the whole library, not the page, because `--limit` hides the total and a
    // page of 30 out of 412 has to be able to say so.
    let (placed, grouped, occasions_total) = conn.query_row(
      "SELECT COUNT(*), COUNT(occasion_id), \
             (SELECT COUNT(DISTINCT occasion_id) FROM photos \
              WHERE occasion_id IS NOT NULL) \
             FROM photos WHERE status = ?1",
      params![Status::Placed.as_str()],
      |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(OccasionList {
      occasions,
      occasions_total,
      placed,
      grouped,
    })
  }

  /// Every occasion with no label, oldest first: the naming pass's queue.
  ///
  /// Unpaginated, because there is nobody looking at a page — the pass runs at the
  /// end of a run, over the library, and an occasion it skips because it was not in
  /// the newest thirty is an occasion that stays nameless until someone thinks to ask.
  /// That is affordable only because the missing label is the whole filter: an
  /// already-named library answers this with one scan of `photos_occasion` and a
  /// primary-key probe per occasion, and returns nothing, so the pass prints nothing
  /// and no request is built.
  ///
  /// Oldest first for the same reason the caption queue is: a run that is killed
  /// leaves your history labelled rather than last weekend's photos.
  ///
  /// The predicate is on rows, not on groups, and that is sound only because
  /// `occasion_names` holds at most one row per id and every row of an occasion
  /// carries the same id — so excluding the rows of a labelled occasion excludes the
  /// occasion, and cannot halve an unlabelled one. And `name` being that row's only
  /// column, and `NOT NULL`, is what lets this filter on *no row* instead of on a
  /// null column: there is no such thing as a row here that says nothing, and the
  /// schema says so rather than this query having to.
  pub fn unnamed(&self, category_min: f64) -> Result<Vec<Occasion>> {
    let conn = self.conn();
    let mut select = conn.prepare(
      "SELECT occasion_id, COUNT(*) FROM photos p \
             WHERE occasion_id IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM occasion_names n \
                             WHERE n.occasion_id = p.occasion_id) \
             GROUP BY occasion_id ORDER BY occasion_id ASC",
    )?;
    let heads: Vec<(String, i64)> = select
      .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
      .filter_map(|r| r.ok())
      .collect();
    let mut details = conn.prepare(OCCASION_ROWS)?;
    let mut out = Vec::with_capacity(heads.len());
    for (id, photos) in heads {
      let rows = rows_of(&mut details, &id)?;
      out.push(occasion_of(id, photos, &rows, category_min, None));
    }
    Ok(out)
  }

  /// What one occasion's keepers say about themselves, for the pass that names
  /// them: every caption in capture order, and the distinct landmark claims among
  /// them in the order they first appear.
  ///
  /// Everything rather than a sample, because how many to quote is the naming
  /// pass's decision (`occasion` takes an even spread) and because "the first
  /// twelve" is the worst sample of an occasion there is: the cake, the cake, and
  /// the cake. A caption on a row that has since left `final/` is quoted too — it
  /// was true of the photo when it was written, and the occasion, not the row, is
  /// what is being described.
  pub fn occasion_text(
    &self,
    occasion_id: &str,
  ) -> Result<OccasionText> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT alt, landmark FROM photos \
             WHERE occasion_id = ?1 AND alt IS NOT NULL \
             ORDER BY COALESCE(taken_at, ''), src_path",
    )?;
    let mut text = OccasionText::default();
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

  /// Write one occasion's label.
  ///
  /// Called by [`crate::occasion::name`] for an occasion that has no label, and by
  /// nothing else — which is the whole of the hand's protection, and why there is no
  /// `--name` any more: the queue the pass walks is *occasions with no row here*, so a
  /// label that stands is never asked about again, whether a model wrote it last
  /// night or you wrote it with the `UPDATE` below. `upsert` leaves `alt` out of its
  /// `SET` list for the same shape of reason: a statement should not be able to say
  /// something it was not asked about.
  ///
  /// A label you did not like is re-derived by a delete and a run, not by a flag:
  ///
  /// ```sh
  /// sqlite3 $XDG_STATE_HOME/photo-collect/db.sqlite3 \
  ///   'DELETE FROM occasion_names WHERE occasion_id = '"'"'20240615-180000'"'"''
  /// ```
  ///
  /// And `occasion_names` has no third column because nothing reads one: when the
  /// label was decided was the one question a derived value answers by *being*
  /// derived — it is as old as the captions it was made from, and re-derivable.
  pub fn set_name(
    &self,
    occasion_id: &str,
    name: &str,
  ) -> Result<()> {
    let conn = self.conn();
    conn.execute(
            "INSERT INTO occasion_names (occasion_id, name) VALUES (?1, ?2) \
             ON CONFLICT(occasion_id) DO UPDATE SET name = excluded.name",
            params![occasion_id, name],
        )?;
    Ok(())
  }

  /// How much of the library has been named.
  ///
  /// Both numbers are over the occasions the grouping makes, and the denominator is
  /// the point: 400 of 412 is a library that has been named, and 400 of 4000 is a
  /// library where the pass has not run in a while. `named` needs no filter because
  /// [`Manifest::set_occasions`] already dropped the labels whose occasion is gone —
  /// every row in that table is an occasion someone can list.
  pub fn name_counts(&self) -> Result<NameCounts> {
    let conn = self.conn();
    let (occasions, named) = conn.query_row(
      "SELECT (SELECT COUNT(DISTINCT occasion_id) FROM photos \
                    WHERE occasion_id IS NOT NULL), \
                    COUNT(*) FROM occasion_names",
      [],
      |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )?;
    Ok(NameCounts { occasions, named })
  }

  /// A library-wide value, or `None` when nothing has recorded one.
  ///
  /// Two keys exist ([`CRITERIA`], [`CAPTION_PROMPT`]) and both answer the same
  /// question about a different column: *what was this library decided under last*.
  /// They are read once per run, by [`crate::pipeline`], to work out whether any of
  /// the rows already on disk were decided by something other than the settings in
  /// front them — which is the question six flags used to have handed in by hand.
  ///
  /// `None` is a real answer and not a zero: *never recorded* means no criteria have
  /// been applied to this library and no caption written under any prompt, which is
  /// why a missing row means "leave every row alone" rather than "everything is
  /// current". A database written by `rebuild` is exactly this state, and it is the
  /// right one for it: the rows it wrote came out of folders, not out of a policy, so
  /// it has no policy to be stale against.
  pub fn meta(&self, key: &str) -> Result<Option<String>> {
    let conn = self.conn();
    let value = conn
      .query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
      )
      .optional()?;
    Ok(value)
  }

  /// Record a library-wide value.
  ///
  /// The write belongs to whatever pass *finished* the work the key describes —
  /// reclassification for [`CRITERIA`], the caption pass for [`CAPTION_PROMPT`] — so
  /// a run that died halfway leaves the old value and does the work again. Both keys
  /// are caches in the sense the schema's note means: losing one costs a recomputation
  /// from columns the JPEGs already carry, never a decision.
  pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
    let conn = self.conn();
    conn.execute(
      "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
      params![key, value],
    )?;
    Ok(())
  }

  /// Every row the folders hold that has an answer behind it, for the
  /// reclassification pass.
  ///
  /// The two filters are the two halves of "this row was decided by somebody", which
  /// is the only kind of row the pass may reconsider. Rows with no `answers` are out:
  /// the size floor excludes by rule and writes no probabilities, and a rebuilt packet
  /// that lost its `ans=` says nothing about what it was asked — reclassifying either
  /// would be reading a decision out of an empty column. Duplicate, failed and retired
  /// rows are out because they hold no folder, so there is nothing to move and no word
  /// the folders would honour.
  pub fn folder_rows(&self) -> Result<Vec<Record>> {
    let conn = self.conn();
    let (ph, vals) =
      Status::placeholders(&[Status::Placed, Status::Excluded]);
    let mut stmt = conn.prepare(&format!(
      "SELECT {SELECT_COLS} FROM photos \
             WHERE answers IS NOT NULL AND status IN ({ph}) \
             ORDER BY src_path"
    ))?;
    let rows = stmt
      .query_map(rusqlite::params_from_iter(vals), row_to_record)?
      .filter_map(|r| r.ok())
      .collect();
    Ok(rows)
  }

  /// Keepers whose stored answers say nothing about one question, oldest first.
  ///
  /// The queue for [`crate::backfill`], and the same three tests
  /// [`Manifest::caption_targets`] uses are the whole rule: placed, kept, and
  /// holding an output JPEG. The photo being asked about is that JPEG rather than
  /// the source, so a backfill never touches the source tree, decodes nothing, and
  /// cannot change which folder anything is in.
  ///
  /// The `answers` column travels along so the merge has something to merge into
  /// without a second read per photo. The `instr` test is a prefilter on the JSON
  /// text, quoted so `"art"` cannot match inside `"screenshot"`; the caller parses
  /// the object and checks properly before spending a request, so what this can
  /// cost is a few keepers handed to a pass that then says "already answered",
  /// never a number written twice or a photo asked about twice.
  ///
  /// `all` drops the missing-key test and revisits every keeper, which is what a
  /// second run after a bad calibration wants.
  pub fn backfill_targets(
    &self,
    id: &str,
    all: bool,
  ) -> Result<Vec<BackfillTarget>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT src_path, out_path, answers FROM photos \
             WHERE status = ?1 AND decision = ?2 AND out_path IS NOT NULL \
             AND (?4 OR answers IS NULL \
                  OR instr(answers, ?3) = 0) \
             ORDER BY COALESCE(taken_at, ''), src_path",
    )?;
    let rows = stmt.query_map(
      params![
        Status::Placed.as_str(),
        Decision::Keep.as_str(),
        format!("\"{id}\""),
        all
      ],
      |r| {
        Ok(BackfillTarget {
          src_path: r.get(0)?,
          out_path: r.get(1)?,
          answers: r.get(2)?,
        })
      },
    )?;
    Ok(rows.filter_map(|r| r.ok()).collect())
  }

  /// Store one row's answers, and nothing else beside them.
  ///
  /// Targeted like [`Manifest::set_caption`] rather than written through
  /// [`Manifest::upsert`], which replaces every column an ingest owns: a pass that
  /// revisits a finished keeper to add one number must not rewrite that photo's
  /// folder, capture time or hashes on the way past, and a hand's move is exactly
  /// the sort of thing an `upsert` driven off stale memory would undo.
  ///
  /// Returns false when no row was updated — the photo left the library while its
  /// request was in flight, which is worth knowing rather than assuming away.
  pub fn set_answers(
    &self,
    src_path: &str,
    answers: &str,
  ) -> Result<bool> {
    let conn = self.conn();
    let updated = conn.execute(
      "UPDATE photos SET answers = ?1 WHERE src_path = ?2",
      params![answers, src_path],
    )?;
    Ok(updated > 0)
  }

  /// How many keepers still hold answers that do not cover the current questions.
  ///
  /// The number a one-question migration cannot fix, printed so the operator learns
  /// what the next `ingest` will spend rather than finding out from its summary line:
  /// a keeper that owes *any* question goes back to the model under `Cause::Reask`
  /// and is asked the whole set again.
  ///
  /// Same quoted-substring prefilter as [`Manifest::backfill_targets`], and the same
  /// reason it is safe to trust here: the ids are this build's own, they are matched
  /// inside their own quotes, and a row with no `answers` at all counts as predating
  /// them, which is what [`Answers::covers_current`] means of a row the model was
  /// never asked about.
  pub fn keepers_predating(&self, ids: &[&str]) -> Result<usize> {
    let conn = self.conn();
    let mut stmt = conn.prepare(
      "SELECT answers FROM photos WHERE status = ?1 AND decision = ?2",
    )?;
    let rows = stmt
      .query_map(
        params![Status::Placed.as_str(), Decision::Keep.as_str()],
        |r| r.get::<_, Option<String>>(0),
      )?
      .filter_map(|r| r.ok());
    Ok(
      rows
        .filter(|answers| match answers {
          None => true,
          Some(text) => {
            ids.iter().any(|id| !text.contains(&format!("\"{id}\"")))
          }
        })
        .count(),
    )
  }

  /// Keepers waiting for a caption, oldest first — and oldest-first
  /// really is the order the description pass consumes them, because
  /// `describe::drain` takes from the *front* of the queue, which
  /// `the_pool_works_through_the_queue_in_order` pins. Worth stating
  /// outright: a `Vec::pop` here would quietly reverse it, and since
  /// `alt` is the resume marker, which end of a 30000-photo backfill you
  /// have when you stop the run is exactly what this ordering decides.
  ///
  /// Keepers only, and only rows that have an output to describe: a row with
  /// `status = placed` but no decision was never declared a keeper by anything,
  /// and an exclusion has left the library, so captioning either would pay a
  /// generation for a photo nobody is going to look at. That is the waste this
  /// step is built to avoid.
  ///
  /// `all` drops the `alt IS NULL` test and revisits every keeper, and one thing
  /// sets it: the prompt recorded on the library is not the one in this binary, so
  /// every sentence in it answers a question nobody is asking any more. See
  /// [`crate::pipeline`]'s `captions`, which is where that comparison lives. Note
  /// that the JPEG is what is read, not the original — the output is already
  /// resized and oriented, so a backfill never needs the source tree. It is
  /// stamped, so `crate::model::Prompt` takes the packet off before the bytes go
  /// anywhere.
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
  /// goes on claiming a caption and retires the photo from every later pass that
  /// would write one.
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

/// One row of an occasion, as the listing reads it: enough to name the photo, to
/// tally what it is a photo *of*, and to tell which clock stamped it.
struct OccasionPhoto {
  taken_at: Option<String>,
  mtime_ns: i64,
  out_path: Option<String>,
  answers: Option<String>,
}

/// The rows under one `occasion_id`, in capture order. One statement text for the
/// two readers of an occasion's rows — the listing, and the naming queue — because
/// "in capture order" is a claim about both, and an occasion whose captions come out
/// in a different order than its filenames do is a bug neither reader would see.
const OCCASION_ROWS: &str =
  "SELECT taken_at, mtime_ns, out_path, answers FROM photos \
        WHERE occasion_id = ?1 \
        ORDER BY COALESCE(taken_at, ''), src_path";

/// Run [`OCCASION_ROWS`] on a statement the caller prepared once, so a page of
/// thirty occasions pays for one prepare rather than sixty.
fn rows_of(
  details: &mut Statement<'_>,
  occasion_id: &str,
) -> Result<Vec<OccasionPhoto>> {
  let rows = details.query_map(params![occasion_id], |r| {
    Ok(OccasionPhoto {
      taken_at: r.get(0)?,
      mtime_ns: r.get(1)?,
      out_path: r.get(2)?,
      answers: r.get(3)?,
    })
  })?;
  Ok(rows.filter_map(|r| r.ok()).collect())
}

/// What an occasion's rows say about it: filenames, span, category tally.
///
/// Everything an `Occasion` knows except its label, which is a lookup on the id and
/// not a fact about these rows — which is also why the naming queue, which is
/// selected *by* having no label, can build one without reading that table again.
fn occasion_of(
  id: String,
  photos: i64,
  rows: &[OccasionPhoto],
  category_min: f64,
  name: Option<String>,
) -> Occasion {
  let answers: Vec<String> =
    rows.iter().filter_map(|r| r.answers.clone()).collect();
  // Filenames, not paths: one occasion came off one camera into one folder,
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
  let last = span_end(&id, rows);
  Occasion {
    id,
    photos,
    last,
    categories: crate::decide::tally(&answers, category_min),
    names,
    name,
  }
}

/// The end of an occasion's span, measured on the clock the id is spelled on.
///
/// `taken_at` mixes two clocks — EXIF stamps are local, the mtime fallback is
/// UTC — so a plain `MAX(taken_at)` picks whichever family sits further right on
/// the wall rather than whichever photo went in last. With the library's offset
/// to the west the mtime family runs ahead of the camera's, and a thirty-minute
/// evening prints as a five-hour one. The id names one clock, so the span is
/// taken over the rows that share it, using the same test the grouper votes on.
///
/// This cannot stretch an occasion whose only photo on the id's clock is also its
/// first: that occasion prints as an instant, which is the truth about that clock.
/// The `or` covers an occasion with nothing at all on the id's clock — which a
/// refreshed library does not have, the id being one of these rows — where the
/// answer across both is better than printing a hole.
fn span_end(id: &str, rows: &[OccasionPhoto]) -> Option<String> {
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
    // `set_caption` and read by `occasion_text`, never by a row fetch, and the second
    // is stamped by every write and read by nothing here — a column for whoever opens
    // the database with `sqlite3`. A `Record` read back from the database therefore
    // carries neither, which is what keeps a fetch from looking like it knows the
    // caption.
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

  /// The whole `EXPLAIN QUERY PLAN` for one statement, every row of it joined.
  ///
  /// Every row and not just the first, because SQLite prints the outer query beside
  /// the subquery: a guard written as `SELECT EXISTS (SELECT 1 …)` reports its index
  /// use on the second line, so a test reading only the first sees `SCAN CONSTANT
  /// ROW` — a scan of a row that is not the table at all.
  fn plan(
    m: &Manifest,
    sql: &str,
    args: impl rusqlite::Params,
  ) -> String {
    let conn = m.conn();
    let mut stmt =
      conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    stmt
      .query_map(args, |r| r.get::<_, String>(3))
      .unwrap()
      .filter_map(|r| r.ok())
      .collect::<Vec<_>>()
      .join(" · ")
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
  /// as a photo, grouping it, retiring it, or handing it to a run
  /// that would then overwrite it. A rebuild is where such a row surfaces, and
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

    // Not in an occasion. It is read — a row carrying an occasion id has to be,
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

  /// A retired row goes on naming the JPEG it wrote, and `stats` has to say so.
  /// The file is standing in a folder a person can open, while every count that
  /// reads the row — `placed:`, `occasions`, `grep` — counts nothing for it, which
  /// is the one way this library can disagree with `ls`.
  ///
  /// Neither of the two ways a row names nothing counts: the NULL a photo that
  /// never had a file of its own carries, and the empty string some old rows
  /// carry in its place.
  #[test]
  fn stats_count_retired_rows_that_still_name_a_jpeg() {
    let m = mem();
    let mut retired = rec("/src/a.jpg", Status::Gone);
    retired.out_path =
      Some("/out/final/20240714-143022_aaaaaaaa.jpg".into());
    let mut blank = rec("/src/b.jpg", Status::Gone);
    blank.out_path = Some(String::new());
    let mut no_file = rec("/src/c.jpg", Status::Gone);
    no_file.out_path = None;
    let mut kept = rec("/src/d.jpg", Status::Placed);
    kept.out_path =
      Some("/out/final/20240714-143023_bbbbbbbb.jpg".into());
    for row in [&retired, &blank, &no_file, &kept] {
      m.upsert(row).unwrap();
    }
    assert_eq!(m.stats(0.5).unwrap().gone_with_output, 1);
  }

  #[test]
  fn stats_weigh_the_library() {
    let m = mem();
    let mut keep = rec("/a.jpg", Status::Placed);
    keep.decision = Some("keep".into());
    keep.out_bytes = 20;
    keep.out_path =
      Some("/out/final/20240714-143022_aaaaaaaa.jpg".into());
    // A keeper the model answered: its categories count, because a keeper is in
    // the library the breakdown describes.
    let mut answered = rec("/b.jpg", Status::Placed);
    answered.decision = Some(Decision::Keep.as_str().into());
    answered.out_bytes = 30;
    answered.answers =
      Some(r#"{"portrait":0.52,"blur":0.44,"sensitive":0.1}"#.into());
    answered.out_path =
      Some("/out/final/20240714-143023_bbbbbbbb.jpg".into());
    m.upsert(&keep).unwrap();
    m.upsert(&answered).unwrap();
    // Placed with nothing deciding it: a row a rebuild reports, and one no
    // breakdown of the decisions can name.
    let mut undecided = rec("/d.jpg", Status::Placed);
    undecided.out_path =
      Some("/out/final/20240714-143024_cccccccc.jpg".into());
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
    assert_eq!(
      s.by_decision.len(),
      2,
      "keep and exclude, and nothing else"
    );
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
    assert_eq!(
      crate::decide::Answers::from_json(
        m.get("/b.jpg")
          .unwrap()
          .unwrap()
          .answers
          .as_deref()
          .unwrap()
      )
      .unwrap()
      .categories(0.5),
      ["portrait"],
      "the answers travel with the row unchanged"
    );
  }

  /// The description pass works over keepers — what is in `final/` — and over the
  /// JPEG we wrote rather than the original, so a backfill needs no source tree.
  /// Paying a generation for a photo that has left the library, or that nothing
  /// has declared a keeper, is the waste the whole step is built to avoid.
  #[test]
  fn captions_are_queued_for_keepers_only() {
    let m = mem();
    let mut keeper = rec("/k.jpg", Status::Placed);
    keeper.decision = Some(Decision::Keep.as_str().into());
    keeper.out_path =
      Some("/out/final/20240615-180000_aaaaaaaa.jpg".into());
    // Placed with no decision: a row a rebuild reports, and one nobody has
    // declared worth a caption.
    let mut undecided = rec("/u.jpg", Status::Placed);
    undecided.out_path =
      Some("/out/final/20240615-180200_cccccccc.jpg".into());
    // A keeper with no output has no JPEG to read.
    let mut no_output = rec("/n.jpg", Status::Placed);
    no_output.decision = Some(Decision::Keep.as_str().into());
    // Out of the library, and never in one.
    let mut excluded = rec("/e.jpg", Status::Excluded);
    excluded.decision = Some(Decision::Exclude.as_str().into());
    excluded.out_path =
      Some("/out/exclude/20240615-180300_dddddddd.jpg".into());
    let dup = rec("/d.jpg", Status::DupExact);
    for r in [&keeper, &undecided, &no_output, &excluded, &dup] {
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
    // `all` is precisely the arm that drops that filter — the one a moved prompt
    // sets.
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
      "the arm a moved prompt sets revisits what has already been described"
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

  /// A caption costs a generation and an occasion id costs nothing, so a reprocess
  /// treats the two differently: `alt` and `landmark` ride through the rewrite,
  /// `occasion_id` is cleared because the rewrite just changed the `taken_at` the
  /// occasion is derived from.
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

    // A brand-new path with no row gets the failure inserted instead.
    m.mark_error(&rec("/brand-new.jpg", Status::Error)).unwrap();
    assert_eq!(
      m.get("/brand-new.jpg").unwrap().unwrap().status,
      Status::Error
    );
  }

  /// A failure has no folder, so the listing is the whole of how one can be read.
  #[test]
  fn failures_are_listed_with_their_reasons() {
    let m = mem();
    let mut failed = rec("/b.jpg", Status::Error);
    failed.error = Some("the model refused this photo".into());
    m.mark_error(&failed).unwrap();
    m.mark_error(&rec("/a.jpg", Status::Error)).unwrap();
    m.upsert(&rec("/c.jpg", Status::Placed)).unwrap();

    assert_eq!(
      m.failures().unwrap(),
      vec![
        Failure {
          src_path: "/a.jpg".into(),
          reason: String::new(),
        },
        Failure {
          src_path: "/b.jpg".into(),
          reason: "the model refused this photo".into(),
        },
      ],
      "every failure, in path order, and no keeper"
    );
  }

  /// A folder move is a write, so it dates the row — the only date a hand's gesture
  /// has. Leaving it at the ingest that placed the photo would date tonight's veto to
  /// last spring, and a reader with `sqlite3` has nothing else to check it against.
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

    // Exactly what the folder read does when a JPEG turns up in `exclude/`.
    m.set_state(
      "/a.jpg",
      Status::Excluded,
      Some("keep"),
      "/out/exclude/a.jpg",
    )
    .unwrap();

    let written: i64 = m
      .conn()
      .query_row(
        "SELECT ingested_at FROM photos WHERE src_path = ?1",
        params!["/a.jpg"],
        |r| r.get(0),
      )
      .unwrap();
    assert!(
      written > 1_720_967_422,
      "the move has to be the last thing that wrote this row"
    );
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

  /// The cascade asks "which rows claim these bytes?" once for every file whose
  /// cache key moved, so a `touch` over a seventy-five thousand photo tree asks it
  /// seventy-five thousand times. With no index on `sha256` every one of those is a
  /// scan of every row — two and a half billion of them — and nothing about the
  /// library's behaviour changes when the index is dropped, which is precisely why
  /// the plan is asserted here rather than trusted.
  #[test]
  fn a_sha_lookup_is_not_a_full_scan() {
    let m = mem();
    let mut row = rec("/src/a.jpg", Status::Placed);
    row.sha256 = Some("deadbeef".into());
    m.upsert(&row).unwrap();
    let plan = plan(&m, &ROWS_FOR_SHA_SQL, params!["deadbeef"]);
    assert!(
      plan.contains("photos_sha"),
      "the cascade's one per-file query is not using the index: {plan}"
    );
  }

  /// The other question a run asks per photo: "is this JPEG still somebody's?"
  /// Nothing looked a photo up by its *output* name before the run grew a rule about
  /// deleting one, so no existing listing would notice this index go missing — and a
  /// library that has been re-rendered, re-filed or re-deduped asks it once per
  /// changed photo, each time against the whole table.
  #[test]
  fn an_output_claim_is_not_a_full_scan() {
    let m = mem();
    let mut row = rec("/src/a.jpg", Status::Placed);
    row.out_path =
      Some("/out/final/20240714-143022_aaaaaaaa.jpg".into());
    m.upsert(&row).unwrap();
    let plan = plan(
      &m,
      &OUTPUT_CLAIMED_SQL,
      params![
        "/out/final/20240714-143022_aaaaaaaa.jpg",
        "/src/b.jpg"
      ],
    );
    assert!(
      plan.contains("photos_out"),
      "the delete guard is not using the index: {plan}"
    );
  }

  /// Two sources that traded places, written as the pair move they are.
  ///
  /// Each row ends up keyed by the path its own bytes now stand at, carrying that
  /// file's cache key with it — without the numbers the next run reads the pair as
  /// changed again, and an exchange becomes a way to do nothing twice. Everything
  /// that belongs to the *photo* stays with the photo: hashes, decision, answers,
  /// and the JPEG it wrote. And a duplicate naming one of the two paths follows it,
  /// or the cluster pass reads both keepers as sources with no file standing for
  /// them.
  #[test]
  fn an_exchange_follows_the_bytes_and_takes_the_cluster_with_it() {
    let m = mem();
    let mut a = rec("/src/a.jpg", Status::Placed);
    a.sha256 = Some("sha-A".into());
    a.size = 111;
    a.mtime_ns = 1;
    a.decision = Some("keep".into());
    a.out_path = Some("/out/final/a.jpg".into());
    let mut b = rec("/src/b.jpg", Status::Placed);
    b.sha256 = Some("sha-B".into());
    b.size = 222;
    b.mtime_ns = 2;
    b.decision = Some("exclude".into());
    b.out_path = Some("/out/final/b.jpg".into());
    let mut dup = rec("/src/b-copy.jpg", Status::DupExact);
    dup.sha256 = Some("sha-B".into());
    dup.near_of = Some("/src/b.jpg".into());
    let mut dup_a = rec("/src/a-copy.jpg", Status::DupExact);
    dup_a.sha256 = Some("sha-A".into());
    dup_a.near_of = Some("/src/a.jpg".into());
    for r in [&a, &b, &dup, &dup_a] {
      m.upsert(r).unwrap();
    }

    // The files swapped, so `/src/a.jpg` now holds the 222-byte file and
    // `/src/b.jpg` the 111-byte one. The four numbers say which file stands at
    // which name, and the two hashes say which row each name is keyed by — the
    // same pair of facts the caller read off the disk and the rows to prove the
    // exchange in the first place.
    assert!(
      m.exchange(
        "/src/a.jpg",
        "/src/b.jpg",
        (222, 3),
        (111, 4),
        "sha-A",
        "sha-B"
      )
      .unwrap(),
      "both rows are there and hold the bytes they are proved on"
    );

    let at_a = m.get("/src/a.jpg").unwrap().expect("a row at a.jpg");
    assert_eq!(at_a.sha256.as_deref(), Some("sha-B"));
    assert_eq!(
      (at_a.size, at_a.mtime_ns),
      (222, 3),
      "the cache key of the file it landed on, or the next run calls this a change"
    );
    assert_eq!(
      at_a.out_path.as_deref(),
      Some("/out/final/b.jpg"),
      "and the JPEG those bytes were written for"
    );
    assert_eq!(
      at_a.decision.as_deref(),
      Some("exclude"),
      "the answer belongs to the photo, not the name: this is `b.jpg`'s row, \
       and it brought its own answer with it"
    );
    let at_b = m.get("/src/b.jpg").unwrap().expect("a row at b.jpg");
    assert_eq!(at_b.sha256.as_deref(), Some("sha-A"));
    assert_eq!((at_b.size, at_b.mtime_ns), (111, 4));
    assert_eq!(at_b.out_path.as_deref(), Some("/out/final/a.jpg"));
    assert_eq!(at_b.decision.as_deref(), Some("keep"));
    // A duplicate's `near_of` names a path, and both paths changed hands: each
    // link follows the keeper it was written against, in both directions, or the
    // cluster pass reads two keepers with no file standing for them.
    assert_eq!(
      m.get("/src/b-copy.jpg")
        .unwrap()
        .expect("the duplicate")
        .near_of
        .as_deref(),
      Some("/src/a.jpg"),
      "the copy of photo B follows its keeper to `a.jpg`"
    );
    assert_eq!(
      m.get("/src/a-copy.jpg")
        .unwrap()
        .expect("the other duplicate")
        .near_of
        .as_deref(),
      Some("/src/b.jpg")
    );

    let conn = m.conn();
    let mut stmt = conn
      .prepare("SELECT src_path FROM photos WHERE src_path LIKE '#%'")
      .unwrap();
    let scratch: Vec<String> = stmt
      .query_map([], |r| r.get(0))
      .unwrap()
      .filter_map(|r| r.ok())
      .collect();
    assert!(
      scratch.is_empty(),
      "the third name an exchange parks a row behind is unwritten: {scratch:?}"
    );
  }

  /// Half an exchange is refused, and the rows that *were* there are untouched.
  ///
  /// The pair is the proof: with only one row holding up its end, "these two files
  /// traded places" is a story about one file, and writing it down would leave the
  /// other row pointing at a photo that is not its own.
  #[test]
  fn an_exchange_needs_both_rows() {
    let m = mem();
    let mut a = rec("/src/a.jpg", Status::Placed);
    a.sha256 = Some("sha-A".into());
    m.upsert(&a).unwrap();

    assert!(
      !m.exchange(
        "/src/a.jpg",
        "/src/gone.jpg",
        (5, 6),
        (7, 8),
        "sha-A",
        "sha-B"
      )
      .unwrap(),
      "one row is not a pair"
    );
    let still =
      m.get("/src/a.jpg").unwrap().expect("the row, left alone");
    assert_eq!((still.size, still.mtime_ns), (100, 42));
    assert_eq!(still.sha256.as_deref(), Some("sha-A"));
  }

  /// A retired row traded back into a library that has its source again comes with
  /// the pair, for the reason [`Manifest::relocate`] gives: `gone` is a claim about
  /// the source being away, and a file standing here with its bytes answers that.
  #[test]
  fn an_exchange_retires_the_retirement() {
    let m = mem();
    let mut retired = rec("/src/a.jpg", Status::Gone);
    retired.sha256 = Some("sha-A".into());
    retired.out_path = Some("/out/final/a.jpg".into());
    m.upsert(&retired).unwrap();
    let mut standing = rec("/src/b.jpg", Status::Placed);
    standing.sha256 = Some("sha-B".into());
    m.upsert(&standing).unwrap();

    assert!(m
      .exchange(
        "/src/a.jpg",
        "/src/b.jpg",
        (1, 2),
        (3, 4),
        "sha-A",
        "sha-B"
      )
      .unwrap());
    assert_eq!(
      m.get("/src/b.jpg").unwrap().unwrap().status,
      Status::Placed,
      "the retired row followed its bytes to `b.jpg` and cannot still be gone"
    );
  }

  /// The exchange re-checks the bytes it was proved on, so a pair cannot be traded
  /// twice.
  ///
  /// Two workers on one swapped pair each read the same two rows and each hashed the
  /// file over the way, so each arrives at the same proof and both ask for the same
  /// trade. Taken twice that is no trade at all — the rows land back where they
  /// started, one step behind two JPEGs that have already been re-titled to name the
  /// other source, which is the disagreement this whole rule exists to close. So the
  /// guard is the hashes as well as the paths, and the second caller is turned away by
  /// a row that now carries the *other* photo's hash under its name.
  ///
  /// This is the state a second worker is left in, and it is worth naming plainly:
  /// `false` here does not mean "no pair". It means "not this pair, not now", and the
  /// caller tells the two apart by reading its own row again rather than by being told
  /// — which is the reading it started from anyway.
  #[test]
  fn an_already_traded_pair_is_not_traded_again() {
    let m = mem();
    for (path, sha, out) in [
      ("/src/a.jpg", "sha-A", "/out/final/a.jpg"),
      ("/src/b.jpg", "sha-B", "/out/final/b.jpg"),
    ] {
      let mut r = rec(path, Status::Placed);
      r.sha256 = Some(sha.into());
      r.out_path = Some(out.into());
      m.upsert(&r).unwrap();
    }

    assert!(
      m.exchange(
        "/src/a.jpg",
        "/src/b.jpg",
        (222, 3),
        (111, 4),
        "sha-A",
        "sha-B"
      )
      .unwrap(),
      "the first trade is taken"
    );
    assert!(
      !m
        .exchange(
          "/src/a.jpg",
          "/src/b.jpg",
          (111, 4),
          (222, 3),
          "sha-A",
          "sha-B"
        )
        .unwrap(),
      "the same trade asked of the rows that already made it is refused: each \
       name is now keyed by the other photo's hash"
    );

    // Refused means *nothing moved*, not half a move: the first trade stands
    // exactly as it was, and a row left behind a scratch name would be the
    // version of this bug that takes a library a rebuild to notice. Each row took
    // the cache key of the file it landed on, so the photo whose 222-byte file sits
    // at `a.jpg` is keyed there with 222 — and the refused second trade left that
    // alone rather than trading the numbers back too.
    for (path, sha) in
      [("/src/a.jpg", "sha-B"), ("/src/b.jpg", "sha-A")]
    {
      let r = m.get(path).unwrap().expect("the traded row");
      assert_eq!(r.sha256.as_deref(), Some(sha), "{path}");
    }
    assert_eq!(m.get("/src/a.jpg").unwrap().unwrap().size, 222);
    assert_eq!(m.get("/src/b.jpg").unwrap().unwrap().size, 111);
  }

  /// A row that records no hash is no part of a pair, and an exchange naming one is
  /// refused rather than taken on the strength of the other half.
  ///
  /// The hash is the entire proof — "the bytes standing over there are the ones this
  /// row's JPEG was written from" — so a row with nothing recorded cannot take part
  /// in it, which is the same reason [`Manifest::rows_for_sha`] leaves those rows out
  /// of the question. A caller that reaches this method already checked; the guard is
  /// what stops a row that changed its mind in between.
  #[test]
  fn an_unhashed_row_is_no_half_of_a_pair() {
    let m = mem();
    let mut blank = rec("/src/a.jpg", Status::Placed);
    blank.out_path = Some("/out/final/a.jpg".into());
    let mut hashed = rec("/src/b.jpg", Status::Placed);
    hashed.sha256 = Some("sha-B".into());
    hashed.out_path = Some("/out/final/b.jpg".into());
    for r in [&blank, &hashed] {
      m.upsert(r).unwrap();
    }

    assert!(
      !m.exchange(
        "/src/a.jpg",
        "/src/b.jpg",
        (1, 2),
        (3, 4),
        "",
        "sha-B"
      )
      .unwrap(),
      "one provable half is still half a swap"
    );
    assert_eq!(
      m.get("/src/a.jpg").unwrap().unwrap().src_path,
      "/src/a.jpg",
      "and nothing moved"
    );
  }

  /// A JPEG another row still points at is not ours to delete, however stale our
  /// own claim on it has become.
  #[test]
  fn a_claimed_output_is_still_claimed() {
    let m = mem();
    let mut a = rec("/src/a.jpg", Status::Placed);
    a.out_path = Some("/out/final/a.jpg".into());
    let mut b = rec("/src/b.jpg", Status::Error);
    b.out_path = Some("/out/final/a.jpg".into());
    for r in [&a, &b] {
      m.upsert(r).unwrap();
    }
    assert!(m
      .output_claimed("/out/final/a.jpg", "/src/a.jpg")
      .unwrap());
    assert!(m
      .output_claimed("/out/final/a.jpg", "/src/b.jpg")
      .unwrap());
    assert!(
      !m.output_claimed("/out/final/c.jpg", "/src/a.jpg").unwrap(),
      "a path nothing names is not claimed by one of its own"
    );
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
  /// of `stats`, `occasions` and `grep`, shows in a rebuild as a file no live row claims,
  /// and no later run would have looked at it again: a queue that trusts a `gone` row
  /// trusts the source is still away, and this source is standing right here.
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

  /// A pair move renames both entries in the index — and only those two.
  ///
  /// The index is what files the next copy of these bytes, and both rows just
  /// changed hands in it, so an entry left on a path the rows have left files a
  /// third copy against the wrong photo for the rest of this run. And because the
  /// index answers a hash with the first path that claimed it, a hash some *other*
  /// source reserved first keeps that claim: an exchange may move its own two
  /// entries and no others, or it hands one photo's bytes to a row that has nothing
  /// to do with them.
  #[test]
  fn swapping_the_index_follows_both_rows_and_no_further() {
    let mut index = HashIndex::default();
    index.sha.insert("sha-a".into(), "/src/a.jpg".to_string());
    index.sha.insert("sha-b".into(), "/src/b.jpg".to_string());
    index.near.push((0x1111, "/src/a.jpg".to_string()));
    index.near.push((0x2222, "/src/b.jpg".to_string()));

    index.swap_paths(
      "/src/a.jpg",
      "/src/b.jpg",
      "sha-a",
      Some(0x1111),
      "sha-b",
      Some(0x2222),
    );
    assert_eq!(
      index.sha.get("sha-a").map(String::as_str),
      Some("/src/b.jpg"),
      "the row that left `a.jpg` took its content hash with it"
    );
    assert_eq!(
      index.sha.get("sha-b").map(String::as_str),
      Some("/src/a.jpg")
    );
    assert_eq!(
      index.near,
      vec![
        (0x1111u64, "/src/b.jpg".to_string()),
        (0x2222u64, "/src/a.jpg".to_string())
      ],
      "and both perceptual entries, which two `repoint` calls would have dropped"
    );

    // The half of the pair a third source claimed first is not handed over.
    let mut index = HashIndex::default();
    index.sha.insert("sha-a".into(), "/src/c.jpg".to_string());
    index.sha.insert("sha-b".into(), "/src/b.jpg".to_string());
    index.swap_paths(
      "/src/a.jpg",
      "/src/b.jpg",
      "sha-a",
      None,
      "sha-b",
      None,
    );
    assert_eq!(
      index.sha.get("sha-a").map(String::as_str),
      Some("/src/c.jpg"),
      "a copy of those bytes is still filed against the row that claimed them"
    );
    assert_eq!(
      index.sha.get("sha-b").map(String::as_str),
      Some("/src/a.jpg"),
      "while the half nobody else had claimed still moves"
    );
  }
}
