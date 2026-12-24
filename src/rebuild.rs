//! Read the output folders and reconcile them with the manifest.
//!
//! See [the rebuild notes](../docs/internals.md#rebuild).

use crate::cluster;
use crate::config::Config;
use crate::decide::{self, Answers};
use crate::dirs::{Dirs, Folder};
use crate::manifest::{Manifest, Record, Status, UnreadableRow};
use crate::model::Writer;
use crate::naming;
use crate::occasion;
use crate::progress::Beat;
use crate::provenance::{self, Reading};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// What `rebuild` was asked to do.
#[derive(Debug, Default)]
pub struct Options<'a> {
  /// Rebuild at another library root.
  pub at: Option<&'a Path>,
  /// Report disagreements without writing.
  pub dry_run: bool,
}

/// Provenance readings keyed by output path; unread files are not treated as absent packets.
#[derive(Default)]
pub(crate) struct Packets(HashMap<PathBuf, (Folder, Reading)>);

impl Packets {
  fn insert(
    &mut self,
    path: PathBuf,
    folder: Folder,
    reading: Reading,
  ) {
    self.0.insert(path, (folder, reading));
  }

  fn len(&self) -> usize {
    self.0.len()
  }

  /// What `path` said, for a caller that already knows which file it is holding.
  fn said(&self, path: &Path) -> Option<(Folder, &Reading)> {
    self.0.get(path).map(|(folder, r)| (*folder, r))
  }

  /// Return successfully read packets in path order.
  fn speaking(&self) -> Vec<Found<'_>> {
    let mut found: Vec<Found<'_>> = self
      .0
      .iter()
      .filter_map(|(path, (folder, reading))| match reading {
        Reading::Provenanced(prov) => Some(Found {
          out: path.as_path(),
          folder: *folder,
          prov,
        }),
        _ => None,
      })
      .collect();
    found.sort_by(|a, b| a.out.cmp(b.out));
    found
  }
}

/// Read packet provenance using scoped workers and a shared work queue.
fn read_packets(
  files: &[(Folder, PathBuf)],
  workers: usize,
) -> Result<Packets> {
  let files: &[(Folder, PathBuf)] = files;
  let beat = Beat::of_total("reading packets", files.len());
  let beat = &beat;
  let cursor = AtomicUsize::new(0);
  let next = &cursor;
  std::thread::scope(|scope| {
    let pool: Vec<_> = (0..workers.max(1).min(files.len().max(1)))
      .map(|_| {
        scope.spawn(move || {
          let mut mine = Packets::default();
          while let Some((folder, path)) =
            files.get(next.fetch_add(1, Ordering::Relaxed))
          {
            let reading = provenance::read_provenance(path);
            beat.tick(None);
            mine.insert(path.clone(), *folder, reading);
          }
          mine
        })
      })
      .collect();
    let mut all = Packets::default();
    for handle in pool {
      let mine = handle
        .join()
        .map_err(|_| anyhow!("the provenance reader panicked"))?;
      all.0.extend(mine.0);
    }
    Ok(all)
  })
}

/// One JPEG's worth of a library, as its own file described it.
struct Found<'a> {
  /// The JPEG this came out of, which becomes the row's `out_path`.
  out: &'a Path,
  /// Which folder it was in: the whole of the row's status.
  folder: Folder,
  prov: &'a provenance::Provenance,
}

/// A disagreement between output folders, embedded packets, and manifest rows.
#[derive(Debug)]
pub enum Finding {
  /// A row's JPEG is in a different folder or under a different name.
  Moved {
    out: PathBuf,
    src: String,
    folder: Folder,
  },
  /// A row claims an output that is not present under any name.
  Missing { src: String },
  /// An output JPEG has no matching manifest row.
  Orphan { out: PathBuf },
  /// Embedded source claims disagree with the row (`sha`, `phash`, or `source`).
  Disagrees {
    out: PathBuf,
    src: String,
    claims: Vec<&'static str>,
  },
  /// An output JPEG has no provenance packet.
  Unstamped { out: PathBuf },
  /// An output could not be read; this is not evidence that it lacks provenance.
  Unreadable { out: PathBuf, why: String },
  /// A failed row still has a keeper JPEG in an output folder.
  Unfiled { src: String, folder: Folder },
  /// A manifest row has a status this build cannot parse.
  UnreadRow { src: String, status: String },
}

impl Finding {
  /// The word the operator reads down the left of the report.
  fn label(&self) -> &'static str {
    match self {
      Finding::Moved { .. } => "moved",
      Finding::Missing { .. } => "missing",
      Finding::Orphan { .. } => "orphan",
      Finding::Disagrees { .. } => "disagrees",
      Finding::Unstamped { .. } => "unstamped",
      Finding::Unreadable { .. } => "unreadable",
      Finding::Unfiled { .. } => "unfiled",
      Finding::UnreadRow { .. } => "unread row",
    }
  }

  /// The finding on one line: the word, then the thing it points at.
  pub fn line(&self) -> String {
    let tail = match self {
      Finding::Moved { out, src, folder } => format!(
        "{} → {} (the row says {src})",
        out.display(),
        folder.status().as_str()
      ),
      Finding::Missing { src } => src.clone(),
      Finding::Orphan { out } => out.display().to_string(),
      Finding::Disagrees { out, src, claims } => format!(
        "{} {} (the row says {src})",
        out.display(),
        claims.join(" ")
      ),
      Finding::Unstamped { out } => out.display().to_string(),
      Finding::Unreadable { out, why } => {
        format!("{}: {why}", out.display())
      }
      Finding::Unfiled { src, folder } => format!(
        "{src} (the file says {}, the row calls it unfinished)",
        folder.status().as_str()
      ),
      Finding::UnreadRow { src, status } => {
        format!("{src}: status = {status}")
      }
    };
    format!("{:<11} {tail}", self.label())
  }

  /// Stable subject used to sort and group findings.
  fn subject(&self) -> String {
    match self {
      Finding::Moved { out, .. }
      | Finding::Orphan { out }
      | Finding::Disagrees { out, .. }
      | Finding::Unstamped { out }
      | Finding::Unreadable { out, .. } => {
        out.to_string_lossy().into_owned()
      }
      Finding::Missing { src }
      | Finding::Unfiled { src, .. }
      | Finding::UnreadRow { src, .. } => src.clone(),
    }
  }

  /// Whether ingest can settle this finding by updating the row or recreating output.
  fn a_run_settles(&self) -> bool {
    matches!(self, Finding::Moved { .. } | Finding::Missing { .. })
  }

  /// Whether a rebuild cannot resolve this without external evidence or repair.
  fn needs_a_hand(&self) -> bool {
    matches!(
      self,
      Finding::Disagrees { .. }
        | Finding::Unstamped { .. }
        | Finding::Unreadable { .. }
    )
  }
}

/// A row that disagrees with where its file is standing. Applying it writes the
/// folder's meaning into the manifest; the probabilities are left alone so the
/// disagreement stays visible.
#[derive(Debug, Clone)]
pub struct Move {
  pub src_path: String,
  pub out_path: String,
  /// Folder that determines the row's new status.
  pub folder: Folder,
  pub decision: Option<String>,
}

impl Move {
  pub(crate) fn apply_to(&self, r: &mut Record) {
    r.status = self.folder.status();
    r.decision = self.decision.clone();
    r.out_path = Some(self.out_path.clone());
  }
}

/// What one read of the folders said about the rows, and what it would change.
#[derive(Debug, Default)]
pub struct Recon {
  pub findings: Vec<Finding>,
  /// The rows the folders overrule, keyed by source path: what `ingest` folds into
  /// each row before it decides whether that photo has work to do, and what a
  /// rebuild settles by writing the row from the file instead.
  pub moves: HashMap<String, Move>,
  /// Files whose packet agreed with the row claiming them: the number that says the
  /// sweep looked at them rather than skipping past. Zero from a run that read no
  /// claimed packets is not a finding; it is what the cheap pass costs.
  pub agreed: usize,
}

impl Recon {
  /// Reconcile folder listings first, then read packets for unclaimed names.
  pub(crate) fn reconcile(
    dirs: &Dirs,
    manifest: &Manifest,
    workers: usize,
  ) -> Result<Recon> {
    let cheap = claimed(&dirs.jpegs(), Some(manifest))?;
    let packets = read_packets(&cheap.unclaimed, workers)?;
    Ok(cheap.settle(&packets))
  }

  /// Return folder findings ingest cannot settle, excluding already-reported unread rows.
  pub fn left(&self) -> Vec<&Finding> {
    self
      .findings
      .iter()
      .filter(|f| {
        !f.a_run_settles() && !matches!(f, Finding::UnreadRow { .. })
      })
      .collect()
  }

  /// What a folder says about a row: the finding, and the write that settles it.
  fn moved(&mut self, r: &Record, out_path: &str, folder: Folder) {
    self.findings.push(Finding::Moved {
      out: PathBuf::from(out_path),
      src: r.src_path.clone(),
      folder,
    });
    self.moves.insert(
      r.src_path.clone(),
      Move {
        src_path: r.src_path.clone(),
        out_path: out_path.to_string(),
        folder,
        decision: folder.decision(r.decision.as_deref()),
      },
    );
  }

  /// Compare a read packet with its row, counting agreement or recording disagreement.
  fn compare(
    &mut self,
    out: &Path,
    r: &Record,
    prov: &provenance::Provenance,
  ) {
    let claims = disagrees(prov, r);
    if claims.is_empty() {
      self.agreed += 1;
      return;
    }
    self.findings.push(Finding::Disagrees {
      out: out.to_path_buf(),
      src: r.src_path.clone(),
      claims,
    });
  }

  /// Record an absent packet separately from an unreadable file.
  fn unread(&mut self, path: &Path, reading: &Reading) {
    match reading {
      Reading::Absent => {
        self.findings.push(Finding::Unstamped {
          out: path.to_path_buf(),
        });
      }
      Reading::Unreadable(why) => {
        self.findings.push(Finding::Unreadable {
          out: path.to_path_buf(),
          why: format!("{why:#}"),
        });
      }
      Reading::Provenanced(_) => {}
    }
  }

  /// Sort findings by subject for stable, grouped output.
  fn sort(&mut self) {
    self.findings.sort_by_cached_key(|a| a.subject());
  }
}

/// What the rows and the folder listings say between themselves, before any file has
/// been opened: the cheap half, at one `stat` per row and one `readdir` per folder.
pub(crate) struct Claimed {
  /// Rows claiming outputs, sorted by source path.
  rows: Vec<Record>,
  /// Standing JPEGs by basename; exclusion wins duplicate names.
  standing: HashMap<String, (Folder, PathBuf)>,
  /// Outputs whose basenames no row claims.
  unclaimed: Vec<(Folder, PathBuf)>,
  /// Rows with unparseable statuses.
  unread_rows: Vec<UnreadableRow>,
}

/// Compare manifest output claims with a folder listing.
///
/// A missing manifest means every output is unclaimed.
pub(crate) fn claimed(
  jpegs: &[(Folder, PathBuf)],
  manifest: Option<&Manifest>,
) -> Result<Claimed> {
  let mut rows: Vec<Record> = match manifest {
    Some(m) => m.outputs()?,
    None => Vec::new(),
  };
  rows.sort_by(|a, b| a.src_path.cmp(&b.src_path));
  let unread_rows = match manifest {
    Some(m) => m.unreadable_rows()?,
    None => Vec::new(),
  };
  // Include output paths retained by failed rows.
  let known: HashSet<String> = rows
    .iter()
    .filter_map(|r| basename(Path::new(r.out_path.as_deref()?)))
    .collect();
  let mut standing: HashMap<String, (Folder, PathBuf)> =
    HashMap::new();
  let mut unclaimed = Vec::new();
  for (folder, path) in jpegs {
    let Some(name) = basename(path) else {
      continue;
    };
    // Match `Dirs::answers`: exclusion wins a duplicate basename.
    let keep = standing
      .get(&name)
      .is_none_or(|(seen, _)| *seen != Folder::Exclude);
    if keep {
      standing.insert(name.clone(), (*folder, path.clone()));
    }
    if !known.contains(&name) {
      unclaimed.push((*folder, path.clone()));
    }
  }
  Ok(Claimed {
    rows,
    standing,
    unclaimed,
    unread_rows,
  })
}

impl Claimed {
  /// Reconcile rows and standing files using whichever packets were read.
  ///
  /// Unread or unopened files are not treated as provenance disagreements.
  fn settle(self, packets: &Packets) -> Recon {
    let mut recon = Recon::default();
    // Index rows owed an output by content hash for renamed-file recovery.
    let mut owes: HashMap<String, Vec<&Record>> = HashMap::new();
    for r in &self.rows {
      let Some(out) = r.out_path.as_deref() else {
        continue;
      };
      let standing =
        basename(Path::new(out)).and_then(|n| self.standing.get(&n));
      match standing {
        Some((folder, path)) => {
          let out_path = path.to_string_lossy().into_owned();
          // Only folder-backed statuses can disagree with the output folder.
          let Some(row_folder) = Folder::of_status(r.status) else {
            // Failed rows retain earlier outputs and report them as unfiled.
            if r.status == Status::Error {
              recon.findings.push(Finding::Unfiled {
                src: r.src_path.clone(),
                folder: *folder,
              });
            }
            continue;
          };
          // Folder location, not a re-derived decision, determines a move.
          if *folder != row_folder || out != out_path {
            recon.moved(r, &out_path, *folder);
          }
          // Compare embedded claims when this packet was read.
          match packets.said(path) {
            Some((_, Reading::Provenanced(prov))) => {
              recon.compare(path, r, prov);
            }
            Some((_, reading)) => {
              recon.unread(path, reading);
            }
            None => {}
          }
        }
        // Not standing under the name the row claims. A row that names no folder owes
        // no file; one that names a folder is owed one, unless the pass below finds
        // its photo under a name that changed.
        None => match Folder::of_status(r.status) {
          None => {}
          Some(_) => match r.sha256.as_deref() {
            Some(sha) => {
              owes.entry(sha.to_string()).or_default().push(r)
            }
            None => recon.findings.push(Finding::Missing {
              src: r.src_path.clone(),
            }),
          },
        },
      }
    }

    // The files no row claimed by name: the only ones a cheap pass had to open.
    for (folder, path) in &self.unclaimed {
      let Some((_, reading)) = packets.said(path) else {
        continue;
      };
      let prov = match reading {
        Reading::Provenanced(prov) => prov,
        _ => {
          recon.unread(path, reading);
          continue;
        }
      };
      // Match by packet hash only among rows still owed outputs. If several rows
      // share a hash, pop one deterministically and leave the others missing.
      let owed = prov
        .sha256
        .as_deref()
        .and_then(|sha| owes.get_mut(sha))
        .and_then(|rows| rows.pop());
      match owed {
        Some(r) => {
          recon.moved(r, &path.to_string_lossy(), *folder);
          // Also compare the remaining embedded claims for renamed files.
          recon.compare(path, r, prov);
        }
        None => {
          recon.findings.push(Finding::Orphan { out: path.clone() })
        }
      }
    }

    for r in owes.values().flatten() {
      recon.findings.push(Finding::Missing {
        src: r.src_path.clone(),
      });
    }
    for row in &self.unread_rows {
      recon.findings.push(Finding::UnreadRow {
        src: row.src_path.clone(),
        status: row.status.clone(),
      });
    }
    recon.sort();
    recon
  }
}

/// Return a lossy basename so non-UTF-8 output names remain visible to reconciliation.
fn basename(path: &Path) -> Option<String> {
  path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Return row/packet fields that disagree; missing claims are not contradictions.
///
/// Pending source rows and packets without an identity form are exempt from source comparison.
fn disagrees(
  prov: &provenance::Provenance,
  row: &Record,
) -> Vec<&'static str> {
  let mut claims = Vec::new();
  for (column, in_row, in_file) in [
    ("sha", row.sha256.as_deref(), prov.sha256.as_deref()),
    ("phash", row.phash.as_deref(), prov.phash.as_deref()),
  ] {
    let against = match (in_row, in_file) {
      (Some(in_row), Some(in_file)) => !same_hex(in_row, in_file),
      _ => false,
    };
    if against {
      claims.push(column);
    }
  }
  // Render the row in the packet's identity form; never compare an absent identity.
  if provenance::is_pending(&row.src_path) {
    return claims;
  }
  let Some(form) = prov.identity.form() else {
    return claims;
  };
  if prov.identity != form.identity(Path::new(&row.src_path)) {
    claims.push("source");
  }
  claims
}

/// Compare hexadecimal packet and row values case-insensitively.
fn same_hex(in_row: &str, in_file: &str) -> bool {
  in_row.eq_ignore_ascii_case(in_file)
}

/// What one read of the library said.
#[derive(Debug, Default)]
pub struct Report {
  /// Every disagreement between the folders and the rows, in one order.
  pub findings: Vec<Finding>,
  /// Rows written from a JPEG in `final/`.
  pub keepers: usize,
  pub excluded: usize,
  /// Duplicate rows restored from keepers' `dup=` lists.
  pub duplicates: usize,
  /// Rows keyed by content hash because their packets have no source identity.
  pub unnamed: usize,
  /// Files whose packet agreed with the row claiming them.
  pub agreed: usize,
  /// Location of the preserved pre-rebuild database, if any.
  pub preserved: Option<PathBuf>,
  /// Whether this report came from a pass that wrote nothing.
  pub dry_run: bool,
}

impl Report {
  /// Format rebuild totals; dry runs show duplicate count as unavailable.
  pub fn line(&self) -> String {
    let left = self.unsettled();
    let of = |kind: fn(&Finding) -> bool| {
      left.iter().filter(|f| kind(f)).count()
    };
    let dup = match (self.dry_run, self.duplicates) {
      (true, _) => "–".to_string(),
      (false, n) => n.to_string(),
    };
    format!(
      "rebuild{}: {} keepers · {} excluded · {} duplicate paths · {} \
       unstamped · {} unreadable · {} left to fix",
      if self.dry_run { " (dry run)" } else { "" },
      self.keepers,
      self.excluded,
      dup,
      of(|f| matches!(f, Finding::Unstamped { .. })),
      of(|f| matches!(f, Finding::Unreadable { .. })),
      left.len(),
    )
  }

  /// Return findings left after this pass; dry runs leave every finding unsettled.
  fn unsettled(&self) -> Vec<&Finding> {
    self
      .findings
      .iter()
      .filter(|f| self.dry_run || f.needs_a_hand())
      .collect()
  }

  /// Whether no findings remain unresolved.
  pub fn is_settled(&self) -> bool {
    self.unsettled().is_empty()
  }

  /// Format up to 20 unresolved findings, followed by the remaining count.
  pub fn unresolved(&self) -> Vec<String> {
    const SHOWN: usize = 20;
    let lines: Vec<String> =
      self.unsettled().iter().map(|f| f.line()).collect();
    if lines.len() <= SHOWN {
      return lines;
    }
    let mut shown: Vec<String> =
      lines.iter().take(SHOWN).cloned().collect();
    shown.push(format!(
      "            … and {} more, in path order",
      lines.len() - SHOWN
    ));
    shown
  }

  /// Return follow-up actions for unresolved findings and preserved state.
  pub fn pending(&self) -> Vec<String> {
    let mut parts = Vec::new();
    if self.unnamed > 0 {
      parts.push(format!(
        "{} sources unnamed — they are keyed by content hash, which is what \
         `[output].identity = \"none\"` writes, and the next ingest matches \
         them by sha and gives each row its path",
        self.unnamed
      ));
    }
    if let Some(aside) = &self.preserved {
      parts.push(format!(
        "previous manifest kept as {}",
        aside.display()
      ));
    }
    let left = self.unsettled();
    if left.iter().any(|f| !f.needs_a_hand()) {
      parts.push(
        "run `photo-collect rebuild` to write the rows the folders describe, or \
         `photo-collect ingest` to apply the moves and re-create the files — an \
         ordinary run asks again about any photo whose last attempt failed"
          .to_string(),
      );
    }
    if left.iter().any(|f| f.needs_a_hand()) {
      parts.push(
        "a file that disagrees about its own source is not fixed by a rebuild: \
         `exiftool -UserComment <file>` prints what the JPEG claims, and deleting \
         that JPEG is what has `ingest` write the packet again from the source"
          .to_string(),
      );
    }
    if left.iter().any(|f| matches!(f, Finding::UnreadRow { .. })) {
      let known = Status::ALL
        .iter()
        .map(|s| format!("'{}'", s.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
      parts.push(format!(
        "a row with a status this build has no name for is left alone on purpose \
         — not read, not weighed, not grouped, not retired — so an ordinary run \
         neither fixes it nor spreads it: `sqlite3 <manifest>` and `select \
         src_path, status from photos where status not in ({known})` lists them all"
      ));
    }
    parts
  }

  /// Report how many claimed packets agreed with their rows.
  pub fn agreed_line(&self) -> Option<String> {
    (self.agreed > 0).then(|| {
      format!("{} files' provenance agrees with its row", self.agreed)
    })
  }
}

/// Rebuild the manifest from output folders and their embedded packets.
///
/// Folders determine status and decisions; packets supply the remaining metadata and
/// source files are not read. Dry runs write nothing. A successful write replaces the
/// database only after the fresh one is complete and preserves the old one aside.
/// Occasion naming uses `writer` when `[occasions].name` is enabled.
pub fn run(
  cfg: &Config,
  state_path: &Path,
  opts: Options<'_>,
  writer: Option<&dyn Writer>,
) -> Result<Report> {
  // Validate before reading packets or spending generation requests.
  cfg.validate()?;
  // Require a writer before a naming rebuild starts.
  if cfg.occasions.name && !opts.dry_run && writer.is_none() {
    bail!(
      "[occasions].name is on, so a rebuild names the occasions it writes, and \
       there is no writer to ask — set [describe].url"
    );
  }
  let dirs = match opts.at {
    Some(root) => Dirs::from_root(root, cfg),
    None => Dirs::resolve(cfg)?,
  };
  // Open an existing manifest for reconciliation without creating one for a dry run.
  let prior = state_path
    .exists()
    .then(|| Manifest::open(state_path))
    .transpose()?;
  let jpegs = dirs.jpegs();
  let packets = read_packets(&jpegs, cfg.worker_count())?;
  let recon = claimed(&jpegs, prior.as_ref())?.settle(&packets);
  // The whole report, from the same read, with no database written: what `check` was.
  if opts.dry_run {
    let speaking = packets.speaking();
    let in_folder = |want: Folder| {
      speaking.iter().filter(|f| f.folder == want).count()
    };
    return Ok(Report {
      findings: recon.findings,
      agreed: recon.agreed,
      // Count folder contents; duplicate rows require an actual write.
      keepers: in_folder(Folder::Final),
      excluded: in_folder(Folder::Exclude),
      dry_run: true,
      ..Default::default()
    });
  }
  drop(prior);

  let found = packets.speaking();
  if found.is_empty() {
    bail!(
      "nothing in the output folders carries provenance, so there is nothing \
       to rebuild from — refusing to write an empty manifest over a library \
       this tool cannot see. {} files were read. A file written before \
       provenance existed holds nothing to read back, so those want a run over \
       the sources with the outputs moved aside, which writes them again with \
       their packets. A folder that is empty or misconfigured is the other \
       answer.",
      packets.len(),
    );
  }

  let fresh = state_path.with_extension("sqlite3.rebuilding");
  // Discard stale temporary database files before starting the fresh manifest.
  for suffix in ["", "-wal", "-shm"] {
    let _ = std::fs::remove_file(with_suffix(&fresh, suffix));
  }
  let manifest = Manifest::open(&fresh)?;

  let mut report = Report::default();
  // Track sources already written so keepers and duplicate lists cannot duplicate rows.
  let mut written: HashSet<String> = HashSet::new();

  for found in &found {
    let src = source_of(found.prov, found.out);
    if !written.insert(src.clone()) {
      eprintln!(
        "two files claim {src}, so {} is left out of the rebuilt manifest: \
         that is a cluster with two keepers, and the file with no row behind it \
         is reported as an orphan",
        found.out.display()
      );
      continue;
    }
    let record = row(found, &src, cfg);
    match found.folder {
      Folder::Final => report.keepers += 1,
      Folder::Exclude => report.excluded += 1,
    }
    write_row(&manifest, &record)?;
    report.duplicates +=
      stamp_duplicates(&manifest, found.prov, &src, &mut written)?;
  }

  // Count pending source keys across both keeper and duplicate row writes.
  report.unnamed = manifest.pending_sources()?;

  // Regroup occasions from packet capture times.
  occasion::refresh(&manifest, &cfg.occasions)?;
  // Name occasions before replacing the old manifest so naming failures preserve it.
  if cfg.occasions.name {
    let pass = occasion::name(
      &manifest,
      writer.expect("checked above"),
      cfg.model.category_min,
    )?;
    if !pass.is_quiet() {
      println!("{}", pass.line());
    }
  }
  drop(manifest);

  // Carry forward findings that the fresh rows did not resolve.
  report.findings = recon.findings;
  report.agreed = recon.agreed;
  report.preserved = swap(state_path, &fresh)?;
  Ok(report)
}

/// Write a rebuilt row and restore its alt text without inventing a landmark.
fn write_row(manifest: &Manifest, record: &Record) -> Result<()> {
  manifest.upsert(record)?;
  if let Some(alt) = record.alt.clone() {
    manifest.set_caption(&record.src_path, &alt, None)?;
  }
  Ok(())
}

/// Build a row from one stamped JPEG, using its folder rather than re-derived answers
/// to determine status and decision so hand-made placements survive recovery.
fn row(found: &Found<'_>, src: &str, cfg: &Config) -> Record {
  let prov = found.prov;
  let said = prov
    .answers
    .as_deref()
    .and_then(Answers::from_json)
    .map(|a| decide::classify(&a, &cfg.model.criteria()));
  let decision = found
    .folder
    .decision(said.map(|decision| decision.as_str()));
  // Reserve `error` for exclusions a decision does not already explain.
  let explained = decision.is_some();
  Record {
    src_path: src.to_string(),
    // Preserve source cache keys from the packet for future change detection.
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
    out_bytes: std::fs::metadata(found.out)
      .map(|md| md.len() as i64)
      .unwrap_or(0),
    error: (!explained).then(|| floor_note(prov, cfg)).flatten(),
    alt: prov.alt.clone(),
  }
}

/// Explain a size-floor exclusion from original dimensions in the packet.
///
/// Uses the current floor and is called only when no decision already explains the row.
fn floor_note(
  prov: &provenance::Provenance,
  cfg: &Config,
) -> Option<String> {
  let (w, h) = (prov.width?, prov.height?);
  let (w, h) = (u32::try_from(w).ok()?, u32::try_from(h).ok()?);
  cfg.output.floor_note(w, h)
}

/// Restore duplicate rows from a keeper's embedded `dup` list.
///
/// With `identity = "none"`, exact copies can share the keeper's content key and be
/// skipped; near copies retain their own hash and distance.
fn stamp_duplicates(
  manifest: &Manifest,
  prov: &provenance::Provenance,
  keeper: &str,
  written: &mut HashSet<String>,
) -> Result<usize> {
  let mut n = 0;
  for line in &prov.dup {
    let Some(named) = cluster::parse_name(line) else {
      // Ignore truncated duplicate-list markers.
      continue;
    };
    let Some(src) = named.identity.row_key(Some(&named.sha)) else {
      continue;
    };
    if !written.insert(src.clone()) {
      continue;
    }
    manifest.upsert(&Record {
      src_path: src,
      sha256: Some(named.sha),
      // Preserve near-duplicate distance from `d=`.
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

/// Resolve a packet's row key, falling back to a pending output key when neither a
/// source path nor content hash is available.
fn source_of(prov: &provenance::Provenance, out: &Path) -> String {
  prov
    .identity
    .row_key(prov.sha256.as_deref())
    .unwrap_or_else(|| {
      let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
      provenance::pending_out(&name)
    })
}

/// Preserve the old database and sidecars, then install the fresh manifest.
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
  use crate::dirs::canonical;
  use crate::pipeline::{self};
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
        // `run` canonicalizes the source root, and `plain` keys a row by that
        // canonical path, so a test that keyed a row by `/var/...` while the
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
          library: None,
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

  const OFF: pipeline::Options = pipeline::Options { dry_run: false };

  /// `photo-collect rebuild` over the configured folders. No arguments and no
  /// writer: every test here leaves `[occasions].name` off, which is the default,
  /// and the one that turns it on calls `run` with a fake in the room.
  fn rebuilt(cfg: &Config, db: &Path) -> Result<Report> {
    run(cfg, db, Options::default(), None)
  }

  /// What a read found of one kind.
  /// How many of this report's findings are of one kind. The report's own line counts
  /// the unsettled ones; a test asking about a file that would not open wants the
  /// finding whether or not a rebuild could settle it.
  fn tally(report: &Report, kind: fn(&Finding) -> bool) -> usize {
    report.findings.iter().filter(|f| kind(f)).count()
  }

  fn unstamped(report: &Report) -> usize {
    tally(report, |f| matches!(f, Finding::Unstamped { .. }))
  }

  fn unreadable(report: &Report) -> usize {
    tally(report, |f| matches!(f, Finding::Unreadable { .. }))
  }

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
    let rows = statuses(&before);
    let source_bytes = before.stats(0.5).unwrap().placed_source_bytes;
    drop(before);

    lose(&fx.db);
    let report = rebuilt(&cfg, &fx.db).unwrap();
    assert_eq!(unreadable(&report), 0);
    assert_eq!(
      unstamped(&report),
      0,
      "every file here was written by us"
    );
    assert_eq!(
      report.unnamed, 0,
      "and `plain` named every source out of its own packet"
    );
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
  /// mounted — which is what step 6 was for, and was not true before it.
  ///
  /// A source is written into a JPEG in one of two spellings, and neither of them has
  /// to be resolved against anything: `plain` writes the path, `none` writes nothing
  /// and is keyed by content. So the key a row is written under is the same answer
  /// with the share mounted and with it asleep, and it is the same answer the *next*
  /// run computes — which still matters, because a rebuild that keyed a photo by a
  /// placeholder and an ingest that later finds the real path are the same photo, and
  /// putting them together is the cascade's rename rather than a duplicate. Getting it
  /// wrong is the quiet kind of loss: it reports success the whole way.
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
  /// The two rebuilds agree on every count including the one that used to say whether
  /// the sources were mounted: `unnamed` is now a property of the form, not of the
  /// machine. Then the share comes back and the next ingest runs — for a `none`
  /// library that is the run that re-meets every source by hash and hands each row its
  /// path, one read per photo and no model call, which is the price of the mode and
  /// stays asserted as one. For `plain` there is nothing to pay: nothing moves.
  #[test]
  fn every_identity_form_keys_one_photo_the_same_two_ways() {
    for form in [IdentityForm::Plain, IdentityForm::None] {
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
      let rows = statuses(&before);
      drop(before);
      let sources: Vec<String> = ["hand.jpg", "small.jpg"]
        .iter()
        .map(|n| fx.s.join(n).to_string_lossy().into_owned())
        .collect();

      // `plain` names a source wherever it is read and `none` never does, and
      // neither of those answers depends on what happens to be mounted — which is
      // the whole difference between this test and the one it replaces.
      let names = matches!(form, IdentityForm::Plain);
      let checked = |keys: &[String], when: &str| {
        assert_eq!(
          pending(keys),
          if names { 0 } else { keys.len() },
          "{form:?} {when}: {keys:?}"
        );
        if names {
          assert_eq!(keys, sources, "{form:?} {when}");
        }
      };

      // Mounted: both rows come back, keyed on their own sources where the form
      // can name one at all.
      lose(&fx.db);
      let mounted = rebuilt(&cfg, &fx.db).unwrap();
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
      checked(&keys, "mounted");
      let why = reasons_of(&after);
      assert_eq!(
        why,
        vec!["too small: 96x96".to_string()],
        "{form:?}: the size floor's is the one reason a `decision` column does not \
         spell, and the JPEG on disk is 32 pixels across — so those numbers came out \
         of the packet and nowhere else"
      );
      drop(after);

      // Nothing mounted: the same library, the same keys, the same line. Before
      // step 6 this is where a `name` library's rows turned into digests and
      // `unnamed` became the report's way of saying which of the two had run.
      lose(&fx.db);
      let blind = Config {
        paths: Paths {
          library: None,
          sources: vec![],
          ..cfg.paths.clone()
        },
        ..cfg.clone()
      };
      let blind_run = rebuilt(&blind, &fx.db).unwrap();
      assert_eq!(
        blind_run.line(),
        mounted.line(),
        "the same library either way — a rebuild reads the two folders and \
         nothing that might or might not be mounted"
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
      checked(&blind_keys, "unmounted");
      assert_eq!(
        blind_keys, keys,
        "{form:?}: unmounting the sources moves no row's key"
      );
      // And the floor's reason attaches with nothing mounted either, because it
      // comes out of the file the row was read from rather than out of anything
      // that had to be looked up by a key.
      assert_eq!(reasons_of(&after).len(), 1, "{form:?}");
      drop(after);

      // The share comes back. A `none` library's placeholder keys each become a
      // path — a rename, paid for by one read and no model call — and a `plain`
      // one has nothing to become. Neither photo is re-encoded or retired.
      let again = ask_and_keep(&cfg, &fx.db).unwrap();
      assert_eq!(again.errors, 0, "{form:?}");
      assert_eq!(
        again.gone, 0,
        "a placeholder is not a deleted photo"
      );
      assert_eq!(again.wrote, 0, "{form:?}: nothing was re-encoded");
      assert_eq!(
        again.renamed,
        pending(&blind_keys),
        "{form:?}: every row left keyed by a placeholder is named again by \
         its content hash, and a row that already named its source is left \
         alone — neither needed a model to do it"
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
    lose(&fx.db);
    rebuilt(&cfg, &fx.db).unwrap();

    let after = ask_and_keep(&cfg, &fx.db).unwrap();
    assert_eq!(
      after.queued, 0,
      "not one keeper looks changed: size and mtime came out of the packet"
    );
    assert_eq!(after.wrote, 0);
    assert_eq!(after.gone, 0);
  }

  /// A `none` row whose source is nowhere to be found waits in the key, and the next
  /// run with the share back gives it its path.
  ///
  /// This is the half of step 6 that has to work on a restore from a backup on a
  /// machine that is not the NAS. `none` says nothing about where a photo came from, so
  /// a rebuilt row admits it in its own key — `#sha=`, a content hash and no invented
  /// path — and the price is deferred to the next ingest, which re-meets the source by
  /// that hash and renames the row. The cascade's exemption is the other half: a row
  /// that admits it does not know where its source is does not need its old path proved
  /// missing before a new one is better than it.
  #[test]
  fn an_unmounted_source_waits_in_the_key_and_is_resolved_by_the_next_run(
  ) {
    let fx = Fixture::new("unmounted");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.output.identity = IdentityForm::None;
    ask_and_keep(&cfg, &fx.db).unwrap();
    lose(&fx.db);

    let blind = Config {
      paths: Paths {
        library: None,
        sources: vec![],
        ..cfg.paths.clone()
      },
      ..cfg.clone()
    };
    let report = rebuilt(&blind, &fx.db).unwrap();
    assert_eq!(report.keepers, 1);
    assert_eq!(
      report.unnamed, 1,
      "the source is nowhere to be found, and `none` is the form that \
       cannot name one even when it is"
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
    assert_eq!(again.renamed, 1, "the hash became a path");
    assert_eq!(
      again.wrote, 0,
      "and no second JPEG was written for it"
    );
    let m = Manifest::open(&fx.db).unwrap();
    let row = m
      .get(&fx.s.join("a.jpg").to_string_lossy())
      .unwrap()
      .expect("the row, named after its source at last");
    assert!(!provenance::is_pending(&row.src_path));
  }

  /// What a `none` rebuild recovers out of a keeper's list and what it cannot: the
  /// near copies come back and the exact ones do not.
  ///
  /// The price of a form is what an operator is quoted when choosing between two of
  /// them, so the quote has to be the real one rather than the round number. An exact
  /// copy's whole identity in `none` is its content hash, which *is* the keeper's, so
  /// nothing can tell the two apart and the copy gets no row. A near copy's hash is its
  /// own, and its `d=<hamming>` is written ahead of the identity in every form, so the
  /// keeper still names it well enough to key a row by content. The loss is therefore
  /// "the exact half", not "every duplicate" — asserted here as a difference between the
  /// two forms over one library, since the fixture is identical on both sides and only
  /// the count moves.
  ///
  /// `unnamed` is asserted in the same breath, and for the same reason it is read off
  /// the finished database: in a `none` library the duplicate rows are placeholders too,
  /// so a count of keepers alone would understate what the next ingest is on the hook
  /// for re-meeting.
  #[test]
  fn a_none_rebuild_keeps_its_near_copies_and_loses_its_exact_ones() {
    /// Rows the keeper's list accounts for, whichever kind they were filed as.
    fn folded(m: &Manifest) -> i64 {
      statuses(m)
        .into_iter()
        .filter(|(s, _)| {
          *s == Status::DupExact.as_str()
            || *s == Status::DupNear.as_str()
        })
        .map(|(_, n)| n)
        .sum()
    }

    for form in [IdentityForm::Plain, IdentityForm::None] {
      let fx = Fixture::new("form-duplicates");
      make_jpeg(&fx.s.join("a.jpg"), 0);
      // Byte-identical: the content hash answers for it outright, and in `none` that
      // hash is the keeper's own.
      std::fs::copy(fx.s.join("a.jpg"), fx.s.join("exact.jpg"))
        .unwrap();
      // The same pixels in a second file: a JPEG comment past the end-of-image marker,
      // where a content hash sees a different file and a perceptual one sees the same
      // photo. `d=0`, and the only stable near-duplicate this generator makes.
      let mut near = std::fs::read(fx.s.join("a.jpg")).unwrap();
      near.extend_from_slice(b"\xff\xfe\x00\x06edit");
      std::fs::write(fx.s.join("near.jpg"), near).unwrap();

      let mut cfg = fx.config();
      cfg.output.identity = form;
      ask_and_keep(&cfg, &fx.db).unwrap();
      let ingested = Manifest::open(&fx.db).unwrap();
      assert_eq!(
        folded(&ingested),
        2,
        "{form:?}: the run folds both copies into one keeper, so the \
         rebuild has two names to read back"
      );
      drop(ingested);

      lose(&fx.db);
      let report = rebuilt(&cfg, &fx.db).unwrap();
      assert_eq!(report.keepers, 1, "{form:?}");
      let (dupes, unnamed) = match form {
        // Every copy named by a path of its own, and no placeholder anywhere.
        IdentityForm::Plain => (2, 0),
        // The near copy, keyed by its own hash. The exact one cannot be told from
        // the photo standing in the folder, and nothing is invented to break the tie.
        IdentityForm::None => (1, 2),
      };
      assert_eq!(
        report.duplicates,
        dupes,
        "{form:?}: {}",
        report.line()
      );
      assert_eq!(
        report.unnamed, unnamed,
        "{form:?}: every row that cannot name a source, keeper and \
         duplicate alike"
      );
    }
  }

  /// A rebuild needs nothing an operator has to supply.
  ///
  /// It used to need the library's salt, and to refuse a write outright when there was
  /// no database to inherit one from: a fresh salt orphans every `dir=` digest. Step 6
  /// deleted the digest, so the recovery from a lost manifest is now just the command —
  /// no arguments, no secret, no prior database. This is the test that says so.
  ///
  /// The `--dry-run` half is the same claim about the report a person asks *first*:
  /// "my manifest is gone, what do these folders hold?" answered with nothing written,
  /// and no database created by the asking.
  #[test]
  fn a_rebuild_with_no_manifest_and_no_arguments_writes() {
    let fx = Fixture::new("nothing-to-inherit");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    ask_and_keep(&cfg, &fx.db).unwrap();
    lose(&fx.db);

    let report = rebuilt(&cfg, &fx.db).unwrap();
    assert_eq!(report.keepers, 1, "the one JPEG in `final/`");
    assert_eq!(report.unnamed, 0, "and `plain` named its source");
    let after = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      keys_of(&after),
      vec![fx.s.join("a.jpg").to_string_lossy().into_owned()],
      "the whole library, out of one file's own packet"
    );

    // The report over the same folder, with the database it just wrote removed again.
    drop(after);
    lose(&fx.db);
    let report = run(
      &cfg,
      &fx.db,
      Options {
        dry_run: true,
        ..Default::default()
      },
      None,
    )
    .unwrap();
    assert_eq!(report.keepers, 1, "the one JPEG in `final/`");
    assert_eq!(
      tally(&report, |f| matches!(f, Finding::Orphan { .. })),
      1,
      "and nothing standing behind it, which is the whole story a lost \
       manifest has to tell: {:?}",
      report.findings
    );
    assert!(
      !report.is_settled(),
      "a report settles nothing, so it exits non-zero on its own findings"
    );
    assert!(
      !fx.db.exists(),
      "and the report that answered created no database either"
    );
  }

  /// A rebuild reads `[model]` and `[output]` to turn a packet back into a row, so it
  /// checks them the way `ingest` does — and it is the command an operator reaches for
  /// *after* something has gone wrong, which is the worst place to discover a typo.
  ///
  /// The failure worth pinning is not the crash nobody would write on purpose; it is
  /// the silent one. `review_lo` above 1.0 makes every stored answer classify as
  /// `keep`, so every rebuilt exclusion in `exclude/` comes back with
  /// `decision = keep` — the exact state the reclassification guard treats as a hand's
  /// and refuses to move. A recovery would then not merely mislabel the library, it
  /// would *defend* the mislabelling against every later run. `--dry-run` is refused
  /// for the same reason `ingest --dry-run` is not: an invalid number is a broken
  /// install, not a missing capability, and the report's own counts would be computed
  /// under it.
  #[test]
  fn a_rebuild_refuses_a_config_ingest_would_refuse() {
    let fx = Fixture::new("rebuild-validates");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    ask_and_keep(&cfg, &fx.db).unwrap();
    // Broken only now, so the library exists to be recovered wrongly.
    let mut broken = fx.config();
    broken.model.review_lo = 4.0;

    // The refusal `ingest` already makes, quoted so the two commands are pinned to
    // one sentence rather than to two that happen to agree today.
    let via_ingest = format!(
      "{:#}",
      pipeline::run(&broken, OFF, &fx.db).unwrap_err()
    );
    assert!(via_ingest.contains("review_lo"), "{via_ingest}");

    for (label, opts) in [
      ("a write", Options::default()),
      (
        "a report",
        Options {
          dry_run: true,
          ..Default::default()
        },
      ),
    ] {
      let msg = format!(
        "{:#}",
        run(&broken, &fx.db, opts, None).err().unwrap_or_else(
          || panic!("{label} must refuse review_lo = 4.0")
        )
      );
      assert_eq!(
        msg, via_ingest,
        "{label}: same refusal, same words"
      );
    }
  }

  /// Require a writer for a naming rebuild; dry runs do not require one.
  #[test]
  fn a_rebuild_that_means_to_name_refuses_without_a_writer() {
    let fx = Fixture::new("naming-no-writer");
    // Two, not three: `make_jpeg` only distinguishes mode 0 from the rest, so two
    // is what this fixture can hold without one of them deduping away — and two is
    // what `min_photos` is set to below.
    for mode in 0..2u8 {
      make_jpeg(&fx.s.join(format!("{mode}.jpg")), mode);
    }
    let mut cfg = fx.config();
    cfg.occasions.min_photos = 2;
    ask_and_keep(&cfg, &fx.db).unwrap();
    // The key goes on after the library exists, because a *run* refuses the same
    // combination for the same reason and this test is about the recovery.
    cfg.occasions.name = true;

    let err = rebuilt(&cfg, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[occasions].name"), "{err}");
    assert!(err.contains("[describe].url"), "{err}");

    let report = run(
      &cfg,
      &fx.db,
      Options {
        dry_run: true,
        ..Default::default()
      },
      None,
    )
    .unwrap();
    assert_eq!(
      report.keepers, 2,
      "and the report answered the same photos without asking anybody"
    );

    // With the key off the same rebuild finishes, and says nothing about names.
    cfg.occasions.name = false;
    let report = rebuilt(&cfg, &fx.db).unwrap();
    assert_eq!(report.keepers, 2);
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

    let err = rebuilt(&cfg, &fx.db).unwrap_err().to_string();
    assert!(
      err.contains("refusing to write an empty manifest"),
      "{err}"
    );
    assert!(!fx.db.exists());
  }

  /// A library copied somewhere else is rebuilt from *that* copy — folders and all —
  /// under the folder names `[paths]` gives them.
  ///
  /// `--at` is the flag for a restored backup or a drive mounted somewhere else, and
  /// the shape of a library is the names in `[paths]` joined to the new root rather
  /// than the literals `final` and `exclude`. So the test renames the keeper folder in
  /// the copy and says so in config: an `--at` that read the configured folders, or
  /// that looked for a folder called `final`, reports an empty library with total
  /// confidence, which is the one outcome this step refuses everywhere else.
  #[test]
  fn rebuilding_at_a_folder_reads_that_folder_and_no_other() {
    let fx = Fixture::new("from");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("a-copy.jpg"))
      .unwrap();
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    ask_and_keep(&cfg, &fx.db).unwrap();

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
    let report = run(
      &cfg,
      &fx.db,
      Options {
        at: Some(&backup),
        ..Default::default()
      },
      None,
    )
    .unwrap();
    assert_eq!(unreadable(&report), 0);
    assert_eq!(
      unstamped(&report),
      0,
      "every file here was written by us"
    );
    assert_eq!(
      report.unnamed, 0,
      "and `plain` named every source out of its own packet, with the \
       library sitting under a folder no config points at"
    );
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

    let report = rebuilt(&cfg, &fx.db).unwrap();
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
