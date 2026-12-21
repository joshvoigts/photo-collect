//! Where the two folders are.
//!
//! `final/` and `exclude/` *are* the library: a photo's folder is the human's answer
//! about it. This module resolves `[paths]` to those folders, creates them, proves
//! they can be written, clears what a killed run left in them, says where a given
//! filename stands, and lists the JPEGs each one holds. It reads nothing about a
//! photo — [`crate::rebuild`] asks the folders what they say, which needs both halves
//! of [`Folder`]'s meaning and does it in one place now that only `rebuild` reports.
//!
//! **Two folders, because there are two answers and nothing in between.** A failure
//! is not one of them: it is not an answer about the photo, so it gets no folder —
//! the source is untouched, the reason is in the row, and the next run's read finds
//! no file for it and re-attempts, which is the retry for free.
//!
//! `thumbs/` is a third path this module resolves and is not a third folder in that
//! sense: it holds no answer about anything, so it is not in `Folder`, not in
//! `answers()`, and not in anything that reads the library — see [`Dirs::thumbs_dir`].
//!
//! **The tangle this module unties.** `pipeline::ingest` reconciles the folders
//! before it queues anything, and `rebuild` reads them back whole — which lived with
//! the ingest. The compiler is unbothered by two modules reaching into each other;
//! the thing that actually hurt was that *two places owned the library's layout*,
//! each canonicalizing `[paths]` its own way. Here one does, and `rebuild` never has
//! to agree with `pipeline` about where the photos are.

use crate::config::Config;
use crate::decide::Decision;
use crate::manifest::Status;
use crate::progress::Beat;
use anyhow::{Context, Result};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Where a photo's JPEG is. The folder a file is in *is* the human's answer about
/// it, so these two double as the whole set of gestures a person can make with a
/// file manager: in the library, or out.
///
/// What a folder is worth to a row has two halves, and both are methods here. The
/// `status` behind it is mechanical ([`Folder::status`]); the `decision` it turns
/// back into needs the photo's own history ([`Folder::decision`]).
///
/// There is no third folder, and a failure is the reason there is no third folder: a
/// photo that could not be asked about has no answer to file, so it has no place to
/// stand, and the run that finds its target missing asks again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
  Final,
  Exclude,
}

impl Folder {
  /// The row state this folder implies, with no second reading anywhere: with the
  /// queue gone, a photo still in the library is in `final/` and there is no other
  /// folder one can be standing in. The `decision` half is less mechanical, and is
  /// [`Folder::decision`].
  pub(crate) fn status(self) -> Status {
    match self {
      Folder::Final => Status::Placed,
      Folder::Exclude => Status::Excluded,
    }
  }

  /// What the folder a photo is standing in says its `decision` is, given what the
  /// last answer about the photo called it.
  ///
  /// `last` is whatever the caller has in place of a decision: a reconciliation reads
  /// the row's `decision` column. It is not what the folder says *now* — the folder
  /// is the record, and this is the rule that turns it back into a word for the
  /// database.
  ///
  /// There is one reading of it, which is what let the parameter that used to say
  /// *which reader* was asking go away. The queue was the only place the two parted:
  /// a `review` standing in `review/` meant "where the model left it" to a recovery
  /// and "a look that is owed" to the reader, and the bug that difference hid is on
  /// record in the retired plan — re-deriving a decision from a folder re-opened a
  /// photo that had never moved, and every ordinary run re-asked the whole pile.
  pub(crate) fn decision(self, last: Option<&str>) -> Option<String> {
    let word =
      |decision: Decision| Some(decision.as_str().to_string());
    match self {
      // In `final/` is somebody's yes, whatever the model said about it.
      Folder::Final => word(Decision::Keep),
      // Out of the library — and the last answer is kept verbatim here, because a
      // model's exclusion and a person's veto are one folder and two facts, and
      // `decision` is the only thing that tells them apart. It also means a hand
      // move never rewrites who decided: `decision` keeps saying `exclude` for the
      // model and `keep` for you.
      Folder::Exclude => last.map(str::to_string),
    }
  }

  /// The other direction: which folder a row's status says its file belongs in,
  /// for the statuses that name a folder at all.
  ///
  /// The one spelling of "this row is a folder's row" — the pair of statuses here
  /// is exactly what [`Folder::status`] produces and nothing else, and the test
  /// [`crate::dirs::tests`] holds that down. It answers two questions that have to
  /// agree by construction: whether a reconciliation may show a row to be wrong
  /// about its file, and where a JPEG goes when a run is re-rendering a decision
  /// rather than making one. A duplicate, a failure and a retired row have no
  /// folder, so they have no placement to be told about and no file to be missing.
  pub(crate) fn of_status(status: Status) -> Option<Folder> {
    match status {
      Status::Placed => Some(Folder::Final),
      Status::Excluded => Some(Folder::Exclude),
      _ => None,
    }
  }
}

/// The output folders, spelled the way rows record them.
///
/// Shared with [`crate::rebuild`], which reads the same two folders and needs the
/// same canonical spelling the rows use: two resolvers of `[paths]` would disagree
/// about where the library is, and a rebuild that reads a different folder than an
/// ingest writes is a rebuild that reports an empty library.
pub struct Dirs {
  pub final_dir: PathBuf,
  /// Where excluded photos live, whoever excluded them.
  pub exclude_dir: PathBuf,
}

/// The folder of small JPEGs that sits beside the keepers.
///
/// Spelled once, because two programs read it: this one writes the name, and
/// `photo-frame` serves a thumbnail at the photo's own path relative to the keepers,
/// so `<library>/thumbs/<keeper>.jpg` is the entire mapping between them — a rename
/// carries, a move carries, and no database is needed to find a small copy. The frame
/// answers that path only for a photo in its own scan of `final/`, so a tile beside an
/// exclusion is never sent to a client.
///
/// The frame no longer has to *recognise* this folder, which is worth writing down
/// because it once did, and badly: it walked whatever folder it was pointed at and
/// refused any directory called `thumbs` it met, because a small copy ends in `.jpg`
/// and that is the only test its walk applies. It is pointed at a library now and
/// walks `<library>/final` alone, so a cache beside the keepers is out of the way by
/// position — and both programs are aimed at that one library folder, here by
/// `[paths].library` and there by `PHOTO_LIBRARY`, which is the whole of how they
/// find each other's work. What they share is a layout and a name — the keeper's stem
/// with `.jpg` on the end, on both sides — and a frame aimed at a folder with no
/// `final/` under it fails at startup instead of quietly paging small copies past as
/// photographs. A keeper in a subfolder is never named here — `final/` is flat and the
/// fill pass does not recurse — so the frame alone handles one.
pub const THUMBS: &str = "thumbs";

/// The two answer folders by name, for a library that does not name them.
///
/// These are the same three words as [`THUMBS`], and together they are the
/// layout `photo-frame` derives from its `PHOTO_LIBRARY`: `<library>/final`,
/// `<library>/exclude`, `<library>/thumbs`. Two programs, one folder written
/// down, and no setting on either side that can point somewhere the other will
/// not look — which is the whole reason `[paths].library` exists. The frame
/// derives all three from the folder it is given; here a folder may still be
/// named (`final = "keepers"`), and only the prefix is shared.
const FINAL: &str = "final";
const EXCLUDE: &str = "exclude";

/// One folder under a prefix: the name config gives it where config gives one —
/// a whole path contributes only its last component, which is what lets a
/// library or an `--at` keep a folder someone renamed — and the default
/// otherwise. No filesystem, no canonicalizing; see [`Dirs::spelled`].
fn under(
  prefix: &Path,
  configured: Option<&Path>,
  default: &str,
) -> PathBuf {
  let name = configured
    .and_then(|p| p.file_name())
    .map(|n| n.to_string_lossy().into_owned())
    .unwrap_or_else(|| default.to_string());
  prefix.join(name)
}

impl Dirs {
  /// Resolve without creating, so a rebuild can run against a library whose
  /// folders are missing. A path that cannot be canonicalized is used as
  /// given; that only happens when it does not exist yet.
  pub fn resolve(cfg: &Config) -> Result<Self> {
    // Both spellings of a library come through one join. `[paths].library`
    // says the prefix and the two keys then contribute a name; without it each
    // key is a whole path, exactly as it always was. This adds what a run
    // needs on top of the join: the refusal to go anywhere without either, and
    // the canonical spelling the rows use.
    let (final_dir, exclude_dir) = Self::spelled(cfg);
    let final_dir = final_dir.context(
      "no final directory: set [paths].library, or [paths].final, or pass --final",
    )?;
    let exclude_dir = exclude_dir.context(
      "no exclude directory: set [paths].library, or [paths].exclude, or pass --exclude",
    )?;
    Ok(Self {
      final_dir: canonical(&final_dir),
      exclude_dir: canonical(&exclude_dir),
    })
  }

  /// The two folders as the config *spells* them: library prefix applied where
  /// there is one, nothing canonicalized, nothing required to exist, and `None`
  /// for a folder the config says nothing about.
  ///
  /// A run echoes this before it reads a thing, and the spelling worth
  /// checking a terminal against is the one the operator typed. Resolve into
  /// real paths with [`Dirs::resolve`] instead, which is also what `jpegs()`
  /// and a `rebuild` go by.
  pub fn spelled(cfg: &Config) -> (Option<PathBuf>, Option<PathBuf>) {
    let one = |configured: Option<&Path>, default: &str| {
      cfg
        .paths
        .library
        .as_deref()
        .map(|library| under(library, configured, default))
        .or_else(|| configured.map(Path::to_path_buf))
    };
    (
      one(cfg.paths.final_dir.as_deref(), FINAL),
      one(cfg.paths.exclude.as_deref(), EXCLUDE),
    )
  }

  /// The library rooted at a folder instead of at `[paths]`.
  ///
  /// The folder *names* still come from config where config has them, so a
  /// library whose keeper folder is called `keepers` rebuilds from a backup the
  /// way it ingests normally. What `--at` changes is the prefix, not the layout
  /// — which is also all `[paths].library` does, and why both go through
  /// [`under`].
  pub fn from_root(root: &Path, cfg: &Config) -> Self {
    Self {
      final_dir: canonical(&under(
        root,
        cfg.paths.final_dir.as_deref(),
        FINAL,
      )),
      exclude_dir: canonical(&under(
        root,
        cfg.paths.exclude.as_deref(),
        EXCLUDE,
      )),
    }
  }

  /// Where this library's thumbnails belong: beside both answer folders, under the
  /// name [`THUMBS`] — or `None` when `[thumbs].on` says there is no such folder.
  ///
  /// **An accessor, and deliberately not a third `Folder`.** `Folder` is the verdict
  /// table — `status`, `decision`, and the pair that reconcile reads as *the answer* —
  /// and a thumbnail folder inside that enum would be read as a third answer about
  /// every photo standing in it. A thumbnail carries no truth: delete all of it and
  /// the next run rebuilds it, and `stats` reports the same library either way. So it
  /// stays out of `answers()`, out of `jpegs()` and out of every sweep that asks a
  /// folder what it says about a photo, and hangs off the layout here instead.
  ///
  /// Beside the keepers rather than inside either answer folder, because a JPEG a
  /// folder holds that no row claims is an orphan finding, and a thumbnail in there
  /// would be one per photo. Being a sibling is what lets [`Dirs::jpegs`] and
  /// [`crate::rebuild`] stay exactly as they are.
  ///
  /// An `Option` carrying *whether* and *where* together, so no consumer reads
  /// `[thumbs].on` for itself and no arm can check the flag and then write to a path
  /// the flag said not to.
  pub fn thumbs_dir(&self, cfg: &Config) -> Option<PathBuf> {
    cfg.thumbs.on.then(|| {
      self
        .final_dir
        .parent()
        .unwrap_or(Path::new("."))
        .join(THUMBS)
    })
  }

  /// Create the folders, then settle on their canonical spelling: a folder
  /// has no canonical form until it exists, and writing `/var/...` where a
  /// later run writes `/private/var/...` would stop matching on macOS.
  /// `.part` files from a killed run are cleared at the same time.
  ///
  /// **This runs before [`Dirs::probe_writable`], and the first run is why.**
  /// [`Dirs::resolve`] creates nothing on purpose — a report must not change the
  /// library it is reporting on — so before this has run the folders may simply not
  /// exist. Probing one that does not exist is `File::create` failing with
  /// `NotFound`, which the probe can only report as *cannot be written to*: the
  /// sentence is true of the write that was attempted and useless as advice, because
  /// the answer to a folder that is not there is to make it. Creating first costs a
  /// run nothing it was not already paying — every folder in a library that has been
  /// ingested once already exists — and it leaves the probe asking only the question
  /// it can actually answer, which is whether the folder will receive bytes.
  ///
  /// **The two answer folders only, and [`Dirs::thumbs_dir`] makes that deliberate.**
  /// A folder that cannot receive a keeper is a run that has lost decisions, so it is
  /// made here and then probed. A folder that cannot receive a thumbnail has lost
  /// nothing a later run cannot remake, so [`crate::thumbs`] makes it itself, off the
  /// critical path, and gives up quietly rather than refusing the run.
  pub(crate) fn prepare(&self) -> Result<Self> {
    for dir in self.present() {
      std::fs::create_dir_all(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
      sweep_parts(dir);
    }
    Ok(Self {
      final_dir: canonical(&self.final_dir),
      exclude_dir: canonical(&self.exclude_dir),
    })
  }

  /// Every folder the library has. What a run creates, sweeps, and reads for
  /// orphans.
  pub fn present(&self) -> impl Iterator<Item = &Path> {
    self.answers().map(|(_, dir)| dir)
  }

  /// Prove both folders can be written, and say which one cannot.
  ///
  /// **By writing, not by reading the mode bits.** The case this exists for is a
  /// share mounted read-only, which reports itself writable right up until the run
  /// that has already asked a model about thirty thousand photos tries to leave
  /// something in it. [`Dirs::prepare`]'s `create_dir_all` is not this check: it
  /// succeeds against a folder that exists and cannot be written to, which is
  /// exactly the shape of a read-only mount point.
  ///
  /// **Called at the front of a run, straight after [`Dirs::prepare`] and before the
  /// manifest is opened**, because the
  /// expensive thing a run spends is model calls, and a destination that cannot
  /// receive them should be discovered in the first second rather than the last.
  /// A run that discovers it later does not lose the photos — every one is retried,
  /// since a folder's row with no JPEG in it is owed a JPEG — but it pays for the
  /// decisions twice over and prints a summary line made of failures.
  ///
  /// `File::create`, not `create_new`, so two runs checking one folder both
  /// succeed — which is the truth — instead of one reporting a folder it can write
  /// as a folder it cannot. The probe is deleted again; a leftover dotfile is noise
  /// in a folder nobody reads, and nothing here mistakes it for an output: both the
  /// read and a rebuild only look at files ending `.jpg`. It is named for the tool
  /// rather than for either folder, because it belongs to neither.
  pub(crate) fn probe_writable(&self) -> Result<()> {
    for dir in self.present() {
      let probe = dir.join(PROBE);
      File::create(&probe).with_context(|| {
        format!(
          "{what} cannot be written to, and a run places photos in it",
          what = dir.display()
        )
      })?;
      let _ = std::fs::remove_file(&probe);
    }
    Ok(())
  }

  /// Every JPEG the two folders hold, with the folder each one is in, in path order.
  ///
  /// The one list of "which files are the library's outputs", shared by the read, by
  /// a rebuild and by the probe that proves a folder is writable. It is a *suffix*
  /// test rather than a content one, which is what keeps a dotfile or a `.part` out of
  /// it — and what makes a JPEG the folders hold but that no row claims a thing to
  /// report rather than a thing to re-create: the folders hold what they hold, and
  /// [`crate::rebuild`] then asks each file what it says about itself. The extension
  /// test is case-insensitive, because a camera writes `.JPG` as readily as `.jpg`
  /// and the frame's walk does not care which — two listings that disagree about a
  /// file are two listings, and one of them is this one.
  pub(crate) fn jpegs(&self) -> Vec<(Folder, PathBuf)> {
    // One `stat` per keeper in a flat folder, most likely on a share — the reason a
    // folder of thirty thousand keepers is a pass worth a heartbeat rather than a
    // blink. One beat covers both folders, and every line names the one being listed,
    // so an operator can see which of the two is slow.
    let beat = Beat::counting("listing folders", "JPEG");
    let mut out: Vec<(Folder, PathBuf)> = self
      .answers()
      .flat_map(|(folder, dir)| {
        let Ok(entries) = std::fs::read_dir(dir) else {
          return Vec::new();
        };
        entries
          .flatten()
          .map(|entry| entry.path())
          .filter(|path| {
            path.is_file()
              && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jpg"))
          })
          .inspect(|_| {
            beat.tick(Some(dir));
          })
          .map(|path| (folder, path))
          .collect::<Vec<_>>()
      })
      .collect();
    // Path order, so two runs over one library list the same files the same way and
    // a finding list can be diffed against last run's.
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
  }

  /// The two folders that hold an answer about a photo, in the order a search
  /// should ask them: an exclusion outranks a copy left behind in the other one.
  ///
  /// A name really can be in both — a hand drags a keeper into `exclude/` and a
  /// stale copy survives where the run left it — and then the answer is the
  /// exclusion, because a veto is the deliberate act of the two and the file left in
  /// `final/` is the one that did not move.
  ///
  /// **The order is the statement of that rule, not its enforcement.** Nothing that
  /// consumes this iterator inherits it: [`Dirs::jpegs`] re-sorts by full path so a
  /// finding list diffs against last run's, and the place the precedence is actually
  /// applied is [`crate::rebuild::claimed`], which is where two folders' claims on one
  /// basename are settled and has to say so itself. What this ordering buys is that
  /// the rule is written down in one obvious place, next to [`Folder`], and that a
  /// caller walking both folders asks the deliberate answer first.
  pub fn answers(&self) -> impl Iterator<Item = (Folder, &Path)> {
    [Folder::Exclude, Folder::Final]
      .into_iter()
      .map(|folder| (folder, self.dir_of(folder)))
  }

  /// Where this folder is in this library.
  pub fn dir_of(&self, folder: Folder) -> &Path {
    match folder {
      Folder::Final => self.final_dir.as_path(),
      Folder::Exclude => self.exclude_dir.as_path(),
    }
  }
}

/// The probe that proves a folder can be written, deleted again at once.
const PROBE: &str = ".photo-collect-probe";

/// The canonical spelling of a path, or the path as given when it cannot be
/// canonicalized — which is only when it does not exist yet.
pub fn canonical(path: &Path) -> PathBuf {
  std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Remove `.part` files a killed run left in an output folder.
pub(crate) fn sweep_parts(dir: &Path) {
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

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::Paths;
  use std::sync::atomic::{AtomicUsize, Ordering};

  /// A temp folder, canonicalized so its spelling matches what [`Dirs::resolve`]
  /// hands back on a platform where `/var` is a symlink, and removed at the end.
  struct TempDir(PathBuf);

  impl TempDir {
    fn new(tag: &str) -> Self {
      let p = std::env::temp_dir().join(format!(
        "pc-dirs-{tag}-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::SeqCst)
      ));
      let _ = std::fs::remove_dir_all(&p);
      std::fs::create_dir_all(&p).unwrap();
      Self(std::fs::canonicalize(&p).unwrap())
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

  /// A folder that cannot be written is a startup error naming *that* folder, not a
  /// run that finds out after it has spent the model calls.
  ///
  /// [`Dirs::prepare`] is not this check: its `create_dir_all` succeeds against a
  /// folder that exists and cannot be written to, which is exactly what a read-only
  /// mount point is. So the proof has to be a write, and a write is worth one here
  /// against a run that would otherwise make thirty thousand of them.
  #[test]
  #[cfg(unix)]
  fn a_folder_that_cannot_be_written_is_named_at_startup() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("probe");
    let root = &tmp.0;
    let final_dir = root.join("final");
    let exclude = root.join("exclude");
    for dir in [&final_dir, &exclude] {
      std::fs::create_dir_all(dir).unwrap();
    }
    let cfg = Config {
      paths: Paths {
        library: None,
        sources: vec![],
        final_dir: Some(final_dir.clone()),
        exclude: Some(exclude.clone()),
      },
      ..Default::default()
    };
    let dirs = Dirs::resolve(&cfg).unwrap();

    // Writable: the probe comes and goes, leaving nothing behind for a later
    // listing to mistake for an output.
    dirs.probe_writable().unwrap();
    assert!(!final_dir.join(PROBE).exists());
    assert_eq!(jpegs_in(&final_dir), 0);

    std::fs::set_permissions(&exclude, Permissions::from_mode(0o500))
      .unwrap();
    let err = dirs.probe_writable().unwrap_err().to_string();
    // Restored before the asserts, so a failure here does not leave a folder
    // `TempDir` cannot delete behind for the next run to trip over.
    std::fs::set_permissions(&exclude, Permissions::from_mode(0o700))
      .unwrap();
    assert!(err.contains("cannot be written to"), "{err}");
    assert!(err.contains(&exclude.display().to_string()), "{err}");
    assert!(
      !err.contains(&final_dir.display().to_string()),
      "the message names the folder that failed, not the library: {err}"
    );
  }

  /// Files a listing would call an output, which is what "nothing left behind"
  /// has to mean here: both the read and a rebuild read `.jpg` files.
  fn jpegs_in(dir: &Path) -> usize {
    std::fs::read_dir(dir)
      .unwrap()
      .flatten()
      .filter(|e| e.path().extension().is_some_and(|x| x == "jpg"))
      .count()
  }

  /// `--at` re-roots the two folders and nothing else: the names stay the
  /// operator's.
  #[test]
  fn a_rooted_library_keeps_the_configured_names() {
    let tmp = TempDir::new("rooted");
    let root = &tmp.0;
    let keepers = root.join("keepers");
    std::fs::create_dir_all(&keepers).unwrap();
    let cfg = Config {
      paths: Paths {
        library: None,
        sources: vec![],
        final_dir: Some(PathBuf::from("/live/keepers")),
        exclude: Some(PathBuf::from("/live/exclude")),
      },
      ..Default::default()
    };

    let dirs = Dirs::from_root(root, &cfg);
    assert_eq!(dirs.final_dir, keepers);
    assert_eq!(dirs.exclude_dir, root.join("exclude"));
    assert_eq!(dirs.present().count(), 2);
  }

  /// `[paths].library` on its own is the whole layout. This is the assertion
  /// that matters between the two programs: the three folders it names are the
  /// three `photo-frame` derives from the same path in its `PHOTO_LIBRARY`, so
  /// the only thing an operator writes twice is one folder, and there is no
  /// second path left to get wrong.
  ///
  /// Nothing exists on disk here, and that is deliberate: a path that cannot be
  /// canonicalized is used as given, which is what lets `rebuild` run against a
  /// library it has not made yet.
  #[test]
  fn a_library_is_the_whole_layout() {
    let cfg = Config {
      paths: Paths {
        library: Some(PathBuf::from("/mnt/photos")),
        ..Default::default()
      },
      ..Default::default()
    };
    let dirs = Dirs::resolve(&cfg).unwrap();
    assert_eq!(dirs.final_dir, PathBuf::from("/mnt/photos/final"));
    assert_eq!(
      dirs.exclude_dir,
      PathBuf::from("/mnt/photos/exclude")
    );
    assert_eq!(
      dirs.thumbs_dir(&cfg),
      Some(PathBuf::from("/mnt/photos/thumbs")),
      "the cache a wall draws its tiles from, next door to the keepers"
    );
  }

  /// A library and a folder *name* compose: the name is the operator's, the
  /// prefix is the library's. The same respect for a configured name that
  /// `--at` pays, which is why both go through one join rather than two.
  #[test]
  fn a_library_keeps_a_named_folder_it_is_given() {
    let cfg = Config {
      paths: Paths {
        library: Some(PathBuf::from("/mnt/photos")),
        final_dir: Some(PathBuf::from("keepers")),
        ..Default::default()
      },
      ..Default::default()
    };
    let dirs = Dirs::resolve(&cfg).unwrap();
    assert_eq!(dirs.final_dir, PathBuf::from("/mnt/photos/keepers"));
    assert_eq!(
      dirs.exclude_dir,
      PathBuf::from("/mnt/photos/exclude"),
      "the unnamed folder still takes the library's own default"
    );
  }

  /// What a run echoes before it reads anything: the prefix applied to both,
  /// nothing canonicalized, and a folder the config says nothing about still
  /// reported as unset rather than guessed at. Without this a library would
  /// announce `(not set)` while writing thirty thousand keepers.
  #[test]
  fn spelled_folders_name_the_library() {
    let cfg = Config {
      paths: Paths {
        library: Some(PathBuf::from("/mnt/photos")),
        ..Default::default()
      },
      ..Default::default()
    };
    assert_eq!(
      Dirs::spelled(&cfg),
      (
        Some(PathBuf::from("/mnt/photos/final")),
        Some(PathBuf::from("/mnt/photos/exclude"))
      )
    );
    assert_eq!(
      Dirs::spelled(&Config::default()),
      (None, None),
      "and a config that says nothing is echoed as saying nothing"
    );
  }

  /// What each folder holds, tagged with the folder that holds it — the one listing
  /// a read, a rebuild and the probe all read, and the reason a photo is *in* a
  /// folder rather than merely named by one.
  ///
  /// The precedence a doubled name gets is not here — [`crate::rebuild::claimed`]
  /// owns it, because that is where two folders' claims on one row are settled. What
  /// has to hold here is that nothing is missed and nothing is invented: a `.jpg` in
  /// either folder appears once and with the folder it is standing in, and a file that
  /// is not a `.jpg` (a `.part`, a probe, a `.CR2`) is nobody's photo.
  #[test]
  fn a_folder_holds_the_jpegs_standing_in_it() {
    let tmp = TempDir::new("listing");
    let dirs = Dirs {
      final_dir: tmp.0.join("final"),
      exclude_dir: tmp.0.join("exclude"),
    };
    for dir in dirs.present() {
      std::fs::create_dir_all(dir).unwrap();
    }
    let keep = "20240714-143022_a1b2c3d4.jpg";
    let out = "20240714-143022_deadbeef.jpg";
    std::fs::write(dirs.dir_of(Folder::Final).join(keep), b"x")
      .unwrap();
    std::fs::write(dirs.dir_of(Folder::Exclude).join(out), b"x")
      .unwrap();
    // Neither an output nor a photo: the two shapes a folder acquires that no
    // listing may mistake for one.
    std::fs::write(
      dirs.dir_of(Folder::Final).join("killed.jpg.part"),
      b"x",
    )
    .unwrap();
    std::fs::write(dirs.dir_of(Folder::Final).join("raw.CR2"), b"x")
      .unwrap();

    let listed: Vec<(Folder, String)> = dirs
      .jpegs()
      .into_iter()
      .map(|(folder, path)| {
        (
          folder,
          path.file_name().unwrap().to_string_lossy().into_owned(),
        )
      })
      .collect();
    assert_eq!(
      listed,
      vec![
        (Folder::Exclude, out.to_string()),
        (Folder::Final, keep.to_string()),
      ],
      "one entry per JPEG, tagged with the folder it is standing in, in path order \
       (`exclude/` before `final/`, which is the same order for every library)"
    );
  }

  /// `present` and `answers` name the same folders: what a run creates, probes and
  /// sweeps has to be exactly what a read asks, or a folder added to one list goes
  /// missing from the other and its photos are nobody's.
  #[test]
  fn both_folders_are_every_folder() {
    let tmp = TempDir::new("order");
    let dirs = Dirs {
      final_dir: tmp.0.join("final"),
      exclude_dir: tmp.0.join("exclude"),
    };
    let mut listed: Vec<&Path> = dirs.present().collect();
    let mut named: Vec<&Path> =
      dirs.answers().map(|(_, dir)| dir).collect();
    listed.sort();
    named.sort();
    assert_eq!(listed, named);
    // The exclusion is asked first, which is the order the precedence rule is spelled
    // from: a veto outranks a copy left behind in the other folder.
    assert_eq!(
      dirs.answers().next().map(|(folder, _)| folder),
      Some(Folder::Exclude),
    );
  }

  /// The whole of what a folder says about a `decision`, once, for every reader.
  ///
  /// The function used to take a parameter naming *which* of them was asking, and
  /// the queue was the only place their answers parted: a `review` standing in
  /// `review/` was the model's own banding to a recovery and a look still owed to
  /// the reader. With the folder gone there is one answer to one question, and this
  /// is it.
  #[test]
  fn a_folder_says_the_same_thing_to_every_reader() {
    // The three words the column can hold: `keep`, `exclude`, and nothing for a
    // photo the size floor excluded without ever asking.
    let words = [Some("keep"), Some("exclude"), None];

    // In `final/` is somebody's yes, whoever said so last.
    for last in words {
      assert_eq!(
        Folder::Final.decision(last).as_deref(),
        Some("keep"),
        "final/, last = {last:?}"
      );
    }

    // `exclude/` keeps whatever word was already there rather than deriving one:
    // a model's `exclude` and a hand's `keep` are one folder and two facts, and
    // `decision` is the only column that tells them apart.
    for last in words {
      assert_eq!(
        Folder::Exclude.decision(last),
        last.map(str::to_string),
        "exclude/, last = {last:?}"
      );
    }
  }

  /// A folder's row state, which unlike its `decision` has no second reading, and
  /// the reason `Folder` can be two variants now: with the queue gone there is no
  /// second folder holding a photo that is still in the library.
  #[test]
  fn a_folder_is_one_status() {
    assert_eq!(Folder::Final.status(), Status::Placed);
    assert_eq!(Folder::Exclude.status(), Status::Excluded);
  }

  /// `of_status` is the exact inverse of `status`, and that is the whole rule the
  /// read and the re-render both rest on: **two statuses name a folder, and a row
  /// that names one owes it a file.**
  ///
  /// Worth a test of its own because the two directions are asked different
  /// questions by different modules — the report only ever asks whether a row may be
  /// shown to be wrong about its file, and `process_one` only ever asks where a
  /// refilled JPEG goes — and an answer that drifted between them would either
  /// invent a placement for a duplicate or leave an exclusion unreported.
  #[test]
  fn exactly_two_statuses_name_a_folder() {
    for folder in [Folder::Final, Folder::Exclude] {
      assert_eq!(
        Folder::of_status(folder.status()),
        Some(folder),
        "a folder's status leads back to the folder"
      );
    }
    let nameless: Vec<&str> = Status::ALL
      .iter()
      .filter(|s| Folder::of_status(**s).is_none())
      .map(|s| s.as_str())
      .collect();
    assert_eq!(
      nameless,
      ["dup_exact", "dup_near", "unsupported", "error", "gone"],
      "the five statuses with no folder are the five with no file of their own"
    );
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
}
