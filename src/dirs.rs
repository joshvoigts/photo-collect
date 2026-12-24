//! Resolve and inspect the library's output folders.
//!
//! See [the folder design](../docs/design.md#why-the-folders-are-the-interface).

use crate::config::Config;
use crate::decide::Decision;
use crate::manifest::Status;
use crate::progress::Beat;
use anyhow::{Context, Result};
use std::fs::File;
use std::path::{Path, PathBuf};

/// A decision folder containing a photo's JPEG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
  Final,
  Exclude,
}

impl Folder {
  /// Manifest status implied by this folder.
  pub(crate) fn status(self) -> Status {
    match self {
      Folder::Final => Status::Placed,
      Folder::Exclude => Status::Excluded,
    }
  }

  /// Decision implied by the folder, preserving a prior exclusion when needed.
  pub(crate) fn decision(self, last: Option<&str>) -> Option<String> {
    let word =
      |decision: Decision| Some(decision.as_str().to_string());
    match self {
      Folder::Final => word(Decision::Keep),
      // Preserve who decided when a person moves a photo.
      Folder::Exclude => last.map(str::to_string),
    }
  }

  /// Folder implied by a placed or excluded status.
  pub(crate) fn of_status(status: Status) -> Option<Folder> {
    match status {
      Status::Placed => Some(Folder::Final),
      Status::Excluded => Some(Folder::Exclude),
      _ => None,
    }
  }
}

/// Resolved output folder paths.
pub struct Dirs {
  pub final_dir: PathBuf,
  /// Where excluded photos live, whoever excluded them.
  pub exclude_dir: PathBuf,
}

/// Name of the thumbnail cache beside the output folders.
pub const THUMBS: &str = "thumbs";

// Default folder names shared with photo-frame's library layout.
const FINAL: &str = "final";
const EXCLUDE: &str = "exclude";

/// Resolve one folder name beneath a prefix.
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
  /// Resolve paths without creating folders.
  pub fn resolve(cfg: &Config) -> Result<Self> {
    // Apply the library prefix before canonicalizing the output paths.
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

  /// Configured folder paths without canonicalizing or requiring them to exist.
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

  /// Resolve the library at another root, preserving configured folder names.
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

  /// Thumbnail directory when thumbnails are enabled.
  ///
  /// This stays outside `Folder`: thumbnails are a cache, not a decision.
  pub fn thumbs_dir(&self, cfg: &Config) -> Option<PathBuf> {
    cfg.thumbs.on.then(|| {
      self
        .final_dir
        .parent()
        .unwrap_or(Path::new("."))
        .join(THUMBS)
    })
  }

  /// Create output folders, remove stale partial files, and canonicalize paths.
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

  /// Output folders used for creation, sweeping, and orphan checks.
  pub fn present(&self) -> impl Iterator<Item = &Path> {
    self.answers().map(|(_, dir)| dir)
  }

  /// Check that both output folders accept a write.
  ///
  /// The probe is removed immediately and is not mistaken for a JPEG.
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

  /// JPEGs in the output folders, paired with their folder and sorted by path.
  pub(crate) fn jpegs(&self) -> Vec<(Folder, PathBuf)> {
    // Pace each folder listing.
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
    // Keep findings deterministic.
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
  }

  /// Decision folders, with exclusions first when both contain a photo.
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

/// Canonicalize an existing path, or return it unchanged.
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

  /// Canonical temporary directory removed on drop.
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

  /// Report an unwritable output folder before model calls.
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
