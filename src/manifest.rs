//! Manifest schema, rows, and persistent photo metadata.
//!
//! See [the manifest notes](../docs/internals.md#manifest).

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

/// Manifest state for one photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
  /// Photo is in `final/`.
  Placed,
  /// The same bytes as another source, decided without asking a model.
  DupExact,
  /// Near-duplicate of another source.
  DupNear,
  /// Decoder unavailable in this build.
  Unsupported,
  /// Processing failed; retry on a later run.
  #[default]
  Error,
  /// Source is outside the scanned roots.
  Gone,
  /// Photo is in `exclude/`; `decision` records who excluded it.
  Excluded,
}

impl Status {
  /// All statuses in declaration order.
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

  /// Whether the row holds a settled answer.
  pub fn is_terminal(self) -> bool {
    matches!(
      self,
      Status::Placed
        | Status::DupExact
        | Status::DupNear
        | Status::Excluded
    )
  }

  /// Whether this status participates in occasions.
  pub fn is_groupable(self) -> bool {
    matches!(self, Status::Placed)
  }

  /// Build SQL placeholders and values for statuses.
  fn placeholders(
    statuses: &[Status],
  ) -> (String, Vec<&'static str>) {
    (
      statuses.iter().map(|_| "?").collect::<Vec<_>>().join(", "),
      statuses.iter().map(|s| s.as_str()).collect(),
    )
  }

  /// Statuses that still represent a library photo.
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

  /// Parse a status without guessing unknown values.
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
  /// Source row associated with the unknown status.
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

/// A failed photo and its recorded reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
  pub src_path: String,
  /// The recorded reason, blank when the row has none.
  pub reason: String,
}

/// A row whose status this build cannot parse.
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
  /// Question probabilities as JSON.
  pub answers: Option<String>,
  /// Duplicate source and, for near matches, distance.
  pub near_of: Option<String>,
  pub near_dist: Option<i64>,
  pub out_path: Option<String>,
  /// Byte size of the JPEG this ingest wrote (0 when nothing was written).
  pub out_bytes: i64,
  pub error: Option<String>,
  /// Caption stored on the row; rebuilt from the JPEG packet.
  pub alt: Option<String>,
}

/// Input for deriving occasion ids from timestamps.
#[derive(Debug, Clone)]
pub struct OccasionRow {
  pub src_path: String,
  pub taken_at: String,
  pub mtime_ns: i64,
  pub occasion_id: Option<String>,
  /// Whether the photo is still placed.
  pub placed: bool,
}

/// Aggregate information for one occasion.
#[derive(Debug, Clone)]
pub struct Occasion {
  /// Occasion start on the grouping clock.
  pub id: String,
  pub photos: i64,
  /// Last photo on the occasion's grouping clock.
  pub last: Option<String>,
  /// Dominant categories, strongest first.
  pub categories: Vec<(String, i64)>,
  /// Output filenames in sorted order.
  pub names: Vec<String>,
  /// Derived occasion label, if one exists.
  pub name: Option<String>,
}

/// Filters for one occasions listing.
#[derive(Debug, Clone, Default)]
pub struct Listing {
  /// Keep occasions starting on or after this id prefix.
  pub since: Option<String>,
  /// Keep exactly this occasion.
  pub occasion: Option<String>,
  /// How many to print, newest first.
  pub limit: usize,
}

/// One page of occasions and its totals.
#[derive(Debug, Default)]
pub struct OccasionList {
  pub occasions: Vec<Occasion>,
  /// Occasions in the library, whatever `since` or `limit` did to the page.
  pub occasions_total: i64,
  pub placed: i64,
  pub grouped: i64,
}

/// A keeper waiting for a caption and its output JPEG.
#[derive(Debug, Clone)]
pub struct CaptionTarget {
  pub src_path: String,
  /// The JPEG we wrote, not the original: it is already resized and oriented,
  /// which is what lets a backfill run without the source tree. It is stamped
  /// now, so the request type takes the packet back off — see
  /// `crate::model::Prompt`.
  pub out_path: String,
}

/// A keeper awaiting one backfill question and its output JPEG.
#[derive(Debug, Clone)]
pub struct BackfillTarget {
  pub src_path: String,
  /// The JPEG we wrote, not the original — see [`CaptionTarget::out_path`].
  pub out_path: String,
  /// Existing answers to merge with the new one.
  pub answers: Option<String>,
}

/// One caption search result.
#[derive(Debug, Clone)]
pub struct CaptionHit {
  pub out_path: String,
  pub alt: String,
  pub landmark: Option<String>,
}

/// Caption progress over keepers.
#[derive(Debug, Default, Clone, Copy)]
pub struct CaptionCounts {
  pub keepers: i64,
  pub described: i64,
  /// Captions with a landmark claim.
  pub landmarks: i64,
}

/// Caption and category material used to name an occasion.
#[derive(Debug, Default)]
pub struct OccasionText {
  /// Captions in capture order.
  pub captions: Vec<String>,
  /// Distinct landmark claims in first-seen order.
  pub landmarks: Vec<String>,
}

/// Occasion naming progress.
#[derive(Debug, Default, Clone, Copy)]
pub struct NameCounts {
  /// Occasions the grouping makes right now.
  pub occasions: i64,
  /// How many of them carry a label.
  pub named: i64,
}

/// Library counts by status, decision, and category.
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
  /// Retired rows that still have an output JPEG.
  pub gone_with_output: i64,
}

/// Schema applied whenever the manifest is opened.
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

/// Meta key for the criteria fingerprint.
pub const CRITERIA: &str = "criteria";
/// Meta key for the caption prompt.
pub const CAPTION_PROMPT: &str = "caption_prompt";

const SELECT_COLS: &str = "src_path, size, mtime_ns, sha256, phash, format, taken_at, status, \
                           decision, answers, near_of, near_dist, out_path, out_bytes, error";

/// Query used by `rows_for_sha`, shared with its index-plan test.
static ROWS_FOR_SHA_SQL: LazyLock<String> = LazyLock::new(|| {
  format!(
    "SELECT {SELECT_COLS} FROM photos \
       WHERE sha256 = ?1 AND sha256 != '' \
       ORDER BY (out_path IS NULL), src_path"
  )
});

/// Query used by `output_claimed`, shared with its index-plan test.
static OUTPUT_CLAIMED_SQL: LazyLock<String> = LazyLock::new(|| {
  "SELECT EXISTS(SELECT 1 FROM photos WHERE out_path = ?1 \
     AND src_path != ?2)"
    .to_string()
});

/// The dedup index: everything needed to test a new photo against what has
/// already been ingested.
#[derive(Default)]
pub struct HashIndex {
  /// Perceptual hashes and their source paths.
  pub near: Vec<(u64, String)>,
  /// sha256 -> src_path.
  pub sha: HashMap<String, String>,
}

impl HashIndex {
  /// Update index entries after a source path changes.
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

  /// Swap two source paths without disturbing other claims.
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

/// Read-only row data needed by the cluster pass.
#[derive(Debug)]
pub struct ClusterRow {
  pub src_path: String,
  pub status: Status,
  /// Source content hash used in duplicate names.
  pub sha256: Option<String>,
  /// Row this photo was filed as a duplicate of.
  pub near_of: Option<String>,
  /// Hamming distance for near-duplicates.
  pub near_dist: Option<i64>,
  pub out_path: Option<String>,
}

pub struct Manifest {
  conn: Mutex<Connection>,
}

impl Manifest {
  /// Open or create the manifest database.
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

  /// Record a folder or decision change while preserving probabilities.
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

  /// Write an unknown status for a test.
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

  /// Rows that claim output files.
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

  /// Count sources awaiting re-encounter by content hash.
  pub fn pending_sources(&self) -> Result<usize> {
    let conn = self.conn();
    let n = conn.query_row(
      "SELECT COUNT(*) FROM photos WHERE src_path LIKE ?1",
      [format!("{PENDING}%")],
      |r| r.get::<_, i64>(0),
    )?;
    Ok(n as usize)
  }

  /// Insert or update ingest-owned fields, preserving captions.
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

  /// Record a failure without discarding earlier learned data.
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

  /// Record the current size of a rewritten JPEG.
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

  /// Load content and perceptual hashes for deduplication.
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

  /// Find rows for a content hash, preferring rows with output files.
  pub fn rows_for_sha(&self, sha: &str) -> Result<Vec<Record>> {
    let conn = self.conn();
    let mut stmt = conn.prepare(&ROWS_FOR_SHA_SQL)?;
    let rows = stmt.query_map(params![sha], row_to_record)?;
    Ok(rows.filter_map(|r| r.ok()).collect())
  }

  /// Check whether another row still claims an output path.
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

  /// Move a row to a new source path, preserving its learned data.
  pub fn relocate(
    &self,
    old: &str,
    new: &str,
    size: i64,
    mtime_ns: i64,
  ) -> Result<bool> {
    let conn = self.conn();
    // Refuse a destination key already owned by another row.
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

  /// Swap two source paths in one transaction, validating their hashes.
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
    // Use a temporary pending key to exchange unique source paths atomically.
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

  /// Read duplicate links and rows with output files for the cluster pass.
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

  /// Mark unseen sources under a root as gone, leaving outputs intact.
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

  /// Count rows with a status.
  pub fn count_status(&self, status: Status) -> Result<usize> {
    let conn = self.conn();
    let n: i64 = conn.query_row(
      "SELECT COUNT(*) FROM photos WHERE status = ?1",
      params![status.as_str()],
      |r| r.get(0),
    )?;
    Ok(n as usize)
  }

  /// Failed photos and their reasons, sorted by source path.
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

  /// Rows with statuses this build cannot parse, sorted by source path.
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

  /// Compute library statistics using the category threshold.
  pub fn stats(&self, min_category: f64) -> Result<Stats> {
    let conn = self.conn();
    // Include unknown statuses in this report.
    let by_status = group_counts(
      &conn,
      "SELECT status, COUNT(*) FROM photos \
         GROUP BY status ORDER BY status",
      &[],
    )?;
    // Count decisions only for known statuses.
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
    // Only near-duplicates have a distance.
    let near_flagged: i64 = conn.query_row(
            "SELECT COUNT(*) FROM photos WHERE near_of IS NOT NULL AND near_dist IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
    // Count retired rows that still have outputs.
    let gone_with_output: i64 = conn.query_row(
            "SELECT COUNT(*) FROM photos WHERE status = ?1 AND out_path IS NOT NULL AND out_path != ''",
            params![Status::Gone.as_str()],
            |r| r.get(0),
        )?;
    // Tally categories from answers in library rows.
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

  /// Read timestamps and prior occasion ids for grouping.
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
          // Unknown statuses are reported separately.
          placed: Status::from_str(&status)
            .is_ok_and(|s| s.is_groupable()),
        })
      })?
      .filter_map(|r| r.ok())
      .collect();
    Ok(rows)
  }

  /// Write occasion ids and remove labels for deleted ids atomically.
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

  /// List occasions with filters and a page limit.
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

    // Fetch labels only for the requested page.
    let mut label = conn.prepare(
      "SELECT name FROM occasion_names WHERE occasion_id = ?1",
    )?;

    let mut details = conn.prepare(OCCASION_ROWS)?;
    let mut occasions = Vec::with_capacity(heads.len());
    for (head_id, head_photos) in heads {
      // A missing label row means unnamed; other errors are failures.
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

    // Report totals beyond the requested page.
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

  /// Return every unnamed occasion, oldest first, for the naming pass.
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

  /// Return all captions and distinct landmark claims for naming, in capture order.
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

  /// Write or replace one occasion label; existing labels are not requested again.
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

  /// Count current occasions and how many have labels.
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

  /// Read a library-wide policy value; missing metadata is not a current policy.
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

  /// Record a policy only after its associated pass finishes successfully.
  pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
    let conn = self.conn();
    conn.execute(
      "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
      params![key, value],
    )?;
    Ok(())
  }

  /// Return placed or excluded rows with stored answers for reclassification.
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

  /// Return keepers missing one question, oldest first; `all` selects every keeper.
  ///
  /// Targets use output JPEGs and carry existing answers for merging.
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

  /// Update only stored answers; return false if the row disappeared in flight.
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

  /// Count keepers whose answers do not cover every current question id.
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

  /// Return keepers needing captions, oldest first; `all` selects every keeper.
  ///
  /// Targets use output JPEGs; model prompts strip their provenance packets.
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

  /// Read one row's stored caption for preservation during re-encoding.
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

  /// Find keepers whose captions or landmarks contain every term, newest first.
  ///
  /// Matching is ASCII-case-insensitive keyword search, not semantic search.
  pub fn captions(
    &self,
    terms: &[String],
    limit: usize,
  ) -> Result<(Vec<CaptionHit>, CaptionCounts)> {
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
    // Clap supplies a usize, so interpolating LIMIT cannot inject SQL text.
    sql.push_str(&format!(
      " ORDER BY COALESCE(taken_at, '') DESC, src_path LIMIT {limit}"
    ));
    let mut args: Vec<String> = vec![
      Status::Placed.as_str().into(),
      Decision::Keep.as_str().into(),
    ];
    args.extend(terms.iter().map(|t| t.to_ascii_lowercase()));
    // Release the connection lock before taking it again for counts.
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

/// Shared capture-ordered row query for occasion listings and naming.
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

/// Build an occasion's filenames, span, and category tally from its rows.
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

/// Return the latest timestamp on the occasion id's clock family.
///
/// EXIF local times and mtime fallback UTC values are not directly comparable;
/// use the other family only when the id's family has no rows.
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
