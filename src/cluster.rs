//! Record duplicate source names in the keeper's JPEG.
//!
//! See [the cluster notes](../docs/internals.md#cluster) for the cache and write rules.

use crate::dirs::Folder;
use crate::manifest::{ClusterRow, Manifest, Status};
use crate::pipeline::output_stands;
use crate::provenance::{self, Identity, IdentityForm, Reading};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Maximum duplicate names stored in one keeper.
pub const MAX_NAMES: usize = 16;

/// Byte budget for duplicate names, including UTF-16 expansion.
const MAX_BYTES: usize = provenance::MAX_PAYLOAD / 4;

/// The payload key names are written under, counted when budgeting the block.
const KEY: &str = "dup";

/// Marker for names omitted by the caps.
fn more(count: usize) -> String {
  format!("+{count} more")
}

/// Results of one cluster pass.
#[derive(Debug, Default)]
pub struct Pass {
  /// Keepers whose packet changed.
  pub stamped: usize,
  /// Keepers whose packet already named this cluster.
  pub unchanged: usize,
  /// Clusters with no live keeper.
  pub orphaned: usize,
  /// Clusters truncated by a cap.
  pub truncated: usize,
  /// Sources without a usable identity.
  pub unnamed: usize,
  /// Keepers left alone because their bytes could not be read or written.
  pub left_alone: usize,
}

impl Pass {
  /// Whether the pass has nothing to report.
  pub fn is_quiet(&self) -> bool {
    self.stamped == 0
      && self.orphaned == 0
      && self.unnamed == 0
      && self.left_alone == 0
  }

  /// Format the cluster pass summary.
  pub fn line(&self) -> String {
    let mut parts = Vec::new();
    if self.stamped > 0 {
      parts.push(format!("{} keepers stamped", self.stamped));
    }
    if self.unchanged > 0 {
      parts.push(format!("{} already current", self.unchanged));
    }
    if self.truncated > 0 {
      parts.push(format!("{} carry a `+N more`", self.truncated));
    }
    if self.unnamed > 0 {
      parts
        .push(format!("{} sources could not be named", self.unnamed));
    }
    if self.orphaned > 0 {
      parts.push(format!(
        "{} clusters have no live keeper",
        self.orphaned
      ));
    }
    if self.left_alone > 0 {
      parts.push(format!("{} keepers left alone", self.left_alone));
    }
    format!("clusters: {}", parts.join(" · "))
  }
}

/// Refresh duplicate names in keeper JPEGs.
///
/// Existing packets keep their identity form; new packets use `configured`.
pub fn refresh(
  manifest: &Manifest,
  configured: IdentityForm,
) -> Result<Pass> {
  let rows = manifest.cluster_rows()?;
  let by_path: HashMap<&str, &ClusterRow> = rows
    .iter()
    .map(|row| (row.src_path.as_str(), row))
    .collect();

  // Group duplicates by their live keeper in deterministic order.
  let mut clusters: BTreeMap<&str, Vec<&ClusterRow>> =
    BTreeMap::new();
  let mut known: HashMap<&str, Dest> = HashMap::new();
  // Deduplicate dead ends so one finding is reported per chain, not per source.
  let mut dead_ends: HashSet<&str> = HashSet::new();
  for row in rows.iter().filter(|row| is_duplicate(row.status)) {
    match dest_of(&row.src_path, &by_path, &mut known) {
      Dest::Keeper(keeper) => {
        clusters.entry(keeper).or_default().push(row)
      }
      Dest::DeadEnd(stopped_at) => {
        dead_ends.insert(stopped_at);
      }
    }
  }

  let mut pass = Pass {
    orphaned: dead_ends.len(),
    ..Default::default()
  };
  for (keeper, members) in clusters {
    let Some(out) = by_path[keeper].out_path.as_deref() else {
      // A chain without a live keeper is left alone, not written blindly.
      pass.left_alone += 1;
      continue;
    };
    let path = Path::new(out);
    // Compare packet headers without decoding pixels.
    let (form, already, seed) =
      match provenance::read_provenance(path) {
        Reading::Unreadable(why) => {
          eprintln!(
            "could not read the provenance in {out}: {why:#}; \
             its cluster is left exactly where it is"
          );
          pass.left_alone += 1;
          continue;
        }
        Reading::Provenanced(prov) => (
          // Preserve the packet's identity form.
          prov.identity.form().unwrap_or(IdentityForm::None),
          prov.dup.clone(),
          None,
        ),
        // Seed identity when an older output has no packet.
        Reading::Absent => (
          configured,
          Vec::new(),
          Some(Seed {
            sha: by_path[keeper].sha256.clone(),
            identity: configured.identity(Path::new(keeper)),
          }),
        ),
      };
    let names = names_for(&members, form);
    pass.truncated += usize::from(names.truncated > 0);
    pass.unnamed += names.unnamed;
    if names.lines == already {
      pass.unchanged += 1;
      continue;
    }
    let Some(bytes) = write(path, names.lines, seed) else {
      pass.left_alone += 1;
      continue;
    };
    // Keep the manifest's recorded output size in sync.
    if let Err(error) = manifest.set_out_bytes(keeper, bytes) {
      eprintln!(
        "wrote the cluster into {out} but could not record its size \
         against {keeper}: {error:#}"
      );
    }
    pass.stamped += 1;
  }
  Ok(pass)
}

/// What a packet that does not exist yet needs beyond the cluster.
///
/// A keeper whose file carries no packet gets one holding the names — degraded
/// rather than false, which is the bargain the caption pass strikes too. But a
/// packet that says nothing about its *own* source cannot answer the question the
/// next pass asks of it (`Identity::form`), and that pass would read it as the
/// `none` form and rewrite the list down to shas: one write for nothing, and the
/// paths quietly gone. So the two fields that answer it go in with the names, out
/// of the row that is standing right there.
///
/// This is not config reaching into an old file. A file with no packet has no
/// opinion about which form it is in, and `[output] identity` is what decides a
/// file's form when the file has none — the rule v3 step 2 already runs on.
struct Seed {
  sha: Option<String>,
  identity: Identity,
}

/// Whether a status is one that produced no file of its own.
///
/// The two duplicate statuses and nothing else, which is the whole answer for
/// `near = "keep"`: a near-duplicate kept under that policy is a placed row that
/// happens to have a `near_of`, so it names itself and is listed nowhere. Naming it
/// on two files would create two claims about who owns it.
fn is_duplicate(status: Status) -> bool {
  matches!(status, Status::DupExact | Status::DupNear)
}

/// Where a duplicate's chain leads.
#[derive(Clone, Copy)]
enum Dest<'a> {
  /// The row holding the JPEG that stands in for this source.
  Keeper(&'a str),
  /// The row the chain stopped at, with no file to write a name into: it is `gone`,
  /// or `error`, or a row the manifest does not have, or the links close a ring.
  /// Named rather than counted so that one retired keeper is one finding.
  DeadEnd(&'a str),
}

/// The row that owns a duplicate's bytes.
///
/// `near_of` is not it. That column records what owned the sha, or the nearest
/// perceptual hash, *at the moment the duplicate was filed* — and that row has since
/// been excluded by the model, dragged into `exclude/` by a hand, moved to `error`,
/// or retired by `mark_gone`. Duplicate rows are terminal in `needs_processing`, so
/// nothing re-points them and the manifest goes on saying a photo is somebody's
/// duplicate long after that somebody stopped having a file.
///
/// So a keeper is asked of the disk rather than of a column: a row that names a
/// folder — `placed` or `excluded` — and has that folder's file actually there,
/// with bytes in it. Using [`Folder::of_status`] rather than a `matches!` of its
/// own is the point: "owns a folder" and "can stand behind a list of names" are
/// the same question, and a third spelling of it is a third answer waiting to
/// disagree.
fn is_keeper(row: Option<&ClusterRow>) -> bool {
  let Some(row) = row else { return false };
  let chosen = Folder::of_status(row.status).is_some();
  chosen
    && row
      .out_path
      .as_deref()
      .is_some_and(|out| output_stands(Path::new(out)))
}

/// Follow one duplicate's `near_of` links to the keeper that holds its bytes.
///
/// The chains are real and they are long. The sha index is repointed at a duplicate
/// on the way to filing it, so a third copy of one burst frame is filed as a
/// duplicate of the *second* one, whose row never had a file — copy *n* sits *n*
/// links deep. Every answer worked out is therefore kept, which turns a pass over a
/// library from quadratic in the length of a burst into one that visits each row
/// once.
///
/// A ring is possible too: a photo reprocessed after a copy of itself was filed takes
/// the index's current entry as its `near_of`, and that entry is the copy pointing
/// back at it. Noticed rather than followed, and it reaches no keeper.
fn dest_of<'a>(
  start: &'a str,
  by_path: &HashMap<&'a str, &'a ClusterRow>,
  known: &mut HashMap<&'a str, Dest<'a>>,
) -> Dest<'a> {
  let mut walked: Vec<&'a str> = Vec::new();
  let mut cur = start;
  let found = loop {
    if let Some(hit) = known.get(cur) {
      break *hit;
    }
    if walked.contains(&cur) {
      break Dest::DeadEnd(cur);
    }
    let Some(next) = by_path
      .get(cur)
      .copied()
      .and_then(|row| row.near_of.as_deref())
    else {
      // Either a row the manifest does not have — a source renamed out from under
      // the index — or the end of the line, and the row before it was not a keeper.
      break Dest::DeadEnd(cur);
    };
    if is_keeper(by_path.get(next).copied()) {
      break Dest::Keeper(next);
    }
    walked.push(cur);
    cur = next;
  };
  for link in walked {
    known.insert(link, found);
  }
  known.insert(start, found);
  found
}

/// What a cluster's names came to: the lines to write, and what it cost to get them.
struct Names {
  lines: Vec<String>,
  /// Names given up to the caps, which is what `+N more` counts.
  truncated: usize,
  /// Sources with no name to give at all.
  unnamed: usize,
}

/// The names one keeper carries: rendered, sorted, capped, and stripped of the ones
/// no line can carry.
///
/// `form` is the form the *keeper* is written in rather than `[output] identity`, so
/// one file never carries two spellings of where things came from. A packet that
/// says `src=` about itself and nothing about its duplicates is a packet that
/// disagrees with itself, and a read that compares the one against a cluster written
/// in the other is a finding nobody can act on.
fn names_for(members: &[&ClusterRow], form: IdentityForm) -> Names {
  let mut lines: Vec<String> = Vec::with_capacity(members.len());
  let mut unnamed = 0;
  for member in members {
    match name(form, member) {
      Some(line) => lines.push(line),
      None => unnamed += 1,
    }
  }
  // Sorted, so one cluster reads the same out of two files that hold it and the
  // byte-compare that saves the write has something stable to compare against.
  // `dedup` because copies of one photo share a content hash, and under `none` that
  // is the only thing a name says: two identical lines about one photo would be a
  // list that reads longer than the cluster is.
  lines.sort();
  lines.dedup();

  let mut kept: Vec<String> =
    Vec::with_capacity(MAX_NAMES.min(lines.len()));
  let mut bytes = 0;
  let mut truncated = 0;
  for line in lines {
    // `dup=` in front and a newline after: a name is budgeted at the size it will be
    // written, not the size it was built.
    let cost = line.len() + KEY.len() + 2;
    if kept.len() >= MAX_NAMES || bytes + cost > MAX_BYTES {
      truncated += 1;
      continue;
    }
    bytes += cost;
    kept.push(line);
  }
  if truncated > 0 {
    kept.push(more(truncated));
  }
  Names {
    lines: kept,
    truncated,
    unnamed,
  }
}

/// Encode content hash, optional near distance, then source identity.
///
/// Identity is last because plain paths may contain `;` and `=`; content-only identity
/// may be empty. Missing hashes and newline-containing paths return `None`.
fn name(form: IdentityForm, member: &ClusterRow) -> Option<String> {
  let mut line = member.sha256.clone()?;
  if let Some(dist) = member.near_dist {
    field(&mut line, "d", &dist.to_string());
  }
  // One spelling for one source, everywhere this tool writes text about it — the
  // same one [`parse_name`] reads back, so a `dup=` line has one writer to be the
  // inverse of rather than two.
  let identity = form.identity(Path::new(&member.src_path)).record();
  if !identity.is_empty() {
    line.push(';');
    line.push_str(&identity);
  }
  (!line.contains('\n')).then_some(line)
}

/// One source as its keeper named it, read back out of a `dup=` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
  /// What still matches the photo after it has been renamed, moved, or copied
  /// without its timestamps — the reason it leads every name.
  pub sha: String,
  /// `d=<hamming>`, set for a near-duplicate and `None` for an exact one: the same
  /// pair of meanings one column carries in the manifest.
  pub dist: Option<i64>,
  /// Where it came from, in whichever form the keeper was written in.
  pub identity: Identity,
}

/// Parse a duplicate name back into its hash, distance, and identity.
///
/// Reject truncated markers and values without a full sha; source identity is parsed
/// from the final `;src=` so plain paths may contain `;` and `=`.
pub fn parse_name(line: &str) -> Option<Named> {
  let sha = line.split(';').next()?;
  if !is_sha(sha) {
    return None;
  }
  // Split at `;src=` so plain paths may contain both delimiters.
  let (between, identity) = match line.find(";src=") {
    Some(at) => (&line[sha.len()..at], &line[at + 1..]),
    // The `none` form: a sha is the whole handle, so there is nothing after it.
    None => (&line[sha.len()..], ""),
  };
  let dist = between
    .split(';')
    .filter_map(|field| field.split_once('='))
    .find(|(key, _)| *key == "d")
    .and_then(|(_, value)| value.parse::<i64>().ok());
  Some(Named {
    sha: sha.to_string(),
    dist,
    identity: provenance::parse_identity(identity),
  })
}

/// Whether a field is what [`name`] always puts first: a sha256, lowercase, in full.
fn is_sha(field: &str) -> bool {
  field.len() == 64 && field.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Append `;key=value` to a name in progress.
fn field(line: &mut String, key: &str, value: &str) {
  line.push(';');
  line.push_str(key);
  line.push('=');
  line.push_str(value);
}

/// Restamp a keeper with its duplicate list and return the new size.
///
/// Read, splice, and write failures are reported and skipped without stopping other clusters.
fn write(
  path: &Path,
  lines: Vec<String>,
  seed: Option<Seed>,
) -> Option<i64> {
  let out = path.display();
  let jpeg = match std::fs::read(path) {
    Ok(jpeg) => jpeg,
    Err(error) => {
      eprintln!("could not read {out} to restamp it: {error}");
      return None;
    }
  };
  let stamp = |prov: &mut provenance::Provenance| {
    if let Some(Seed { sha, identity }) = seed {
      prov.sha256 = sha;
      prov.identity = identity;
    }
    prov.dup = lines;
  };
  let (stamped, rest) = match provenance::restamp(&jpeg, stamp) {
    Ok(stamped) => stamped,
    Err(error) => {
      eprintln!("could not build the cluster for {out}: {error:#}");
      return None;
    }
  };
  if !rest.merged {
    eprintln!(
      "no provenance in {out}: wrote the cluster and this row's \
       own source into a new packet, which a re-encode fills the \
       rest of in"
    );
  }
  if !rest.dropped.is_empty() {
    eprintln!(
      "the cluster for {out} left out {}; the file will not \
       match the manifest until it fits",
      provenance::omitted(&rest.dropped)
    );
  }
  let bytes = stamped.len() as i64;
  if let Err(error) = provenance::write_stamped(path, &stamped) {
    eprintln!("could not write the cluster into {out}: {error:#}");
    return None;
  }
  Some(bytes)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::manifest::{Record, Status};
  use sha2::{Digest, Sha256};
  use std::path::PathBuf;
  use std::sync::atomic::{AtomicUsize, Ordering};

  /// One temp dir per call, so no two tests share a tree.
  static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

  /// A folder that is gone when the test is. Unique per call rather than per name:
  /// tests run in parallel, and two asking for the same tag would share a tree the
  /// first one to finish deletes out from under the other.
  struct TempDir(PathBuf);

  impl TempDir {
    fn new(tag: &str) -> Self {
      let path = std::env::temp_dir().join(format!(
        "pc-cluster-{}-{}-{tag}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::SeqCst)
      ));
      let _ = std::fs::remove_dir_all(&path);
      std::fs::create_dir_all(&path).unwrap();
      Self(path)
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  /// A library under test: an in-memory manifest and one folder of JPEGs. The
  /// folder has to survive the test body because `is_keeper` asks the disk, and a
  /// keeper that is not there is an orphan rather than a keeper.
  struct Lib {
    manifest: Manifest,
    out: PathBuf,
    _dir: TempDir,
  }

  impl Lib {
    fn new(tag: &str) -> Self {
      let manifest = Manifest::open(Path::new(":memory:")).unwrap();
      let dir = TempDir::new(tag);
      Self {
        manifest,
        out: dir.0.clone(),
        _dir: dir,
      }
    }

    /// A keeper's JPEG on disk, stamped the way an ingest stamps one so the packet
    /// the pass merges into is the kind it meets in `final/`.
    fn keeper(&self, src: &str, file: &str) -> PathBuf {
      self.stamped(src, file, |prov| {
        prov.phash = Some("a1b2c3d4e5f60718".into());
        prov.taken = Some("20240714-143022".into());
        prov.identity = IdentityForm::Plain.identity(Path::new(src));
      })
    }

    /// A keeper with only what the closure puts in it, which is how the `plain` and
    /// `none` files get written without a fourth copy of the body above.
    fn stamped(
      &self,
      src: &str,
      file: &str,
      edit: impl FnOnce(&mut provenance::Provenance),
    ) -> PathBuf {
      let path = self.out.join(file);
      let mut prov = provenance::Provenance {
        sha256: Some(sha_of(src)),
        ..Default::default()
      };
      edit(&mut prov);
      let jpeg = provenance::splice_app1(
        &provenance::fake_jpeg(),
        &prov.to_exif().unwrap().tiff,
      )
      .unwrap();
      std::fs::write(&path, &jpeg).unwrap();
      path
    }

    fn row(&self, r: Record) {
      self.manifest.upsert(&r).unwrap();
    }

    fn dup(
      &self,
      src: &str,
      of: &str,
      status: Status,
      dist: Option<i64>,
    ) {
      self.row(Record {
        src_path: src.into(),
        sha256: Some(sha_of(src)),
        status,
        near_of: Some(of.into()),
        near_dist: dist,
        ..Default::default()
      });
    }

    /// What the keeper on disk says about the sources folded into it.
    fn names(&self, file: &str) -> Vec<String> {
      let jpeg = std::fs::read(self.out.join(file)).unwrap();
      provenance::from_exif(&jpeg).unwrap().expect("a packet").dup
    }

    fn run(&self) -> Pass {
      refresh(&self.manifest, IdentityForm::Plain).unwrap()
    }
  }

  /// The sha a row would carry for a source, so a name is compared against
  /// something a real ingest could have written — and one that differs between two
  /// paths of the same length, which is what makes a burst look like a burst.
  fn sha_of(src: &str) -> String {
    provenance::hex(&Sha256::digest(src))
  }

  fn placed(src: &str, out: &str) -> Record {
    Record {
      src_path: src.into(),
      status: Status::Placed,
      sha256: Some(sha_of(src)),
      out_path: Some(out.into()),
      ..Default::default()
    }
  }

  /// A row whose status has since moved, with everything else left alone.
  fn restatus(m: &Manifest, src: &str, status: Status) {
    let mut row = m.get(src).unwrap().unwrap();
    row.status = status;
    m.upsert(&row).unwrap();
  }

  /// The point of the step: four sources, one JPEG. The keeper names the three that
  /// have no file of their own.
  #[test]
  fn a_burst_names_its_keeper() {
    let lib = Lib::new("burst");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    for copy in ["b", "c", "d"] {
      let src = format!("/l/{copy}.jpg");
      lib.dup(&src, "/l/a.jpg", Status::DupExact, None);
    }

    let pass = lib.run();
    assert_eq!((pass.stamped, pass.orphaned), (1, 0));

    let names = lib.names("a.jpg");
    assert_eq!(names.len(), 3, "three sources folded into one photo");
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "sorted, so two files agree");
    for copy in ["b", "c", "d"] {
      let src = format!("/l/{copy}.jpg");
      let line = names
        .iter()
        .find(|n| n.ends_with(&format!(";src={src}")))
        .unwrap_or_else(|| panic!("{src} is not named: {names:?}"));
      assert!(
        line.starts_with(&sha_of(&src)),
        "the sha leads, because it is what matches: {line}"
      );
      assert!(
        !line.contains(";d="),
        "an exact duplicate says nothing about distance: {line}"
      );
    }
  }

  /// The chain rule earning its keep: the sha index is repointed at a duplicate on
  /// the way to filing it, so C is filed as a duplicate of B, whose row never had a
  /// file. Both names still belong on A.
  #[test]
  fn a_chain_of_copies_names_them_all_on_the_first_keeper() {
    let lib = Lib::new("chain");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupExact, None);
    lib.dup("/l/c.jpg", "/l/b.jpg", Status::DupExact, None);
    lib.dup("/l/d.jpg", "/l/c.jpg", Status::DupExact, None);

    lib.run();

    let names = lib.names("a.jpg");
    assert_eq!(names.len(), 3, "A holds the file for three copies");
    for copy in ["b", "c", "d"] {
      assert!(
        names
          .iter()
          .any(|n| n.ends_with(&format!(";src=/l/{copy}.jpg"))),
        "{copy} is not named: {names:?}"
      );
    }
  }

  /// A cluster whose chain ends with no live keeper writes nothing and says so,
  /// rather than guessing which file should carry the list.
  #[test]
  fn a_cluster_with_no_live_keeper_writes_nothing() {
    let lib = Lib::new("orphan");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupExact, None);
    // The source walked off the library: `mark_gone` retires the row, the JPEG stays
    // on disk, and nothing re-points the duplicate at anything else.
    restatus(&lib.manifest, "/l/a.jpg", Status::Gone);

    let pass = lib.run();
    assert_eq!((pass.stamped, pass.orphaned), (0, 1));
    assert!(lib.names("a.jpg").is_empty(), "nothing was written");

    // Three duplicates of that one retired keeper is still one finding, because
    // three hundred would be a report nobody reads.
    lib.dup("/l/c.jpg", "/l/b.jpg", Status::DupExact, None);
    assert_eq!(
      lib.run().orphaned,
      1,
      "one dead end however many leads reach it"
    );
  }

  /// The claim that makes this pass safe to run every single time: a run that
  /// learned nothing touches nothing.
  #[test]
  fn the_second_run_writes_nothing() {
    let lib = Lib::new("twice");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupExact, None);

    lib.run();
    let first = std::fs::read(&keeper).unwrap();

    let pass = lib.run();
    assert_eq!((pass.stamped, pass.unchanged), (0, 1));
    assert_eq!(
      std::fs::read(&keeper).unwrap(),
      first,
      "byte for byte"
    );
  }

  /// A name has to come back out exactly as it went in, or the pass rewrites the
  /// keeper on every run forever. This is the codec's round trip, and it is the `;`
  /// in a basename and the `=` in one that a reader has to survive.
  #[test]
  fn an_awkward_basename_survives_the_round_trip() {
    let lib = Lib::new("awkward");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    lib.dup(
      "/l/one;two=three 4.jpg",
      "/l/a.jpg",
      Status::DupExact,
      None,
    );

    lib.run();
    let names = lib.names("a.jpg");
    assert_eq!(names.len(), 1);
    assert!(
      names[0].ends_with(";src=/l/one;two=three 4.jpg"),
      "{}",
      names[0]
    );

    assert_eq!(
      lib.run().stamped,
      0,
      "which is what the second run proves"
    );
  }

  /// Twenty sources, sixteen names and a line saying the rest exists. What
  /// truncation costs is one source that looks new, is read, and is caught by its
  /// perceptual hash — no encode, no model call, no file.
  #[test]
  fn twenty_sources_name_sixteen_and_report_four_more() {
    let lib = Lib::new("capped");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    for n in 0..20 {
      let src = format!("/l/{n:02}.jpg");
      lib.dup(&src, "/l/a.jpg", Status::DupExact, None);
    }

    let pass = lib.run();
    assert_eq!(pass.truncated, 1);

    let names = lib.names("a.jpg");
    assert_eq!(names.len(), MAX_NAMES + 1, "sixteen and the marker");
    assert_eq!(names.last().map(String::as_str), Some("+4 more"));
    assert!(
      names[..MAX_NAMES].iter().all(|n| !n.starts_with('+')),
      "the marker is not one of the names"
    );

    // And the truncation is the same one next time, so the same bytes, so no write.
    let pass = lib.run();
    assert_eq!((pass.stamped, pass.unchanged), (0, 1));
  }

  /// `near_dist` is the one thing an exact duplicate does not say and the thing a
  /// near-duplicate's entry exists to record.
  #[test]
  fn a_near_duplicate_says_how_far_off_it_was() {
    let lib = Lib::new("near");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupNear, Some(3));

    lib.run();
    let names = lib.names("a.jpg");
    assert_eq!(names.len(), 1);
    assert!(names[0].contains(";d=3;"), "{}", names[0]);
  }

  /// `near = "keep"` gives a near-duplicate a JPEG of its own, and naming it on two
  /// files would create two claims about who owns it. So it is not listed — and the
  /// copy filed under it belongs on *it*, because those are its bytes.
  #[test]
  fn a_kept_near_duplicate_is_not_listed_on_anybody() {
    let lib = Lib::new("kept-near");
    let a = lib.keeper("/l/a.jpg", "a.jpg");
    let b = lib.keeper("/l/b.jpg", "b.jpg");
    lib.row(placed("/l/a.jpg", &a.to_string_lossy()));
    lib.row(Record {
      near_of: Some("/l/a.jpg".into()),
      near_dist: Some(2),
      ..placed("/l/b.jpg", &b.to_string_lossy())
    });
    lib.dup("/l/c.jpg", "/l/b.jpg", Status::DupExact, None);

    lib.run();

    assert!(lib.names("a.jpg").is_empty(), "B has its own file");
    assert_eq!(lib.names("b.jpg").len(), 1, "and C has none");
  }

  /// A source path holding a newline cannot go into a line-oriented packet, and
  /// quietly truncating it would corrupt the record of a file already written. So it
  /// is left out, counted, and the keeper still gets its list.
  #[test]
  fn a_source_that_cannot_be_named_is_counted_not_invented() {
    let lib = Lib::new("newline");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    lib.dup(
      "/l/broken\nname.jpg",
      "/l/a.jpg",
      Status::DupExact,
      None,
    );
    lib.dup("/l/ok.jpg", "/l/a.jpg", Status::DupExact, None);

    let pass = lib.run();
    assert_eq!((pass.stamped, pass.unnamed), (1, 1));
    let names = lib.names("a.jpg");
    assert_eq!(names.len(), 1, "the nameable one is there");
    assert!(names[0].contains(";src=/l/ok.jpg"));

    // Counted every run, and still no second write: the list built is the list in
    // the file, because the unnameable one is left out before the compare.
    let pass = lib.run();
    assert_eq!(
      (pass.stamped, pass.unnamed, pass.unchanged),
      (0, 1, 1)
    );
  }

  /// A failure is not somebody standing behind a list of names: it owns no folder and
  /// wrote no file, so the cluster reports the pair as ownerless and writes nothing.
  #[test]
  fn an_error_row_holds_no_cluster() {
    let lib = Lib::new("errored");
    let kept = lib.keeper("/l/a.jpg", "e.jpg");
    lib.row(Record {
      status: Status::Error,
      ..placed("/l/a.jpg", &kept.to_string_lossy())
    });
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupExact, None);

    let pass = lib.run();
    assert_eq!((pass.stamped, pass.orphaned), (0, 1));
    assert!(lib.names("e.jpg").is_empty());
  }

  /// An exclusion still keeps its cluster: the JPEG is there, a live row stands
  /// behind it, and the list belongs in it whoever decided.
  #[test]
  fn an_excluded_keeper_still_carries_its_cluster() {
    let lib = Lib::new("excluded");
    let keeper = lib.keeper("/l/a.jpg", "x.jpg");
    lib.row(Record {
      status: Status::Excluded,
      ..placed("/l/a.jpg", &keeper.to_string_lossy())
    });
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupExact, None);

    assert_eq!(lib.run().stamped, 1);
    assert_eq!(lib.names("x.jpg").len(), 1);
  }

  /// A file with no packet gets one: degraded rather than false, the same bargain
  /// the caption pass strikes, and the reason `merged` is reported rather than
  /// assumed. What goes in *besides* the cluster is the point of this test. A packet
  /// that says nothing about its own source reads back as the `none` form, so a
  /// packet holding only names would be written in the configured form once and
  /// then rewritten down to shas by the very next pass.
  #[test]
  fn an_unstamped_keeper_gets_a_packet_that_answers_for_itself() {
    let lib = Lib::new("unstamped");
    let bare = lib.out.join("n.jpg");
    std::fs::write(&bare, provenance::fake_jpeg()).unwrap();
    lib.row(placed("/l/n.jpg", &bare.to_string_lossy()));
    lib.dup("/l/b.jpg", "/l/n.jpg", Status::DupExact, None);

    assert_eq!(lib.run().stamped, 1);
    let names = lib.names("n.jpg");
    assert_eq!(names.len(), 1);
    assert!(
      names[0].contains(";src=/l/b.jpg"),
      "the cluster is written in the configured form: {}",
      names[0]
    );

    // And the packet can answer the question the next pass asks of it.
    let bytes = std::fs::read(&bare).unwrap();
    let prov =
      provenance::from_exif(&bytes).unwrap().expect("a packet");
    assert_eq!(
      prov.sha256.as_deref(),
      Some(sha_of("/l/n.jpg").as_str()),
      "the keeper's own source, out of its own row"
    );
    assert_eq!(
      prov.identity,
      IdentityForm::Plain.identity(Path::new("/l/n.jpg"))
    );

    let pass = lib.run();
    assert_eq!(
      (pass.stamped, pass.unchanged),
      (0, 1),
      "which is what the second run is for"
    );
    assert_eq!(lib.names("n.jpg"), names);
  }

  /// The form a file already uses is the form its cluster is written in, so one
  /// packet never spells where things came from two ways at once.
  #[test]
  fn a_plain_keeper_names_its_duplicates_in_plain() {
    let lib = Lib::new("plain-form");
    let keeper = lib.stamped("/l/a.jpg", "a.jpg", |prov| {
      prov.identity = Identity::Plain("/l/a.jpg".into());
    });
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupExact, None);

    // Config says `plain` for new files; it decides what a *new* file says, never
    // what an old one is told.
    lib.run();
    assert_eq!(
      lib.names("a.jpg"),
      vec![format!("{};src=/l/b.jpg", sha_of("/l/b.jpg"))]
    );
  }

  /// The `none` form: nothing but the sha, which is the trade the mode is for —
  /// perfect for matching, useless for remembering. And a configured form that
  /// would write a path does not put one back into a file whose whole point is that
  /// it carries none.
  #[test]
  fn a_keeper_written_in_none_lists_nothing_but_shas() {
    let lib = Lib::new("none-form");
    let keeper = lib.stamped("/l/a.jpg", "a.jpg", |_| {});
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupExact, None);

    lib.run();
    assert_eq!(lib.names("a.jpg"), vec![sha_of("/l/b.jpg")]);
  }

  /// Two byte-identical rows for one set of bytes say the same thing twice under
  /// `none`, and a list that reads longer than the cluster is one nobody trusts.
  #[test]
  fn one_photo_is_one_name_however_many_rows_named_it() {
    let lib = Lib::new("dedup-names");
    let keeper = lib.stamped("/l/a.jpg", "a.jpg", |_| {});
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));
    for copy in ["b", "c"] {
      lib.row(Record {
        src_path: format!("/l/{copy}.jpg"),
        sha256: Some(sha_of("/l/shared.jpg")),
        status: Status::DupExact,
        near_of: Some("/l/a.jpg".into()),
        ..Default::default()
      });
    }

    lib.run();
    assert_eq!(
      lib.names("a.jpg").len(),
      1,
      "two rows, one photo, one name"
    );
  }

  /// A ring is possible — a photo reprocessed after a copy of itself was filed takes
  /// the index entry that points back at it — and it reaches no keeper rather than
  /// walking until the stack gives out.
  #[test]
  fn a_ring_is_a_dead_end_and_not_a_hang() {
    let lib = Lib::new("ring");
    lib.dup("/l/a.jpg", "/l/b.jpg", Status::DupExact, None);
    lib.dup("/l/b.jpg", "/l/a.jpg", Status::DupExact, None);

    let pass = lib.run();
    assert_eq!((pass.stamped, pass.orphaned), (0, 1));
  }

  /// A library with nothing folded into nothing says nothing at all.
  #[test]
  fn a_library_of_keepers_alone_is_quiet() {
    let lib = Lib::new("quiet");
    let keeper = lib.keeper("/l/a.jpg", "a.jpg");
    lib.row(placed("/l/a.jpg", &keeper.to_string_lossy()));

    let pass = lib.run();
    assert!(pass.is_quiet(), "{}", pass.line());
    assert_eq!((pass.stamped, pass.unchanged), (0, 0));
  }

  /// The line the operator reads: the zeros hidden, the findings not.
  #[test]
  fn the_pass_reports_only_what_happened() {
    assert!(Pass::default().is_quiet());
    let line = Pass {
      stamped: 12,
      unchanged: 3402,
      ..Default::default()
    }
    .line();
    assert!(line.contains("12 keepers stamped"), "{line}");
    assert!(line.contains("3402 already current"), "{line}");
    assert!(!line.contains("no live keeper"), "{line}");
    assert!(!line.contains("could not be named"), "{line}");

    let line = Pass {
      orphaned: 2,
      left_alone: 1,
      ..Default::default()
    }
    .line();
    assert!(
      line.contains("2 clusters have no live keeper"),
      "{line}"
    );
    assert!(line.contains("1 keepers left alone"), "{line}");
    assert!(!Pass {
      orphaned: 1,
      ..Default::default()
    }
    .is_quiet());
  }

  /// Every name the writer can make, the reader can read back — and the truncation
  /// marker is not one of them.
  ///
  /// Written against [`name`] rather than against literals on purpose: a round trip
  /// with a hand-typed string tests the test, and stays green the day the two drift.
  /// This is the reader `rebuild` uses to turn a keeper's list back into the rows of
  /// the photos that have no file of their own, so a drift here is a rebuilt library
  /// that has quietly lost its duplicates.
  #[test]
  fn every_name_the_writer_makes_the_reader_reads_back() {
    let source =
      "/photos/event-a/DSC 04=12.CR3";
    for form in [IdentityForm::Plain, IdentityForm::None] {
      let row = ClusterRow {
        src_path: source.into(),
        status: Status::DupExact,
        sha256: Some("a".repeat(64)),
        near_of: Some("/keeper.jpg".into()),
        near_dist: None,
        out_path: None,
      };
      let line =
        name(form, &row).expect("a sha makes a source nameable");
      let back =
        parse_name(&line).unwrap_or_else(|| panic!("{line}"));
      assert_eq!(back.sha, "a".repeat(64));
      assert_eq!(back.dist, None);
      assert_eq!(
        back.identity,
        form.identity(Path::new(source)),
        "{form:?}: {line}"
      );

      // A near-duplicate says how far off it was, and the reader says the same —
      // the only place that number survives outside the manifest.
      let near = ClusterRow {
        near_dist: Some(3),
        ..row
      };
      let line = name(form, &near).unwrap();
      assert_eq!(parse_name(&line).unwrap().dist, Some(3), "{line}");
    }

    // `+4 more` is a counted gap, not a source, and cannot be mistaken for one: a
    // name leads with sixty-four hex digits of content hash.
    for not_a_name in ["+4 more", "", &"a".repeat(63), "deadbeef"] {
      assert_eq!(
        parse_name(not_a_name),
        None,
        "{not_a_name} is not a source"
      );
    }
  }
}
