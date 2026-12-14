//! Where the two folders are.
//!
//! `final/` and `exclude/` *are* the library: a photo's folder is the human's answer
//! about it. This module resolves `[paths]` to those folders, creates them, proves
//! they can be written, clears what a killed run left in them, and says where a given
//! filename stands. It reads nothing about a photo: [`crate::audit`] asks the folders
//! what they say, [`crate::pipeline`] puts files in them, [`crate::rebuild`] reads
//! them back whole.
//!
//! **Two folders, because there are two answers and nothing in between.** A failure
//! is not one of them: it is not an answer about the photo, so it gets no folder —
//! the source is untouched, the reason is in the row, and the next run's audit finds
//! no file for it and re-attempts, which is the retry for free.
//!
//! **The tangle this module unties.** `pipeline::ingest` asks
//! [`crate::rebuild::index`] for a dedup index built out of the files
//! (`--from-files`), and `rebuild` needs the folders — which lived with the ingest.
//! The compiler is unbothered by two modules reaching into each other; the thing
//! that actually hurt was that *two places owned the library's layout*, each
//! canonicalizing `[paths]` its own way. Here one does, and `rebuild` never has to
//! agree with `pipeline` about where the photos are.

use crate::config::Config;
use crate::manifest::Status;
use anyhow::{Context, Result};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Where a photo's JPEG is. The folder a file is in *is* the human's answer about
/// it, so these two double as the whole set of gestures a person can make with a
/// file manager: in the library, or out.
///
/// What a folder is worth to a row has two halves. The `status` behind it is
/// mechanical and lives here ([`Folder::status`]); the `decision` it turns back
/// into needs the photo's own history and lives in [`crate::audit::decision_in`].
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
  /// the audit's.
  pub(crate) fn status(self) -> Status {
    match self {
      Folder::Final => Status::Placed,
      Folder::Exclude => Status::Excluded,
    }
  }

  /// The other direction: which folder a row's status says its file belongs in,
  /// for the statuses that name a folder at all.
  ///
  /// The one spelling of "this row is a folder's row" — the pair of statuses here
  /// is exactly what [`Folder::status`] produces and nothing else, and the test
  /// [`crate::dirs::tests`] holds that down. It answers two questions that have to
  /// agree by construction: whether `check` may show a row to be wrong about its
  /// file, and where a JPEG goes when a run is re-rendering a decision rather than
  /// making one. A duplicate, a failure and a retired row have no folder, so they
  /// have no placement to be told about and no file to be missing.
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

impl Dirs {
  /// Resolve without creating, so an audit can run against a library whose
  /// folders are missing. A path that cannot be canonicalized is used as
  /// given; that only happens when it does not exist yet.
  pub fn resolve(cfg: &Config) -> Result<Self> {
    let final_dir = cfg.paths.final_dir.as_ref().context(
      "no final directory: set [paths].final or pass --final",
    )?;
    let exclude_dir = cfg.paths.exclude.as_ref().context(
      "no exclude directory: set [paths].exclude or pass --exclude",
    )?;
    Ok(Self {
      final_dir: canonical(final_dir),
      exclude_dir: canonical(exclude_dir),
    })
  }

  /// The library rooted at a folder instead of at `[paths]`.
  ///
  /// The folder *names* still come from config where config has them, so a
  /// library whose keeper folder is called `keepers` rebuilds from a backup the
  /// way it ingests normally. What `--from` changes is the prefix, not the layout.
  pub fn from_root(root: &Path, cfg: &Config) -> Self {
    let pick = |configured: Option<&Path>, default: &str| {
      let name = configured
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| default.to_string());
      canonical(&root.join(name))
    };
    Self {
      final_dir: pick(cfg.paths.final_dir.as_deref(), "final"),
      exclude_dir: pick(cfg.paths.exclude.as_deref(), "exclude"),
    }
  }

  /// Create the folders, then settle on their canonical spelling: a folder
  /// has no canonical form until it exists, and writing `/var/...` where a
  /// later run writes `/private/var/...` would stop matching on macOS.
  /// `.part` files from a killed run are cleared at the same time.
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

  /// Every folder the library has. What a run creates, sweeps, and audits for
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
  /// **Called at the front of a run, before the manifest is opened**, because the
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
  /// audit and a rebuild only look at files ending `.jpg`. It is named for the tool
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

  /// Where `name` lives now, if anywhere.
  pub(crate) fn locate(
    &self,
    name: &str,
  ) -> Option<(Folder, PathBuf)> {
    self
      .answers()
      .map(|(folder, dir)| (folder, dir.join(name)))
      .find(|(_, path)| path.exists())
  }

  /// The two folders that hold an answer about a photo, in the order a search
  /// should ask them: an exclusion outranks a copy left behind in the other one.
  ///
  /// A name really can be in both — a hand drags a keeper into `exclude/` and a
  /// stale copy survives where the run left it — and then the answer is the
  /// exclusion, because a veto is the deliberate act of the two and the file left in
  /// `final/` is the one that did not move. That is a rule, so it is written here
  /// once, for [`Dirs::locate`] and [`Dirs::present`]. See [`Folder`].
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
  /// has to mean here: both the audit and a rebuild read `.jpg` files.
  fn jpegs_in(dir: &Path) -> usize {
    std::fs::read_dir(dir)
      .unwrap()
      .flatten()
      .filter(|e| e.path().extension().is_some_and(|x| x == "jpg"))
      .count()
  }

  /// `--from` re-roots the two folders and nothing else: the names stay the
  /// operator's.
  #[test]
  fn a_rooted_library_keeps_the_configured_names() {
    let tmp = TempDir::new("rooted");
    let root = &tmp.0;
    let keepers = root.join("keepers");
    std::fs::create_dir_all(&keepers).unwrap();
    let cfg = Config {
      paths: Paths {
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

  /// The order [`Dirs::answers`] asks the folders in *is* the audit's precedence
  /// rule, so it is asserted rather than left to the shape of a list: a photo
  /// dragged into `exclude/` while a copy of it survives in `final/` is an
  /// exclusion, and reading it the other way round files a veto back into the
  /// library.
  #[test]
  fn a_photo_in_two_folders_is_in_the_one_that_outranks_it() {
    let tmp = TempDir::new("order");
    let dirs = Dirs {
      final_dir: tmp.0.join("final"),
      exclude_dir: tmp.0.join("exclude"),
    };
    for dir in dirs.present() {
      std::fs::create_dir_all(dir).unwrap();
    }
    let name = "20240714-143022_a1b2c3d4.jpg";
    let where_is = || dirs.locate(name).map(|(folder, _)| folder);
    std::fs::write(dirs.dir_of(Folder::Final).join(name), b"x")
      .unwrap();
    assert_eq!(where_is(), Some(Folder::Final));

    // The same name appears in `exclude/`, and the veto wins. Which of the two
    // files the row then points at is the audit's problem; this only has to say
    // that a folder holding a photo says the photo is excluded.
    std::fs::write(dirs.dir_of(Folder::Exclude).join(name), b"x")
      .unwrap();
    assert_eq!(where_is(), Some(Folder::Exclude));

    assert_eq!(
      dirs.locate("absent.jpg"),
      None,
      "a name in no folder is nothing to report"
    );

    // `present` walks in `answers`' order and nothing depends on that — what has
    // to hold is that it covers exactly those folders and nothing else, so a
    // third folder added to one list cannot go missing from the other.
    let mut listed: Vec<&Path> = dirs.present().collect();
    let mut named: Vec<&Path> =
      dirs.answers().map(|(_, dir)| dir).collect();
    listed.sort();
    named.sort();
    assert_eq!(
      listed, named,
      "`present` is exactly the folders `answers` names"
    );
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
  /// audit and the re-render both rest on: **two statuses name a folder, and a row
  /// that names one owes it a file.**
  ///
  /// Worth a test of its own because the two directions are asked different
  /// questions by different modules — `check` only ever asks whether a row may be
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
