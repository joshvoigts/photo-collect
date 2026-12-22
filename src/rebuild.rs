//! What the two folders say, and the manifest written to agree with them.
//!
//! One read of the library, in two costs. [`claimed`] is the cheap half: one `stat`
//! per row that claims a file and one `readdir` per folder, which is all it takes to
//! see the gestures a person made with a file manager. [`Packets`] is the expensive
//! half: one 64 KiB read per file, which asks each JPEG where *it* came from — the
//! claim a filename cannot make. Between them they produce one list of [`Finding`]s
//! and the [`Move`]s that settle them, and every caller reads the same way:
//!
//! - `ingest` reconciles cheaply, applies the moves, and opens only the packets of
//!   the files no row claims by name — one read per gesture rather than one per photo.
//! - `rebuild` writes a fresh manifest out of the folders, which is what it costs
//!   anyway, so it reads every packet and reports the whole list.
//! - `rebuild --dry-run` is that same read with the writing left out: the report, and
//!   nothing else. It is what `check` used to be.
//!
//! **Why one reader rather than three.** `check`'s sweep, a rebuild's folder walk and
//! the comparison between a packet and a row used to be three passes over the same
//! block of bytes with three vocabularies for what disagreed — `Origins` and `Swap`
//! and `Field` in one file, `Found` and `absent` in another, `Move` in a third. Two
//! readers of one format drift, and the drift is invisible: the same library answers
//! different questions depending on which command was asked. So there is one
//! [`Finding`], one [`read_packets`], and one place that prints them.
//!
//! What it cannot recover and says so about:
//! [docs/internals.md](../docs/internals.md#rebuild).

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
  /// Rebuild the library rooted at this folder instead of at `[paths]`: a restored
  /// backup, or a drive mounted somewhere else.
  pub at: Option<&'a Path>,
  /// Report what the folders say and write nothing — the old `check`.
  pub dry_run: bool,
}

/// Which files a pass opened, and what each of them said about itself.
///
/// The whole of the expensive half of a read, and the only thing a caller hands back
/// to [`Claimed::settle`]. A file that is not in here was not read, and is not
/// reported on: [`Recon::reconcile`] never mistakes the absence of an answer for an
/// answer.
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

  /// Every file that named itself, in path order: the rows a rebuild is written
  /// from, and the order a report's warnings come out in.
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

/// Ask each of these files where it came from.
///
/// Scoped threads pulling from one cursor: the reads are independent and dominated
/// by how fast the share answers, which is the same reason `pipeline::run` hands its
/// workers a queue rather than a slice each — a static split lets one stalled file
/// hold up the thread that was handed it, and over SMB the tail is not uniform. No
/// lock is involved: the cursor is an atomic, and each thread keeps its own findings
/// until they are merged. Both shared values are borrowed out here so the `move`
/// closures copy a reference rather than try to take the file list with them.
///
/// The beat knows its total, because the file list is handed in whole — and the size
/// of that list is not the same from the two callers. A [`crate::rebuild`] hands in
/// every JPEG in the folders, which is the pass that dominates a recovery and beats
/// for minutes; an ingest hands in only the names no row claims, which is normally
/// nothing, so an ordinary run never prints this line at all.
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

/// One thing the folders and the rows say differently.
///
/// The whole vocabulary of a read, where there used to be three: what a folder sweep
/// reported (`moves`, `missing`, `orphans`, `unfiled`), what a packet sweep reported
/// (`swaps` by `Field`, `unstamped`, `unreadable`), and what a rebuild counted
/// (`absent`) were the same block of bytes read three ways, with the same three
/// failures spelled three ways. One list, in one order, printed by one loop.
#[derive(Debug)]
pub enum Finding {
  /// A row's JPEG is standing in a folder — or under a name — the row does not
  /// agree with: the gesture a person made with a file manager.
  ///
  /// The name is not part of the claim. A hand that drags a photo into `exclude/`
  /// when a file of that name is already there gets a numbered copy
  /// (`IMG_1 (1).jpg`), and the *file* is still the same photo, which is what the
  /// packet inside it says. Reconciling by name alone would call that one gesture two
  /// findings — a file gone and an orphan — and then write the photo a second time
  /// into the folder its row named, un-hiding what was hidden.
  Moved {
    out: PathBuf,
    src: String,
    folder: Folder,
  },
  /// A row that claims a folder with no JPEG standing in either. A target owed, not
  /// a folder somebody emptied on purpose: both folders are records.
  Missing { src: String },
  /// A JPEG in one of the two folders that no row stands behind, and no row's missing
  /// file it can be: a hand-copied photo, a keeper from another library, or every
  /// file in a library whose manifest has just been lost.
  Orphan { out: PathBuf },
  /// The file a row claims says something about its own source that the row
  /// disagrees with. The columns in dispute name it — `sha`, `phash`, `source`.
  ///
  /// The comparison a filename cannot make: a basename carries the capture second and
  /// 32 bits of the perceptual hash, so a swapped-in file has to be a photo that still
  /// hashes close enough to deserve the name it was given. The packet says where the
  /// file *came from*, which is a claim the name can never carry.
  Disagrees {
    out: PathBuf,
    src: String,
    claims: Vec<&'static str>,
  },
  /// A JPEG holding no packet at all: output from a build that wrote none, or
  /// somebody else's photo under one of our names.
  Unstamped { out: PathBuf },
  /// A file that could not be read, and so is evidence about nothing. Never reported
  /// as [`Finding::Unstamped`], which is what the refusal is for: a share that blinked
  /// would otherwise read as a folder of unprovenanced files, and a read that believed
  /// that is one rebuild away over a real library.
  Unreadable { out: PathBuf, why: String },
  /// A failed run's photo whose JPEG is still standing in a folder: the source path,
  /// and the folder it is standing in.
  ///
  /// `mark_error` records the failure and moves nothing else, so a run that could
  /// not reach the model leaves the JPEG a successful run placed years ago sitting
  /// in `final/` under a row that calls the photo unfinished. Nothing merges those
  /// and nothing should: a run that failed to ask must not re-decide the photo, and
  /// the failure has to stay a to-do item. But `ls` says keeper, the row says
  /// failure, and the command whose whole job is where those two disagree reporting
  /// *nothing* would be reporting an agreement it never looked for.
  ///
  /// `error` is the only status that can reach this, and `gone` is deliberately not
  /// in it: a retired row's JPEG is a keeper whose source walked off the share, which
  /// is a pair that adds up, and reading it as a finding would print one line per
  /// photo on an unmounted drive.
  Unfiled { src: String, folder: Folder },
  /// A row whose `status` column names no state, and so appears in none of the other
  /// findings: nothing can say what such a row means, least of all a read that reads
  /// statuses.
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

  /// The file or source this finding is about, which is what puts a report in an
  /// order two runs agree on — and what groups everything said about one photo
  /// together, which the old per-kind lists could not.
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

  /// Whether a run settles this. A run writes *files* out of the rows, so the
  /// only things it can act on are the two about a file that is not where its row
  /// points: it writes the folder's meaning into the row, and re-creates the JPEG
  /// the row owes.
  ///
  /// Read this together with [`Finding::needs_a_hand`], directly below, which is
  /// the same question about the other writer. The two sets are not equal and the
  /// gap between them is the point: [`Recon::left`] and
  /// [`Report::unsettled`] therefore disagree on `Orphan`, `Unfiled` and
  /// `UnreadRow`, because a rebuild — which writes *rows* out of the files —
  /// settles all three and a run cannot.
  fn a_run_settles(&self) -> bool {
    matches!(self, Finding::Moved { .. } | Finding::Missing { .. })
  }

  /// Whether even a rebuild leaves this standing, which is what the operator's own
  /// hands are for: `exiftool`, a source tree, a decoder. A rebuild writes the rows
  /// the folders imply, which reaches every finding but these; a pass that still
  /// cannot fix one says so and exits non-zero, because a report nobody can test
  /// with a script is a report a cron job prints every night.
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
  /// Which folder the file was found in — the whole of the row's new status, and the
  /// reason there is no `MoveKind`: with two folders and no queue, *where it is* is
  /// the entire set of things a file manager can be asked to say.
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
  /// Read the folders against the rows, opening only the packets the cheap pass said
  /// were worth opening. The three steps `ingest` makes: [`claimed`] first, then the
  /// packets of the names no row claims, then [`Claimed::settle`] — this function is
  /// those three in the order a run wants them.
  pub(crate) fn reconcile(
    dirs: &Dirs,
    manifest: &Manifest,
    workers: usize,
  ) -> Result<Recon> {
    let cheap = claimed(&dirs.jpegs(), Some(manifest))?;
    let packets = read_packets(&cheap.unclaimed, workers)?;
    Ok(cheap.settle(&packets))
  }

  /// What a run left standing: the findings about a *file* that no write driven by
  /// the rows reaches.
  ///
  /// Not the same list as [`Report::unsettled`], and the difference is the two
  /// writers rather than a slip: a run rebuilds files out of rows, so a JPEG no row
  /// stands behind and a failed row's JPEG outlast it, while a rebuild writes rows
  /// out of files and settles both. See [`Finding::a_run_settles`] and
  /// [`Finding::needs_a_hand`].
  ///
  /// `UnreadRow` is left out even though a run certainly does not settle it: such a
  /// row is announced by the run's own warning before the walk starts, naming the SQL
  /// that lists it, and counting it again in a sentence about folders reports one
  /// problem as two.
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

  /// What a file's packet says against the row claiming it: the count, or the
  /// finding.
  ///
  /// Called for a file found under the name its row claims *and* for one found by
  /// content, because the caller paid for the read either way. Skipping the second
  /// is how a photo hidden under a numbered name — the one file a cheap pass
  /// deliberately opens — ends up the one file the report asks nothing of, and how
  /// `agreed` quietly under-counts every gesture a rename renumbered.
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

  /// A file that spoke no packet, or spoke none this read could hear.
  ///
  /// The two are never merged into one another: the first is evidence about the file,
  /// the second is a fact about the read.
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

  /// Put the findings in one order.
  ///
  /// The read pulls files off one cursor, and `Manifest::outputs` has no `ORDER BY`
  /// to be stable against, so what the threads hand back is ordered by timing.
  /// Sorting here is what makes two runs over an unchanged library print the same
  /// thing — and a finding list nobody can diff against last run's is a list nobody
  /// reads twice. Each finding sorts by the file or the source it is about, so all
  /// three packet-side findings about one JPEG come out together, which the per-kind
  /// lists `check` printed could not manage. Findings keyed by a source sort with the
  /// sources rather than beside their photo's new path; a report is a diff, and a
  /// diff wants one anchor per line.
  fn sort(&mut self) {
    self.findings.sort_by_cached_key(|a| a.subject());
  }
}

/// What the rows and the folder listings say between themselves, before any file has
/// been opened: the cheap half, at one `stat` per row and one `readdir` per folder.
pub(crate) struct Claimed {
  /// Every row claiming a file, in source order, so a tie resolves the same way
  /// twice.
  rows: Vec<Record>,
  /// Every JPEG the folders hold, by basename: which folder it is standing in, and
  /// where it stands. The exclusion wins a name held twice, because a veto is the
  /// deliberate act of the two — the same precedence [`Dirs::answers`] gives.
  standing: HashMap<String, (Folder, PathBuf)>,
  /// The JPEGs whose basename no row claims. The only files worth opening: a name a
  /// row does claim already has an answer, and a name nobody claims is either a
  /// gesture to read or a photo with no row.
  unclaimed: Vec<(Folder, PathBuf)>,
  /// Rows whose `status` this build cannot read, which therefore claim nothing and
  /// are reported as what they are.
  unread_rows: Vec<UnreadableRow>,
}

/// Ask the rows what files they claim, and the listing what files the folders hold.
///
/// `jpegs` is [`Dirs::jpegs`], passed in rather than re-read: a pass that also opens
/// the packets walks the folders once, and "which files are the library's outputs" is
/// one list.
///
/// `manifest` is `None` for a library with no database at all, which is the case
/// `rebuild` is called for most often and the case with nothing to disagree with:
/// every file is then owed a row, and every row it gets is a row the folders describe.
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
  // Every claimed name, whatever the row's status: a failed rerun keeps the output
  // path an earlier success left, and that file is accounted for even though the row
  // no longer claims a folder.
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
    // A name really can be in both folders, and then the exclusion wins: it is the
    // deliberate act of the two, and the file left in `final/` is the one that did not
    // move. The precedence [`Dirs::answers`] spells, repeated here only because this
    // is the listing a reconciliation works from.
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
  /// Settle the two against each other, with the packets the caller managed to read.
  ///
  /// A file missing from `packets` was not opened, and nothing is said about it: the
  /// cheap pass reads the packets of the names no row claims and no more, so a run
  /// that bought one read per gesture does not report on the thirty thousand files it
  /// did not open. `rebuild` hands this every packet in the library, which it is
  /// reading anyway to write rows from, and gets the whole list — including the
  /// [`Finding::Disagrees`] a cheap pass cannot see.
  fn settle(self, packets: &Packets) -> Recon {
    let mut recon = Recon::default();
    // A row that claims a folder and cannot find its file under the name it claims may
    // still find it by content, below. Keyed by the bytes its own row says they are,
    // and a row with no hash has nothing a packet could answer to.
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
          // Only a folder's row has a folder-decided state, so only one can be out of
          // step with where its file is standing.
          let Some(row_folder) = Folder::of_status(r.status) else {
            // A failed rerun keeps both the JPEG an earlier success placed and the
            // row's claim to it, so the file sits in a folder its row no longer names.
            // Said out loud, and settled by nothing here: [`Finding::Unfiled`].
            if r.status == Status::Error {
              recon.findings.push(Finding::Unfiled {
                src: r.src_path.clone(),
                folder: *folder,
              });
            }
            continue;
          };
          // A folder says something the manifest does not already know only when the
          // file is not where the row says it is. Comparing the *derived* decision as
          // well — the rule this used to settle on — re-opens a photo that never
          // moved: a decision the folder would re-derive differently is a `move`, the
          // move rewrites the row, and an overwritten decision is a record of a
          // gesture nobody made. It cost the whole review pile a model call every run,
          // until there was no pile left to re-ask. What a folder can say is where the
          // file is.
          if *folder != row_folder || out != out_path {
            recon.moved(r, &out_path, *folder);
          }
          // The claim a name cannot make, when the caller paid for it.
          match packets.said(path) {
            Some((_, Reading::Provenanced(prov))) => {
              recon.compare(path, r, prov);
            }
            Some((_, reading)) => {
              recon.unread(path, reading);
            }
            // Not opened, so nothing is known: the cheap pass has no opinion about a
            // file it did not read, and never pretends one.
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
      // The row that is owed a file and whose bytes these are. A cluster shares one
      // sha across its keeper and the copies folded into it, which is why only the
      // rows that *owe* are candidates: a photo copied into `exclude/` beside its own
      // keeper is a copy and not a move, and the row that still has its file
      // elsewhere is not this file's row.
      //
      // Two owing rows can share one sha — the two frames of a burst whose keeper has
      // gone — and then one standing file cannot say which it came off. Taking the
      // last in source order is arbitrary and honest: the other keeps its `missing`
      // finding, so the ambiguity is reported rather than resolved into silence.
      let owed = prov
        .sha256
        .as_deref()
        .and_then(|sha| owes.get_mut(sha))
        .and_then(|rows| rows.pop());
      match owed {
        Some(r) => {
          recon.moved(r, &path.to_string_lossy(), *folder);
          // The read was bought to find this row; ask it the same questions the
          // name-matched files get answer. A packet's `sha=` is what identified it,
          // so `sha` cannot disagree here — but `phash=` and where the file says it
          // came from are still open claims, and this is the file a file manager
          // renamed out from under its row.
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

/// The basename of a path, as the folders spell a name.
///
/// Lossy on purpose: a file manager can drop a name in here this build cannot decode,
/// and that photo is still one the folders hold — one to report, not one to walk past.
/// Decoding strictly made such a file neither standing nor unclaimed, which is to say
/// invisible.
fn basename(path: &Path) -> Option<String> {
  path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Which of a file's claims about its source the row does not agree with.
///
/// A disagreement needs two claims, so a field present on one side only is never
/// one: an undersized photo carries no `phash` on either side, a file written in
/// `none` mode says nothing about where it came from, and a row whose `format` this
/// build cannot read has a packet full of hashes and no hashes on the row to compare
/// them with. Reading an absent column as a contradiction is how a sweep ends up
/// reporting ten thousand keepers as swapped out from under their rows, which is the
/// one finding this command must never manufacture: it is what teaches an operator to
/// ignore the report.
///
/// The answer is a list of column names and not a type, because nothing routes on it:
/// it is printed, and it is the same spelling `exiftool -UserComment` and `sqlite3`
/// show the operator, which is where they go next.
///
/// The source claim is made only about a file that makes one: a packet in the `none`
/// form says nothing about where its photo came from, so there is nothing here to
/// disagree with, and reading an absent identity as a contradiction would report every
/// photo in a published library as swapped.
fn disagrees(
  prov: &provenance::Provenance,
  row: &Record,
) -> Vec<&'static str> {
  let mut claims = Vec::new();
  // Both spellings come out of the same `hex` helper, so this is a string
  // comparison — between two claims, or nothing at all.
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
  // Which form a file is written in is told by the keys inside it and never by
  // config, so the row is rendered into *the file's* form rather than the file
  // being read as though it agreed with whatever `[output] identity` says today.
  // The one function that knows how that form is spelled is what renders it.
  //
  // A row keyed by a `provenance::pending` placeholder is exempt, and it is the same
  // exemption one level up: such a row is a keeper `rebuild` wrote for a file whose
  // packet names no source, and it says so in its own key. Rendering a placeholder
  // through `src=` would report every one of them as a swapped file, which is the
  // noise that teaches an operator to skip the report — and the placeholder is not
  // wrong, it is waiting for the run that meets the source by content hash.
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

/// A hex field in a packet against the one the row holds — `sha=` or `phash=`, both
/// lowercase out of the same `hex` helper. The tolerance is for the packet somebody
/// re-wrote with another tool.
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
  /// Rows written out of the `dup=` lines of other files: the photos with no JPEG of
  /// their own, remembered by the keeper that stands in for them.
  pub duplicates: usize,
  /// Rows *written* under a [`provenance`] placeholder because their files could not
  /// name a source: the `none` form, which says nothing about where a photo came from,
  /// so its rows are keyed by content hash until an ingest meets the sources again.
  ///
  /// This is a property of the form and not of what happens to be mounted — which is
  /// what step 6 changed. Before it, a `name` library's keys moved between a rebuild
  /// with the sources mounted and one without, and this count was how the report said
  /// which of the two had run. Now it says only how much of the library is keyed by
  /// content, and a `plain` library reports 0 whatever the machine has plugged in.
  ///
  /// How much, and not merely how many keepers: it is read back off the finished
  /// database, so the duplicate rows a keeper's list accounts for are in it too. A
  /// `--dry-run` reports 0 because it writes no rows at all, the same reason its
  /// duplicate count prints a dash rather than a number.
  pub unnamed: usize,
  /// Files whose packet agreed with the row claiming them.
  pub agreed: usize,
  /// Where the database this rebuild replaced was moved to. `None` for a report that
  /// wrote nothing.
  pub preserved: Option<PathBuf>,
  /// Whether this report describes a pass that wrote nothing, which is what decides
  /// whether the remedies say *run rebuild* or *run it again*.
  pub dry_run: bool,
}

impl Report {
  /// The line the command prints: one shape for one library, so two rebuilds can be
  /// diffed by eye and `0 unstamped` reads as a claim rather than a default.
  ///
  /// No failure count, because a rebuild cannot have one: the two folders are the
  /// only thing it reads, and a failure owns no file. What it says is what the library
  /// holds and what the read left the operator to fix.
  ///
  /// The one number a `--dry-run` cannot claim is the duplicate count: duplicates are
  /// rows, and a pass that writes no rows only ever sees them listed inside other
  /// files. It prints a dash rather than the zero that would read, by this line's own
  /// rule, as a measurement of an empty column.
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

  /// What this pass found and did not settle.
  ///
  /// A report that wrote nothing has settled nothing, so it is the whole list. A
  /// rebuild writes the rows the folders imply, which reaches every finding except the
  /// ones that need a hand: a file that disagrees about its own source, a file with no
  /// packet, a file that would not open. An orphan is settled by that write, which is
  /// what a lost manifest is — every file in the library is an orphan to a manifest
  /// that has never seen it, and a recovery that reported each one as a finding would
  /// print thirty thousand lines to say it had done its job.
  fn unsettled(&self) -> Vec<&Finding> {
    self
      .findings
      .iter()
      .filter(|f| self.dry_run || f.needs_a_hand())
      .collect()
  }

  /// Whether the library is now what the folders say. What `--dry-run` answers with an
  /// exit code, and what a rebuild answers with one too: a nightly run that fixed three
  /// moves and found one packet that contradicts its row is a run worth alerting on.
  pub fn is_settled(&self) -> bool {
    self.unsettled().is_empty()
  }

  /// The unsettled findings as lines, capped the way `stats` caps its failures: a
  /// `--dry-run` over a library whose manifest has just been lost has one finding per
  /// photo in it, and a list that hides the top of itself is a list nobody reads.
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

  /// What the pass could not do, printed apart from the line above because neither
  /// half is a failure and both are a to-do with a named remedy.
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
    // The remedies, spelled by what was found rather than by whoever is printing. A
    // write fixes what the *folders* disagree about and nothing the *files* do, so the
    // two halves name different commands and printing both for one finding would send
    // the operator to the wrong one. Note that the first is a `--dry-run` line in
    // practice: a rebuild has already applied everything it can reach, so the only
    // findings still in front of it are the second kind.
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
      // The vocabulary spelled by the type rather than here: this is the same list a
      // row is parsed against, and a remedy naming statuses this build does not have
      // would send a reader off to fix the wrong thing.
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

  /// The number that says the sweep read the library rather than skipping past it: 0
  /// agreed out of a 33000-photo folder is its own finding. Apart because it is not a
  /// finding — it is the evidence that the findings are complete.
  pub fn agreed_line(&self) -> Option<String> {
    (self.agreed > 0).then(|| {
      format!("{} files' provenance agrees with its row", self.agreed)
    })
  }
}

/// Rebuild the manifest from the files inside the two output folders, or report what
/// they say and write nothing.
///
/// `opts.at` re-roots the library at a folder holding `final/` and `exclude/` — a
/// restored backup, a drive mounted somewhere else — instead of the configured paths.
/// `opts.dry_run` is the old `check`: the same read, the same report, no database
/// written.
///
/// There are no other arguments, and that is the claim this command exists to make.
/// Step 6 deleted the one value a recovery needed handed to it, so a `rebuild` run
/// against a machine that has never seen this library, with the sources unmounted and
/// the manifest gone, does the whole job.
///
/// The two folders are the whole input. Nothing beside them is read — not the
/// sources, not a record file, not a second database — because nothing beside them is
/// left to read: every exclusion has a JPEG, every duplicate rides on its keeper's
/// list, and a failure wrote no file and so is not a decision a recovery could make —
/// the next ingest re-attempts it, which is the retry rather than a gap.
///
/// The old database is renamed aside rather than deleted, and only after the new one
/// has been written whole: this is the tool reached for when a manifest has gone wrong,
/// so the one failure it is not allowed to have is destroying the thing it is
/// rebuilding from.
///
/// The two `meta` values go with the old database, because a new one has no rows: the
/// criteria the library was last read under, and the prompt its captions were written
/// under. Neither is recovered, and neither wants to be. The next `ingest` finds no
/// criteria on record and takes the one path that cannot wrong a library — record the
/// current ones, move nothing — which is correct here rather than a gap, because a
/// rebuilt row's `decision` is what its folder said and a recovery has no business
/// second-guessing that. Captions come back out of the JPEGs, so a missing prompt is
/// read as "nothing on record to have moved" rather than as a reason to pay for thirty
/// thousand generations.
///
/// `writer` is `[describe].url`, and it is only reached with `[occasions].name` on: a
/// rebuilt library names its own occasions out of the categories and captions that came
/// back with the rows, which is what makes a lost database cost a read pass rather than
/// two things. `None` is normal — the key is off by default — and a write with the key
/// on and no writer is refused below rather than left as a silently unnamed library.
pub fn run(
  cfg: &Config,
  state_path: &Path,
  opts: Options<'_>,
  writer: Option<&dyn Writer>,
) -> Result<Report> {
  // Checked here as well as in `ingest`, because this is the other command that
  // *writes*, and the two read the same keys to mean the same things: `row` turns a
  // packet's probabilities into a `decision` through `[model]`, `floor_note` re-says
  // the size rule through `[output]`, and the refresh at the end regroups occasions
  // through `[occasions]`. A recovery is the last place to discover a typo, because
  // its output is the library the next run trusts: an out-of-range `review_lo` makes
  // every rebuilt exclusion come back `decision = keep`, which is the one state the
  // reclassification guard protects, so a bad number stops being visible and starts
  // being load-bearing. `occasions --refresh` has refused these numbers for the same
  // reason since it was a listing; a rebuild that names occasions can spend a
  // generation per photo on one, so the same refusal belongs here.
  //
  // Before the folders are resolved and before any packet is read: this command is
  // reached for when something has already gone wrong, and the last thing it should
  // do is discover a config problem four hundred occasions into naming.
  cfg.validate()?;
  // Refused before a packet is read, because this command is what an operator runs
  // when something has already gone wrong, and a recovery that got three quarters of
  // the way through a library before discovering it had nobody to ask for the labels
  // would be a recovery they have to trust twice.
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
  // A database that is not there is not a thing to disagree with: this is the library
  // being written for the first time. And `Manifest::open` *creates* one, so a pass
  // that only reports must not open it — a `--dry-run` that left a database behind on
  // the way out is a report that changed the library it was reporting on.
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
      // The counts of what the folders hold, which is what a rebuild would have
      // written: the fresh manifest is a pure function of the two folders, and this
      // pass has already read them. `duplicates` is the one number that is a write's
      // own, and a dry run says so rather than printing a zero.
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

  let mut report = Report::default();
  // Every source this rebuild has written a row for, which is also the answer to
  // "did a JPEG already speak for this photo" — the check that keeps a keeper's own
  // file and a `dup=` line naming the same source from writing two rows.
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
    // Counted *after* the insert, as `duplicates` is below: the report prints what
    // the rebuilt library carries, not what the files were handed. A photo refused a
    // row is reported where it was refused, and the keepers and excluded counts
    // follow this rule by being taken off the folder a written row came from.
    let record = row(found, &src, cfg);
    // Counted off the folder rather than the status it was turned into: the two
    // are the same fact, and the two folders are the whole list, so there is no
    // leftover case to guess an answer for.
    match found.folder {
      Folder::Final => report.keepers += 1,
      Folder::Exclude => report.excluded += 1,
    }
    write_row(&manifest, &record)?;
    report.duplicates +=
      stamp_duplicates(&manifest, found.prov, &src, &mut written)?;
  }

  // Read back off the database rather than added up as the two writers went: a
  // placeholder key is a fact about a *row*, and both of them make rows — the
  // keeper loop and the duplicate pass — so counting it in either one is a count of
  // part of the library. This is also why a `--dry-run` reports 0 for it, as it does
  // for `duplicates`: it writes no rows, so no row is waiting on anything.
  report.unnamed = manifest.pending_sources()?;

  // Occasions are derived from `taken_at`, which every stamped file carries, so a
  // rebuilt library groups itself without waiting for some later ingest to notice.
  occasion::refresh(&manifest, &cfg.occasions)?;
  // …and names itself, from the categories and captions that came back with the rows.
  // This is the half that makes a lost database cost a read pass rather than a loss:
  // the labels used to be the one thing in the manifest nothing could recompute, and
  // they are now derived out of the same JPEGs the rows were written from, so a
  // recovery ends with a library that reads like the one that went away.
  //
  // Before the database is swapped in, so the names are part of what a rebuild
  // writes rather than a second pass somebody owes it — and a rebuild that could not
  // reach the model fails here, with the old manifest still in place, rather than
  // leaving the new one unnamed and nobody the wiser.
  if cfg.occasions.name {
    let pass = occasion::name(
      &manifest,
      // Checked at the top of this function: a write that means to name has a writer.
      writer.expect("checked above"),
      cfg.model.category_min,
    )?;
    if !pass.is_quiet() {
      println!("{}", pass.line());
    }
  }
  drop(manifest);

  // The findings the write settled, and the ones it did not: a fresh manifest is
  // written from the files, so a row that disagreed with its folder is now a row that
  // does not — but a packet that contradicts itself, or a file that would not open, is
  // still standing there with the same story.
  report.findings = recon.findings;
  report.agreed = recon.agreed;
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

/// The row one stamped JPEG describes.
///
/// The folder is the record: `final/` holds photos still in the library,
/// `exclude/` holds photos out of it. That mapping is the one [`Folder::decision`]
/// gives a folder sweep, so a rebuild and a run cannot disagree about what a folder
/// means — and neither can the folder and the packet, because the answers inside the
/// file never overrule the folder a person has just rearranged.
///
/// What is *not* a parameter anywhere, in either reader: deriving the decision from
/// the answers instead of from the folder. That is not a cosmetic difference — it
/// rewrites every hand overrule in a library back into the model's own opinion: a
/// receipt somebody rescued into `final/` comes back as a keeper the model wanted
/// excluded, which is (i) exactly the disagreement the reclassification pass is built
/// to tell apart — see [`crate::pipeline`], whose guard reads the folder against the
/// criteria recorded when it was filled, (ii) the difference between `exclude(blur)`
/// and `keep` in the row's `decision` column, and (iii) a keeper that drops out of the
/// caption queue, whose `alt` is then sitting on a row nothing describes any more. A
/// recovery is not allowed to edit the decisions it was sent to preserve.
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
  // A rule's text belongs in `error` exactly when nothing else on the row explains
  // it. Writing a reason beside a `decision` the column is already going to spell
  // would be the same sentence twice, and the second copy is the one a later reader
  // would start distrusting.
  let explained = decision.is_some();
  Record {
    src_path: src.to_string(),
    // From the packet, not from the JPEG: the row's cache key is about the *source*,
    // and these are the two numbers v3 step 1 wrote into the file so that a rebuild —
    // which reads no source tree at all — would still produce rows the next run
    // agrees with. Zero would make every file in the library look changed, and re-pay
    // a hashing pass for the privilege.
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
/// **An exact copy is the one thing `none` cannot read back, and that is the mode's
/// cost rather than a bug here.** A duplicate's name in that form is its content hash,
/// which for an exact copy *is* the keeper's hash — that is what "exact" means — so the
/// name and the keeper collide on one placeholder key and the copy gets no row. Nothing
/// is invented to break the tie, because two photos that differ only in where they came
/// from cannot be told apart by a library that refused to record where they came from.
/// The collision is quiet: this is the ordinary "already a row" branch, not the
/// two-keepers warning, which is about one photo claiming a row twice and would print a
/// line for every copy in a published library if it fired here.
///
/// A *near* copy is not caught by this and does come back. Its own hash is its own, and
/// its `d=<hamming>` is written ahead of the identity in every form, so a `none` keeper
/// still names it well enough to key a row by content. So a `none` rebuild loses the
/// exact half of a library's duplicates and keeps the near half — which is worth stating
/// precisely because the count is the mode's advertised price, and `0` would be a
/// cheaper story than the true one. The next ingest re-meets what was lost and re-files
/// it by hash, which is the cheap half of the work.
fn stamp_duplicates(
  manifest: &Manifest,
  prov: &provenance::Provenance,
  keeper: &str,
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
    let Some(src) = named.identity.row_key(Some(&named.sha)) else {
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

/// The key the row for one packet is written under.
///
/// `row_key` is the resolution, and it lives with the identities it reads: a `plain`
/// packet's answer is the path in it, and a `none` packet's is a key that admits it
/// holds none. The only thing left to decide here is the last resort for the one
/// packet with neither a path nor a content hash: `#out=<file>`, the JPEG itself,
/// which at least keeps two such photos apart.
///
/// A key and nothing else — not a key plus a flag saying whether the key resolved.
/// "Is this row waiting for a source" is one `starts_with` on the answer
/// ([`provenance::is_pending`]), and the report asks it of the finished database at
/// once rather than collecting it from the two passes that write rows.
fn source_of(prov: &provenance::Provenance, out: &Path) -> String {
  prov
    .identity
    .row_key(prov.sha256.as_deref())
    .unwrap_or_else(|| {
      // A file that names no path and no content hash: the last thing that can make
      // a row unique is the JPEG it came from.
      let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
      provenance::pending_out(&name)
    })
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

  /// `[occasions].name` on means a rebuild names the occasions it writes, so it needs
  /// somebody to ask. Refused at the top, before a packet is read: this is the
  /// command an operator reaches for when something has already gone wrong, and a  /// recovery that got four hundred occasions into a new database before discovering it
  /// had nobody to ask is one they would have to trust twice.
  ///
  /// A `--dry-run` with the same config is not refused: it writes no rows, so it has
  /// no occasions to name and nothing to require.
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
