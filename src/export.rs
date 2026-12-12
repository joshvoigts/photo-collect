//! The residue: the decisions with no JPEG to look at, written out beside the photos.
//!
//! Steps 1 through 4 put a photo's facts inside its keeper, and [`crate::rebuild`]
//! is the claim that those facts are enough. Three things have no keeper to carry
//! them: the exclusions, the failures, and the occasion names. The first two are
//! precisely the rows a run must not pay for twice — an exclusion whose record is
//! gone gets re-decoded, re-encoded and re-asked, and re-creates a JPEG somebody
//! deleted on purpose — and the third is the only value in this database that no
//! pass can recompute. So all three go in two generated files in the parent of
//! `exclude/`, and the manifest becomes a cache for them too.
//!
//! **Generated, never maintained.** Both files are a rendering of the manifest: one
//! query and one write each, at the end of every run and by `photo-collect export`,
//! through the same functions either way. There is no merging and no ordering to get
//! wrong, and no second record that can drift out of step with the first — a rendering
//! cannot disagree, and a file nobody can edit by hand is worth more than one they
//! can.
//!
//! **Beside the photos, because it has to be backed up with them.** `[paths]` lets
//! `final`, `review` and `exclude` sit on three mounts, and a record split across
//! three is three records, so there is one folder and one rule for it: `exclude/`'s
//! parent. That is the folder whose contents get deleted on purpose, and this file's
//! whole job is to outlive them.
//!
//! **Nothing here decides anything.** The folders and the decision model own
//! placement, and this module reads the manifest and writes text. The opposite
//! temptation is worth naming, because this is the one place the residue is written
//! down twice: a photo listed in `decisions.tsv` is not excluded by being listed,
//! and one that has fallen off the list — because a later run reprocessed its row
//! into a keeper — is not un-decided by the omission. The file is an echo of the
//! database, and the next render is the only thing that changes it.

use crate::config::Config;
use crate::decide::{self, Answers, Criteria, Decision};
use crate::manifest::{DecisionRow, Manifest, SessionLabel, Status};
use crate::naming;
use crate::provenance::{self, Identity, IdentityForm};
use anyhow::{Context, Error, Result};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// What a photo is out of the library for, one line per excluded or errored row.
pub(crate) const DECISIONS: &str = "decisions.tsv";
/// What a human called each session, one line per session anyone has written
/// anything about.
pub(crate) const OCCASIONS: &str = "occasions.tsv";

/// The probe that proves the folder can be written, deleted again at once.
///
/// Named after the tool rather than after either record: it belongs to neither file,
/// and a leftover dotfile called `decisions.tsv`-something would read like a killed
/// write of the decision record itself.
const PROBE: &str = ".photo-collect-probe";

/// The columns, spelled once each: the header is the only documentation a
/// tab-separated file can carry, and a `grep` for the word finds its definition.
const DECISION_COLUMNS: &str =
  "status\tsha256\tphash\tidentity\treason\trecorded";
const OCCASION_COLUMNS: &str =
  "occasion_id\tname\tsuggested\tconfirmed";

/// One rendered file: where it is, what it holds, and whether that was news.
#[derive(Debug, Clone)]
pub struct Rendered {
  pub path: PathBuf,
  /// The numbers for the line printed about this file, e.g.
  /// `412 excluded · 19 errored`.
  pub counts: String,
  /// Whether these bytes were new. A file that already said this is left alone, so
  /// a run that learned nothing leaves a library's timestamps untouched.
  pub written: bool,
}

impl Rendered {
  fn line(&self) -> String {
    format!(
      "{} · {}{}",
      self.path.display(),
      self.counts,
      if self.written {
        String::new()
      } else {
        " · already current".to_string()
      }
    )
  }
}

/// What one export pass did, in the order the files are named here.
#[derive(Debug, Default)]
pub struct Pass {
  pub files: Vec<Rendered>,
}

impl Pass {
  /// Whether both files already said exactly this. Quiet on the rule every other
  /// end-of-run pass follows: a line that prints on every run is a line that stops
  /// being read.
  pub fn is_quiet(&self) -> bool {
    self.files.iter().all(|file| !file.written)
  }

  /// One line per file — the path is the point, since a run that rewrote a record
  /// should say which one and where. `ingest` prints them behind an `exports:`
  /// prefix, the `export` command bare.
  pub fn lines(&self) -> Vec<String> {
    self.files.iter().map(Rendered::line).collect()
  }
}

/// Render both records and write whichever ones the manifest has outgrown.
///
/// The single entry point, deliberately shared by the end of every run and by
/// `photo-collect export`: "a rendering, so it cannot disagree" is only true if
/// there is one renderer, and it is testable precisely because the command and the
/// run produce byte-identical files.
pub fn write(cfg: &Config, manifest: &Manifest) -> Result<Pass> {
  let dir = prepare(cfg)?;
  // The salt is half of every `dir=` digest, so writing the identity column in
  // `name` mode without it would produce digests that match nothing — neither the
  // JPEGs nor a later run's walk.
  let salt = manifest.library()?.salt;
  let rows = manifest.decisions()?;
  let labels = manifest.session_labels()?;
  let excluded = rows
    .iter()
    .filter(|row| row.status == Status::Excluded)
    .count();
  let errored = rows
    .iter()
    .filter(|row| row.status == Status::Error)
    .count();
  // Counted apart, and counted the way `name_counts` counts them, because one is a
  // human's answer and the other is a guess nobody has read: they must never add up
  // to a number that reads like finished work.
  let named = labels.iter().filter(|row| row.name.is_some()).count();
  let suggested = labels
    .iter()
    .filter(|row| row.name.is_none() && row.suggested.is_some())
    .count();
  Ok(Pass {
    files: vec![
      write_one(
        &dir.join(DECISIONS),
        &decisions(
          &rows,
          cfg.output.identity,
          &salt,
          &cfg.model.criteria(),
        ),
        format!("{excluded} excluded · {errored} errored"),
      )?,
      write_one(
        &dir.join(OCCASIONS),
        &occasions(&labels),
        format!(
          "{named} named · {suggested} suggested and unconfirmed"
        ),
      )?,
    ],
  })
}

/// Render, write, and report — the reporting rule every pass obeys, in one place.
///
/// Quiet unless a file changed: a line that prints on every run is a line that stops
/// being read, and these land under a run's own summary where a pass that did nothing
/// has no business announcing itself.
///
/// Everything that could have changed the manifest ends with this. That is what makes
/// the two files a *rendering* rather than a second record — nothing to remember to
/// do, nothing to merge, no way for a file to fall behind the database it copies — and
/// it is why a command that writes one of the values held here without running
/// (`occasions --name`) has to end with it too: otherwise the backup of the one value
/// nothing can recompute waits for an unrelated ingest to exist.
pub fn refresh(cfg: &Config, manifest: &Manifest) -> Result<()> {
  let pass = write(cfg, manifest)?;
  if !pass.is_quiet() {
    for line in pass.lines() {
      println!("exports: {line}");
    }
  }
  Ok(())
}

/// The folder the records live in, made to exist and proved writable.
///
/// The folder the records live in, in the parent of `exclude/`: one folder for the
/// records, chosen by a reason rather than by where it happens to be.
///
/// Called at the start of a run, not just at the end, which is the whole point: a
/// six-hour ingest that cannot leave its decision record behind has to be told before
/// it spends six hours, and a `decisions.tsv` that quietly stopped being written is a
/// decision record that quietly stopped existing.
pub fn prepare(cfg: &Config) -> Result<PathBuf> {
  let dir = records_dir(cfg)?;
  std::fs::create_dir_all(&dir)
    .with_context(|| format!("creating {}", dir.display()))?;
  // Prove it by writing rather than by reading the mode bits: the case this exists
  // for is an SMB share mounted read-only, which reports itself writable right up
  // until the run that finished deciding thirty thousand photos tries to leave
  // something behind.
  //
  // `File::create`, not `create_new`, so two runs checking the same folder both
  // succeed — which is the truth — instead of one reporting a folder it can write as
  // one it cannot. A probe left behind because the unlink failed is noise in a folder
  // nobody reads, and the next check truncates it again.
  let probe = dir.join(PROBE);
  File::create(&probe).with_context(|| {
    format!(
      "records cannot be written to {} (the parent of [paths].exclude, where \
       {} and {} live)",
      dir.display(),
      DECISIONS,
      OCCASIONS
    )
  })?;
  let _ = std::fs::remove_file(&probe);
  Ok(dir)
}

/// The parent of `exclude/`: one folder for the records, chosen by a reason rather
/// than by where it happens to be.
///
/// `exclude/`'s parent is the right one of the three — it is the folder whose
/// contents get deleted on purpose, this file's whole job is to outlive them, and
/// step 2 already promised exports live beside the photos.
///
/// The path is anchored but not canonicalized, which is deliberate. Canonicalizing
/// `exclude/` and taking its parent — the obvious version — fails on a library that
/// has not run yet, and the fallback then prints one spelling of the records folder
/// before the first run and another after it, which is exactly the sort of thing a
/// human comparing two `exports:` lines reads as two different folders. A relative
/// `[paths].exclude = "exclude"` also has no parent until it is anchored, and an
/// empty one would put the records in whatever directory the tool happened to be
/// started from. Nothing here compares this path against a manifest path — the
/// identity column comes from `src_path`, not from the folder — so the spelling only
/// has to be the same twice, not the canonical one.
///
/// Public because `rebuild` reads the two files back, and a reader that looked in a
/// folder of its own choosing would be reading some other library's history.
pub fn records_dir(cfg: &Config) -> Result<PathBuf> {
  let configured = cfg.paths.exclude.as_deref().context(
    "no exclude directory: set [paths].exclude or pass --exclude",
  )?;
  let exclude = if configured.is_absolute() {
    configured.to_path_buf()
  } else {
    std::env::current_dir()
      .context("finding the current directory")?
      .join(configured)
  };
  exclude.parent().map(Path::to_path_buf).with_context(|| {
    format!(
      "{} has no parent folder to hold the records beside it",
      exclude.display()
    )
  })
}

/// The whole `decisions.tsv` for these rows: exclusions and failures, and nothing for
/// a keeper.
///
/// The rows arrive already in `src_path` order, which is [`Manifest::decisions`]'s
/// contract rather than something done on the way out. That order is not presentation:
/// the file is compared byte for byte against what the last run wrote before anything
/// is rewritten, and this renderer is order-sensitive on purpose — a library that
/// listed its exclusions in a different order each night would rewrite the record on
/// every run and make the comparison meaningless.
fn decisions(
  rows: &[DecisionRow],
  form: IdentityForm,
  salt: &str,
  criteria: &Criteria,
) -> String {
  let mut out = header(DECISION_COLUMNS);
  for row in rows {
    let identity = identity_of(form, salt, row);
    let reason = reason(row, criteria);
    out.push_str(
      &[
        cell(Some(row.status.as_str())),
        cell(row.sha256.as_deref()),
        cell(row.phash.as_deref()),
        cell(Some(&identity)),
        cell(Some(&reason)),
        recorded(row.ingested_at),
      ]
      .join("\t"),
    );
    out.push('\n');
  }
  out
}

/// The whole `occasions.tsv`: every session anyone has written anything about.
///
/// Both label columns go out, and a session's row goes out even when no photo still
/// carries its id — which `name_counts` deliberately does *not* count, because a
/// label left behind by a regrouped afternoon is on no listing. This file is not a
/// listing; it is the backup of the only values in the database nothing can
/// recompute, and dropping the orphaned ones is how a rename loses a name outright.
fn occasions(rows: &[SessionLabel]) -> String {
  let mut out = header(OCCASION_COLUMNS);
  for row in rows {
    out.push_str(
      &[
        cell(Some(&row.occasion_id)),
        cell(row.name.as_deref()),
        cell(row.suggested.as_deref()),
        row.confirmed_at.map(recorded).unwrap_or_default(),
      ]
      .join("\t"),
    );
    out.push('\n');
  }
  out
}

/// The two lines on top of every record: what wrote it, and what follows from that.
///
/// The warning is in the file rather than only in the README because this folder is
/// the one an operator is most likely to open in an editor — the records sit beside
/// the photos, in text, precisely so they can be read without the tool.
///
/// The `#` line is also a rule for whoever reads these next: line one is a comment,
/// the column names are line two, and `rebuild` skips everything leading with `#`
/// rather than trusting a fixed offset — which is what lets a third line be added here
/// without breaking a library that has already been exported.
fn header(columns: &str) -> String {
  format!(
    "# {} · generated from the manifest by every run and by `photo-collect \
     export`; do not edit, the next write replaces this file\n{columns}\n",
    provenance::software()
  )
}

/// Where a source came from, in whichever form `[output] identity` says *this
/// render* uses, spelled exactly as it would be spelled inside a JPEG.
///
/// The export follows config where a file follows its own packet, and the asymmetry
/// is the point: a JPEG has a packet to be asked, and an exclusion has no JPEG at
/// all. So this is the one place config decides a rendering rather than a write, and
/// it is why the prefixes stay in — `src=` and `dir=` say which form a given line is
/// in without anyone having to know what config said when it was written.
///
/// Which also means `none` really does leave a sha and a phash and nothing else:
/// perfect for matching a source again, useless for remembering it. That is the
/// mode's named cost and it applies here for the same reason it applies in the
/// packet — this file sits beside `exclude/`, and a list of what you excluded is the
/// most sensitive artifact in the tree rather than the least.
fn identity_of(
  form: IdentityForm,
  salt: &str,
  row: &DecisionRow,
) -> String {
  match form.identity(salt, Path::new(&row.src_path)) {
    Identity::Plain(path) => format!("src={path}"),
    Identity::Name { dir, name } => {
      format!("dir={dir};name={name}")
    }
    Identity::Content => String::new(),
  }
}

/// Why this photo is out of the library, in the one column that has to hold the
/// model's reasons and the tool's.
///
/// Dispatching on the row's state rather than trying one source after another is
/// what keeps each answer true to the thing that actually stopped the run:
///
/// - An **error**'s reason is the failure, whatever the row remembers from an earlier
///   attempt that did decide something. `mark_error` deliberately keeps `decision`,
///   so printing it here would attribute a stalled model server to the model's own
///   opinion about the photo.
/// - A **decision of `exclude`** carries the questions behind it, derived from the
///   stored probabilities by the same function `photo-collect review` prints, so one
///   photo cannot be explained two ways by two commands. The word itself decides who
///   acted, before the questions are read at all: only the model writes `exclude`, so
///   a row whose probabilities are missing still reads as the model's, not as a hand's.
/// - A **decision that is not `exclude`** means a hand: a keeper or a review photo
///   sitting in `exclude/` got there through a file manager, and its old opinion is
///   left visible beside the `by hand` rather than quietly overwritten.
/// - **No decision and an `error`** means a rule spoke where the model did not, and the
///   only rule that does that today is the size floor — which writes its reason into
///   `error`, spelled `too small: 600x800`.
/// - **No decision and no error** leaves nobody on record, and there is left one
///   candidate: a hand, moving a row the model had never answered for.
fn reason(row: &DecisionRow, criteria: &Criteria) -> String {
  if row.status == Status::Error {
    return row
      .error
      .as_deref()
      .unwrap_or("no reason recorded")
      .to_string();
  }
  let Some(word) = row.decision.as_deref() else {
    return row
      .error
      .as_deref()
      .unwrap_or("excluded by hand")
      .to_string();
  };
  let answers = row.answers.as_deref().and_then(Answers::from_json);
  let why = decide::explain(Some(word), answers.as_ref(), criteria)
    // [`explain`] answers whenever there is a decision to answer with; this is the
    // shape of the return type rather than a case worth reporting.
    .unwrap_or_else(|| word.to_string());
  if word == Decision::Exclude.as_str() {
    why
  } else {
    format!("{why} by hand")
  }
}

/// One value as a cell. `None` is an empty cell, which is the same rule the packet in
/// a JPEG follows: an absent field is an absent line, not a zero or an "unknown" that
/// reads like a value.
///
/// A tab shifts every column after it and a newline ends the record, so those — and
/// carriage return, which arrives off a server's error text as `\r\n` — become a
/// single space, and a run of them becomes one space rather than four.
///
/// Nothing else is touched. Under `[output] identity = "plain"` this cell is a path a
/// human will `find` with, so a folder named `new  hard drive stuff` keeps both of
/// its spaces and only the characters a cell genuinely cannot hold are given up. That
/// is a deliberate difference from a `dup=` line in a JPEG, where an unnameable
/// source is skipped rather than rewritten: there the cost of dropping one name is
/// one source re-read, and here the cost of dropping one line is a decision nobody
/// made any more. `sha=` is the field a rebuild matches on, and it is never the one
/// with a tab in it.
fn cell(value: Option<&str>) -> String {
  let value = value.unwrap_or_default();
  let mut out = String::with_capacity(value.len());
  let mut flattened = false;
  for c in value.chars() {
    if matches!(c, '\t' | '\n' | '\r') {
      if !flattened {
        out.push(' ');
        flattened = true;
      }
      continue;
    }
    flattened = false;
    out.push(c);
  }
  out
}

/// When the manifest last recorded this, in UTC and in a shape nobody can confuse
/// with a capture time.
///
/// UTC rather than local, unlike `taken_at`: the bytes have to be the same out of two
/// runs over one database, and a local rendering is a function of the timezone the
/// operator was in at the time. `2024-07-14T14:30:22Z` is deliberately not the
/// `20240714-143022` spelling a filename uses — that one is when the *photo* was
/// taken, on whichever clock the file arrived with, and this one is when a row was
/// written.
fn recorded(secs: i64) -> String {
  let days = secs.div_euclid(86_400);
  let rem = secs.rem_euclid(86_400);
  let (y, m, d) = naming::civil_from_days(days);
  format!(
    "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
    rem / 3600,
    (rem % 3600) / 60,
    rem % 60
  )
}

/// [`recorded`] backwards: the timestamp in a rendered record back to the epoch
/// seconds it was rendered from.
///
/// Only `rebuild` asks, and only so a restored row can print the same `recorded`
/// column the run that wrote it did. Without it a rebuilt database would date every
/// restored decision to the hour the recovery ran, and the one column of the record
/// that cannot be checked against anything else would become the least trustworthy.
/// `None` for anything that is not exactly the shape above — a hand-edited line is
/// not a timestamp, and guessing one is worse than writing a fresh one.
fn secs_from_recorded(text: &str) -> Option<i64> {
  let (date, rest) = text.split_once('T')?;
  let clock = rest.strip_suffix('Z')?;
  let mut parts = date.split('-');
  let (y, m, d) = (
    parts.next()?.parse::<i64>().ok()?,
    parts.next()?.parse::<u32>().ok()?,
    parts.next()?.parse::<u32>().ok()?,
  );
  if parts.next().is_some() {
    return None;
  }
  let mut clock = clock.split(':');
  let (h, mi, s) = (
    clock.next()?.parse::<i64>().ok()?,
    clock.next()?.parse::<i64>().ok()?,
    clock.next()?.parse::<i64>().ok()?,
  );
  if clock.next().is_some() || !(0..24).contains(&h) {
    return None;
  }
  Some(
    naming::days_from_civil(y, m, d) * 86_400
      + h * 3600
      + mi * 60
      + s,
  )
}

/// One `decisions.tsv` line, read back.
///
/// Held as the columns the file has rather than as a `Record`: this is a rendering
/// with six cells, and the row a rebuild builds out of it also needs things that are
/// *not* in the file (a session id, a caption) which nothing here should pretend to
/// know.
#[derive(Debug, Clone)]
pub struct Line {
  pub status: Status,
  pub sha256: Option<String>,
  pub phash: Option<String>,
  /// The `identity` cell verbatim — `src=…`, `dir=…;name=…`, or empty — because
  /// turning it back into a path needs the directory digests the caller walked, and
  /// this module has no business walking anything.
  pub identity: String,
  /// The reason, exactly as it was rendered.
  pub reason: Option<String>,
  /// When the row that produced this line was last written, if the cell held a
  /// timestamp this could read back.
  pub recorded: Option<i64>,
}

/// Read `decisions.tsv` back: the exclusions and failures of a library whose
/// database has stopped existing.
///
/// Everything before the columns is skipped by the `#` rule the header itself
/// states, not by counting lines, which is what lets a third comment line be added
/// to the top of a record without breaking a library that was exported before it.
/// A missing file is an empty list rather than an error: `rebuild` reads the folders
/// and the records, and a library that was never exported has simply lost more of
/// itself — which the rebuild's own counts say out loud.
pub fn read_decisions(path: &Path) -> Result<Vec<Line>> {
  let mut lines = Vec::new();
  for cells in read_rows(path, DECISION_COLUMNS)? {
    let mut cells = cells.into_iter();
    let mut next = || cells.next().unwrap_or_default();
    let word = next();
    if word.is_empty() {
      continue;
    }
    // A status this build has no name for fails the read rather than skipping
    // the line. `decisions.tsv` is the only place an exclusion whose JPEG is
    // gone still exists, so dropping a line is how a rebuild prints a cheerful
    // count while having quietly restored less of the library than it was
    // handed. The message names the file, because the file is what to fix.
    let status: Status = word.parse().with_context(|| {
      format!(
        "{} holds a decision this build cannot read",
        path.display()
      )
    })?;
    lines.push(Line {
      sha256: cell_opt(next()),
      phash: cell_opt(next()),
      identity: next(),
      reason: cell_opt(next()),
      recorded: secs_from_recorded(&next()),
      status,
    });
  }
  Ok(lines)
}

/// Read `occasions.tsv` back: the labels nothing else remembers.
pub fn read_occasions(path: &Path) -> Result<Vec<SessionLabel>> {
  let rows = read_rows(path, OCCASION_COLUMNS)?;
  Ok(
    rows
      .into_iter()
      .filter_map(|cells| {
        let mut cells = cells.into_iter();
        let mut next = || cells.next().unwrap_or_default();
        let occasion_id = next();
        if occasion_id.is_empty() {
          return None;
        }
        Some(SessionLabel {
          occasion_id,
          name: cell_opt(next()),
          suggested: cell_opt(next()),
          confirmed_at: secs_from_recorded(&next()),
        })
      })
      .collect(),
  )
}

/// One rendered file as rows of cells: comments skipped, the header consumed, tabs
/// taken literally.
fn read_rows(path: &Path, columns: &str) -> Result<Vec<Vec<String>>> {
  let text = match std::fs::read_to_string(path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Ok(Vec::new())
    }
    Err(error) => {
      return Err(
        Error::new(error)
          .context(format!("reading {}", path.display())),
      )
    }
  };
  let mut rows = Vec::new();
  for line in text.lines() {
    if line.starts_with('#') {
      continue;
    }
    // The header is the second line of every record and the first one here: it
    // says the column names, which is the only way to know they are the column
    // names rather than somebody's data.
    if line == columns {
      continue;
    }
    rows.push(line.split('\t').map(str::to_string).collect());
  }
  Ok(rows)
}

/// An empty cell is no value, which is the rule the writer follows in both
/// directions.
fn cell_opt(cell: String) -> Option<String> {
  (!cell.is_empty()).then_some(cell)
}

/// Replace `path` with `text`, atomically, unless it already says exactly that.
///
/// The compare is step 4's rule borrowed for the same reason: this runs at the end of
/// *every* run, and a record that is rewritten whether or not it changed moves the
/// mtime of a file beside the photos on a night where nothing happened, which is
/// enough to make a backup job copy a library's worth of unchanged JPEGs. The bytes
/// compared are the bytes that would be written, by the function that writes them.
///
/// By way of a `.part` file, so a run killed mid-write leaves the previous record
/// standing rather than a truncated one a `rebuild` would half-read: `write_output`'
/// pattern, for the case where the name is fixed and only the contents change.
///
/// A file that cannot be read counts as not saying it. That covers the missing one —
/// including the one somebody deleted to see whether it came back — and it is the
/// right way to err: a read that failed on a flaky share is a reason to write the
/// record again, not a reason to leave it out.
fn write_one(
  path: &Path,
  text: &str,
  counts: String,
) -> Result<Rendered> {
  let bytes = text.as_bytes();
  let already = std::fs::read(path)
    .is_ok_and(|current| current.as_slice() == bytes);
  if already {
    return Ok(Rendered {
      path: path.to_path_buf(),
      counts,
      written: false,
    });
  }
  let mut tmp = path.as_os_str().to_os_string();
  tmp.push(".part");
  let tmp = PathBuf::from(tmp);
  std::fs::write(&tmp, bytes)
    .with_context(|| format!("writing {}", tmp.display()))?;
  std::fs::rename(&tmp, path)
    .with_context(|| format!("writing {}", path.display()))?;
  Ok(Rendered {
    path: path.to_path_buf(),
    counts,
    written: true,
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::Paths;
  use crate::decide::Answers;
  use crate::manifest::{Record, Status};
  use crate::provenance::dir_digest;
  use std::fs::Permissions;

  fn criteria() -> Criteria {
    Criteria::new(vec!["blur".into()], 0.35, 0.65)
  }

  fn row(status: Status, src: &str) -> DecisionRow {
    DecisionRow {
      src_path: src.into(),
      status,
      sha256: Some("a".repeat(64)),
      phash: Some("deadbeefdeadbeef".into()),
      ingested_at: 1_720_967_422,
      ..Default::default()
    }
  }

  /// The rows that come back are the ones with no keeper: exactly the two states
  /// whose decision a `rebuild` could otherwise never recover, and nothing for a
  /// keeper, a duplicate, or a source that went missing.
  #[test]
  fn the_export_selects_exclusions_and_errors_only() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    for (status, src) in [
      (Status::Excluded, "/x/blur.jpg"),
      (Status::Error, "/x/broke.jpg"),
      (Status::Placed, "/x/keeper.jpg"),
      (Status::DupExact, "/x/copy.jpg"),
    ] {
      m.upsert(&Record {
        src_path: src.into(),
        status,
        sha256: Some(format!("sha-of-{src}")),
        ..Default::default()
      })
      .unwrap();
    }
    let rows = m.decisions().unwrap();
    let paths: Vec<&str> =
      rows.iter().map(|r| r.src_path.as_str()).collect();
    assert_eq!(paths, ["/x/blur.jpg", "/x/broke.jpg"]);
  }

  /// The row order is part of `Manifest::decisions`'s contract and not presentation:
  /// the file is compared byte for byte against the last run's before anything is
  /// written, so an order that varied between two renders of one database would
  /// rewrite the record on every run and make the comparison meaningless.
  ///
  /// The query owns it rather than the renderer, and the second assertion is the
  /// reason that is worth pinning: the renderer is order-sensitive, so the day someone
  /// adds a second caller and forgets the `ORDER BY`, this is the test that goes red
  /// instead of a library that rewrites a record nightly.
  #[test]
  fn rows_come_back_in_source_order_however_they_were_written() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    // Written in the opposite order to the one the file is in, so a missing
    // `ORDER BY` shows up as rowid order rather than passing by luck.
    for src in ["/x/c.jpg", "/x/a.jpg", "/x/b.jpg"] {
      m.upsert(&Record {
        src_path: src.into(),
        status: Status::Excluded,
        ..Default::default()
      })
      .unwrap();
    }
    let rows = m.decisions().unwrap();
    let paths: Vec<&str> =
      rows.iter().map(|r| r.src_path.as_str()).collect();
    assert_eq!(paths, ["/x/a.jpg", "/x/b.jpg", "/x/c.jpg"]);

    // `Plain`, because under `None` three rows with no hashes render identically and
    // the assertion below could not observe an order at all.
    let render = |rows: &[DecisionRow]| {
      decisions(rows, IdentityForm::Plain, "s", &criteria())
    };
    let mut shuffled = rows.clone();
    shuffled.reverse();
    assert_ne!(render(&rows), render(&shuffled));
  }

  /// One header, one line per row, six columns each — and no line for a keeper, so
  /// the file is the whole set of what left and nothing else.
  #[test]
  fn every_line_is_six_columns_under_one_header() {
    let text = decisions(
      &[
        row(Status::Excluded, "/x/blur.jpg"),
        row(Status::Error, "/x/broke.jpg"),
      ],
      IdentityForm::None,
      "salt",
      &criteria(),
    );
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("# photo-collect "), "{lines:?}");
    assert_eq!(lines[1], DECISION_COLUMNS);
    assert_eq!(lines.len(), 4, "{lines:?}");
    for line in &lines[2..] {
      assert_eq!(line.split('\t').count(), 6, "{line}");
    }
  }

  /// Each mode writes what it names and nothing more — the same contract the JPEG
  /// packet has, so one source is spelled one way in both places.
  #[test]
  fn the_identity_column_follows_the_configured_mode() {
    let one = |form: IdentityForm| {
      let text = decisions(
        &[row(Status::Excluded, "/photos/source-b/Pictures/DSC_1.CR3")],
        form,
        "salt",
        &criteria(),
      );
      text.lines().last().unwrap().to_string()
    };
    let plain = one(IdentityForm::Plain);
    assert!(
      plain.contains("src=/photos/source-b/Pictures/DSC_1.CR3"),
      "{plain}"
    );

    // The tree that carries other people's names is sixteen hex digits, and the
    // digest is the one a JPEG would carry, so one `grep` serves both.
    let name = one(IdentityForm::Name);
    assert!(
      name.contains(&format!(
        "dir={};name=DSC_1.CR3",
        dir_digest("salt", "/photos/source-b/Pictures")
      )),
      "{name}"
    );
    assert!(!name.contains("Ann"), "{name}");

    // `none`: the sha and the phash and nothing else, which is the mode's cost.
    let none = one(IdentityForm::None);
    assert!(!none.contains("DSC_1"), "{none}");
    assert!(!none.contains("dir="), "{none}");
  }

  /// Four ways a photo leaves, four different sentences — and the one that matters
  /// most is not reading like the model when it was a hand.
  #[test]
  fn the_reason_says_who_acted() {
    let answers =
      Answers::from_json("{\"blur\":0.91,\"portrait\":0.02}")
        .unwrap();
    let c = criteria();

    // The model: the questions behind it, spelled exactly as `review` spells them.
    let mut model = row(Status::Excluded, "/x/a.jpg");
    model.decision = Some("exclude".into());
    model.answers = Some(answers.to_json());
    assert_eq!(reason(&model, &c), "exclude(blur)");

    // A hand. `decision` still says `keep` because moving the file does not rewrite
    // the model's opinion, and a reader must not be left to guess who disagreed.
    let mut vetoed = row(Status::Excluded, "/x/b.jpg");
    vetoed.decision = Some("keep".into());
    vetoed.answers = Some(answers.to_json());
    assert_eq!(reason(&vetoed, &c), "keep by hand");

    // The size floor: no decision, and the rule's own words in `error`.
    let mut floor = row(Status::Excluded, "/x/c.jpg");
    floor.error = Some("too small: 600x800".into());
    assert_eq!(reason(&floor, &c), "too small: 600x800");

    // No decision *and* no rule's note leaves nobody on record but a hand — the
    // difference between these two last cases is one column, and it is the column
    // that says whether a rule or a person moved the file.
    assert_eq!(
      reason(&row(Status::Excluded, "/x/e.jpg"), &c),
      "excluded by hand"
    );

    // A failure, whose leftover decision is a different attempt's answer.
    let mut failed = row(Status::Error, "/x/d.jpg");
    failed.decision = Some("keep".into());
    failed.error = Some("model request failed: 500".into());
    assert_eq!(reason(&failed, &c), "model request failed: 500");
  }

  /// A decision with no probabilities beside it is a row the questions never
  /// reached, not a row nobody answered for: `set_state` writes a `decision` when a
  /// hand moves a file and cannot write an answer that does not exist, and so does
  /// every row older than the questions. Both keep the decision's author, which is
  /// the difference between `exclude` — the model's, unreadable — and `keep by hand`,
  /// where the hand is the only thing that can have written `keep`.
  #[test]
  fn a_decision_nobody_answered_for_keeps_its_author() {
    let c = criteria();

    // The model's word survives without the numbers behind it. `by hand` here would
    // be a different photo's history, and the wrong one.
    let mut unasked = row(Status::Excluded, "/x/f.jpg");
    unasked.decision = Some("exclude".into());
    assert_eq!(reason(&unasked, &c), "exclude");

    // A hand that moved a photo the model never answered for: `decision` is the
    // hand's own, so it is spelled as one.
    let mut dragged = row(Status::Excluded, "/x/g.jpg");
    dragged.decision = Some("keep".into());
    assert_eq!(reason(&dragged, &c), "keep by hand");

    // Unreadable JSON is the same case as no JSON: nothing to spell out, and no
    // license to guess.
    let mut corrupt = row(Status::Excluded, "/x/h.jpg");
    corrupt.decision = Some("exclude".into());
    corrupt.answers = Some("{not json".into());
    assert_eq!(reason(&corrupt, &c), "exclude");
  }

  /// A tab would shift every column after it and a newline would end the record, so
  /// neither reaches the file — and a legitimate double space in a folder name still
  /// does, because under `plain` that cell is a path a human will `find` with.
  #[test]
  fn a_cell_holds_no_tab_and_no_newline_but_keeps_its_spaces() {
    let mut row = row(Status::Error, "/x/a.jpg");
    row.error = Some("server said:\r\tno".into());
    let line =
      decisions(&[row], IdentityForm::Plain, "s", &criteria());
    let last = line.lines().last().unwrap();
    assert!(last.contains("server said: no"), "{last}");
    assert_eq!(last.split('\t').count(), 6, "{last}");

    assert_eq!(
      cell(Some("new  hard drive stuff\r\nnext")),
      "new  hard drive stuff next"
    );
  }

  #[test]
  fn a_recorded_time_is_utc_and_not_a_capture_stamp() {
    // 2024-07-14T14:30:22Z, spelled so nobody reads it as a `taken_at`.
    assert_eq!(recorded(1_720_967_422), "2024-07-14T14:30:22Z");
  }

  /// A name and a guess are two different kinds of claim, and a file a human might
  /// read has to keep them apart the way the listing does.
  #[test]
  fn an_occasion_line_carries_both_labels_and_when_the_name_was_written(
  ) {
    let text = occasions(&[
      SessionLabel {
        occasion_id: "20240615-180000".into(),
        name: Some("Sample wedding".into()),
        suggested: Some("party, backyard".into()),
        confirmed_at: Some(1_720_967_422),
      },
      SessionLabel {
        occasion_id: "20240609-120233".into(),
        name: None,
        suggested: Some("picnic, dog".into()),
        confirmed_at: None,
      },
    ]);
    let lines: Vec<&str> = text.lines().collect();
    // The same comment leads both records, so a reader that skips lines starting
    // with `#` reads either file the same way — which is what lets a third line of
    // provenance be added later without breaking a library already exported.
    assert!(lines[0].starts_with("# photo-collect "), "{lines:?}");
    assert_eq!(lines[1], OCCASION_COLUMNS);
    assert_eq!(
      lines[2],
      "20240615-180000\tSample wedding\tparty, backyard\t\
       2024-07-14T14:30:22Z"
    );
    // No confirmed time, so no cell — the same rule the packet obeys: an absent
    // field is an absent cell, not a zero that reads like a date in 1970.
    assert_eq!(lines[3], "20240609-120233\t\tpicnic, dog\t");
  }

  /// A session whose photos have been regrouped under a new id keeps its row here,
  /// while `name_counts` deliberately stops counting it: this file is the backup of
  /// the one value nothing can recompute, so writing it off is the loss it exists to
  /// prevent.
  #[test]
  fn a_label_no_listing_shows_is_still_written_out() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    m.set_name("20240615-180000", "Sample wedding").unwrap();
    m.set_suggestion("20240609-120233", "picnic, dog").unwrap();
    // Nothing in `photos` carries either id: neither session is on a listing, and
    // `stats` says nothing is named.
    assert_eq!(m.name_counts().unwrap().named, 0);
    let labels = m.session_labels().unwrap();
    assert_eq!(
      labels.len(),
      2,
      "one line per label, not per listing"
    );
    // Ordered by id, which is what makes two renders of one database byte-identical.
    assert_eq!(labels[0].occasion_id, "20240609-120233");
    assert_eq!(labels[0].suggested.as_deref(), Some("picnic, dog"));
    // A guess has no confirmed time; writing a name is what stamps one.
    assert_eq!(labels[0].confirmed_at, None);
    assert_eq!(labels[1].name.as_deref(), Some("Sample wedding"));
    assert!(labels[1].confirmed_at.unwrap() > 0);
  }

  /// The write that saves nothing: a file that already says this is left byte for
  /// byte where it is, which is what makes running the pass on every run — and
  /// deleting one to see whether it comes back — the same code path.
  #[test]
  fn a_file_that_already_says_this_is_not_written() {
    let dir = std::env::temp_dir()
      .join(format!("pc-export-{}-untouched", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(DECISIONS);
    let first =
      write_one(&path, "one\n", "1 excluded".into()).unwrap();
    assert!(first.written);
    let again =
      write_one(&path, "one\n", "1 excluded".into()).unwrap();
    assert!(!again.written);
    // A changed file is replaced, and the `.part` is renamed rather than left.
    let third =
      write_one(&path, "two\n", "2 excluded".into()).unwrap();
    assert!(third.written);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
    assert!(!dir.join(format!("{DECISIONS}.part")).exists());
    std::fs::remove_dir_all(&dir).unwrap();
  }

  /// An unreadable file counts as not saying it, so a deleted record comes back —
  /// which is the whole reason `exclude/` can still be emptied.
  #[test]
  fn a_missing_file_is_written() {
    let dir = std::env::temp_dir()
      .join(format!("pc-export-{}-missing", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(OCCASIONS);
    assert!(write_one(&path, "", "0 named".into()).unwrap().written);
    std::fs::remove_dir_all(&dir).unwrap();
  }

  /// A folder that cannot be written is a startup error naming the path, not a
  /// record that quietly stopped existing.
  #[test]
  #[cfg(unix)]
  fn a_parent_that_cannot_be_written_names_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir()
      .join(format!("pc-export-{}-readonly", std::process::id()));
    let exclude = dir.join("exclude");
    std::fs::create_dir_all(&exclude).unwrap();
    let readonly = Permissions::from_mode(0o500);
    let writable = Permissions::from_mode(0o700);
    std::fs::set_permissions(&dir, readonly).unwrap();
    let cfg = Config {
      paths: Paths {
        exclude: Some(exclude),
        ..Default::default()
      },
      ..Default::default()
    };
    let err = prepare(&cfg).unwrap_err().to_string();
    assert!(err.contains("records cannot be written to"), "{err}");
    assert!(err.contains(&dir.display().to_string()), "{err}");
    // Restored before the assert on cleanup, so a failure here does not leave a
    // folder nobody can delete behind.
    std::fs::set_permissions(&dir, writable).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
  }

  /// The records folder has one spelling, before the library exists and after.
  /// Canonicalizing `exclude/` and taking its parent — the obvious version — has no
  /// answer at all until that folder has been created, and the fallback then printed
  /// one path on the run that created the library and another on every run since,
  /// which is exactly what a person comparing two `exports:` lines reads as two
  /// folders. Nothing compares this path against a manifest path, so stability is the
  /// whole requirement and canonicalization buys nothing.
  #[test]
  fn the_records_folder_does_not_move_when_exclude_appears() {
    let base = std::env::temp_dir()
      .join(format!("pc-export-{}-spelling", std::process::id()));
    let exclude = base.join("out").join("exclude");
    let cfg = Config {
      paths: Paths {
        exclude: Some(exclude.clone()),
        ..Default::default()
      },
      ..Default::default()
    };

    let before = records_dir(&cfg).unwrap();
    std::fs::create_dir_all(&exclude).unwrap();
    assert_eq!(
      records_dir(&cfg).unwrap(),
      before,
      "the same folder before anything exists as after"
    );
    // And it is the folder `prepare` proves writable, so the path a run prints is
    // the path the file lands in.
    assert_eq!(prepare(&cfg).unwrap(), before);

    std::fs::remove_dir_all(&base).unwrap();
  }

  /// Quiet when both files already said this: the end-of-run rule every other pass
  /// obeys, so a run that learned nothing prints nothing.
  #[test]
  fn a_pass_that_rewrote_nothing_is_quiet() {
    let written = Rendered {
      path: "/x/decisions.tsv".into(),
      counts: "1 excluded".into(),
      written: true,
    };
    let still = Rendered {
      written: false,
      ..written.clone()
    };
    assert!(still.line().contains("already current"));
    assert!(!written.line().contains("already current"));
    assert!(!Pass {
      files: vec![written, still.clone()]
    }
    .is_quiet());
    assert!(Pass { files: vec![still] }.is_quiet());
    assert!(Pass::default().is_quiet(), "no files at all is quiet");
  }

  struct Scratch(PathBuf);

  impl Scratch {
    fn new(tag: &str) -> Self {
      let p = std::env::temp_dir().join(format!(
        "pc-export-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
          .duration_since(std::time::UNIX_EPOCH)
          .unwrap()
          .subsec_nanos()
      ));
      std::fs::create_dir_all(&p).unwrap();
      Self(p)
    }
  }

  impl Drop for Scratch {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  /// The record reads back as the rows it was rendered from — which is the whole
  /// claim that a rendering is a *record*, and the only way `rebuild` can restore an
  /// exclusion whose JPEG was emptied out of `exclude/`.
  ///
  /// Written through the renderer rather than typed out by hand, because a round trip
  /// against a literal would stay green while the two drifted apart.
  #[test]
  fn a_rendered_record_reads_back_as_the_rows_it_was_written_from() {
    let dir = Scratch::new("roundtrip");
    let rows = vec![
      DecisionRow {
        src_path: "/photos/source-b/blurry.jpg".into(),
        status: Status::Excluded,
        sha256: Some("a".repeat(64)),
        phash: Some("a1b2c3d4e5f60708".into()),
        decision: Some("exclude".into()),
        answers: Some(r#"{"blur":0.9}"#.into()),
        error: None,
        ingested_at: 1_720_000_000,
      },
      DecisionRow {
        src_path: "/photos/source-a/broke.jpg".into(),
        status: Status::Error,
        sha256: Some("b".repeat(64)),
        phash: None,
        decision: None,
        answers: None,
        error: Some("model unreachable".into()),
        ingested_at: 1_720_000_600,
      },
    ];
    let salt = "0123456789abcdef0123456789abcdef";
    let path = dir.0.join("decisions.tsv");
    std::fs::write(
      &path,
      decisions(&rows, IdentityForm::Name, salt, &criteria()),
    )
    .unwrap();

    let back = read_decisions(&path).unwrap();
    assert_eq!(
      back.len(),
      2,
      "the header and the comment are not rows"
    );
    assert_eq!(back[0].status, Status::Excluded);
    assert_eq!(
      back[0].sha256.as_deref(),
      Some("a".repeat(64).as_str())
    );
    assert_eq!(
      back[0].phash.as_deref(),
      Some("a1b2c3d4e5f60708"),
      "and a phash with digits a parser could mistake for a number stays a string"
    );
    assert_eq!(back[0].recorded, Some(1_720_000_000));
    assert_eq!(back[1].status, Status::Error);
    assert_eq!(
      back[1].reason.as_deref(),
      Some("model unreachable"),
      "the reason survives, because it is all an error row has"
    );
    assert!(
      back[1].phash.is_none(),
      "an empty cell is no value, not an empty one"
    );
    // The identity cell comes back verbatim and resolves to the same digest the
    // writer computed, so a rebuild turns it into the same path.
    let identity = provenance::parse_identity(&back[0].identity);
    assert_eq!(
      identity,
      IdentityForm::Name
        .identity(salt, Path::new("/photos/source-b/blurry.jpg"))
    );
  }

  /// A record with a third comment line still reads: the skip is by the `#` rule the
  /// header states, not by counting lines.
  ///
  /// That is what lets a warning be added to the top of a record without breaking a
  /// library that was exported before it — the same reason `rebuild` must not trust an
  /// offset.
  #[test]
  fn a_record_gains_a_line_without_losing_its_rows() {
    let dir = Scratch::new("comment");
    let path = dir.0.join("occasions.tsv");
    std::fs::write(
      &path,
      format!(
        "# written by photo-collect\n# and one more line than last release\n{OCCASION_COLUMNS}\n20240615-180000\tSample wedding\t\t2024-07-01T09:00:00Z\n"
      ),
    )
    .unwrap();
    let rows = read_occasions(&path).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].occasion_id, "20240615-180000");
    assert_eq!(rows[0].name.as_deref(), Some("Sample wedding"));
    assert!(rows[0].suggested.is_none());
    assert!(rows[0].confirmed_at.is_some());
  }

  /// A record line whose status nobody can name fails the read rather than
  /// skipping itself.
  ///
  /// `decisions.tsv` is the only copy of an exclusion whose JPEG has since been
  /// emptied out of `exclude/`, so a line dropped for convenience is a decision
  /// lost while `rebuild` prints a cheerful count — the failure mode this file
  /// exists to avoid, and the reason the reader is allowed to be strict.
  #[test]
  fn a_record_line_with_an_unknown_status_refuses_to_be_read() {
    let dir = Scratch::new("bad-status");
    let path = dir.0.join("decisions.tsv");
    std::fs::write(
      &path,
      format!(
        "{DECISION_COLUMNS}\nexcluded\tsrc-sha\tphash\tsrc=/x/a.jpg\tblur\t2024-07-14T14:30:22Z\n\
         shelved\tsrc-sha-2\tphash2\tsrc=/x/b.jpg\tfrom a newer build\t2024-07-15T14:30:22Z\n"
      ),
    )
    .unwrap();
    let error = format!("{:#}", read_decisions(&path).unwrap_err());
    assert!(error.contains("shelved"), "{error}");
    assert!(error.contains("decisions.tsv"), "{error}");
  }

  /// A record that does not exist is an empty list rather than an error: a library
  /// that was never exported has lost more of itself, and says so through the
  /// rebuild's own counts instead of through a failure that stops the recovery.
  #[test]
  fn a_missing_record_is_empty_and_not_fatal() {
    let dir = Scratch::new("missing");
    assert!(read_decisions(&dir.0.join("nope.tsv"))
      .unwrap()
      .is_empty());
    assert!(read_occasions(&dir.0.join("nope.tsv"))
      .unwrap()
      .is_empty());
  }

  /// A timestamp cell a hand edited is not a timestamp, and guessing one is worse
  /// than writing a fresh one: `recorded` is the column a reader cannot check against
  /// anything else.
  #[test]
  fn a_cell_that_is_not_a_timestamp_reads_as_no_timestamp() {
    let dir = Scratch::new("junk");
    let path = dir.0.join("occasions.tsv");
    std::fs::write(
      &path,
      format!(
        "{OCCASION_COLUMNS}\n20240615-180000\tparty\t\tlast tuesday\n20240616-120000\tbbq\t\t\n"
      ),
    )
    .unwrap();
    let rows = read_occasions(&path).unwrap();
    assert_eq!(
      rows[0].confirmed_at,
      None,
      "{}",
      rows[0].name.clone().unwrap()
    );
    assert_eq!(rows[1].confirmed_at, None);
  }
}
