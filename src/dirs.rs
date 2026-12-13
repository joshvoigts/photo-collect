//! Where the four folders are.
//!
//! `final/`, `review/`, `exclude/` and the optional `errors/` *are* the library: a
//! photo's folder is the human's answer about it, and the two records beside them
//! live in one of their parents. This module resolves `[paths]` to those folders,
//! creates them, clears what a killed run left in them, and says where a given
//! filename stands. It reads nothing about a photo: [`crate::audit`] asks the
//! folders what they say, [`crate::pipeline`] puts files in them,
//! [`crate::rebuild`] reads them back whole.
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
use std::path::{Path, PathBuf};

/// Where a photo's JPEG is. The folder a file is in *is* the human's answer
/// about it, so these three double as the gestures a person can make with a
/// file manager.
///
/// What a folder is worth to a row has two halves. The `status` behind it is
/// mechanical and lives here ([`Folder::status`]); the `decision` it turns back
/// into has a second reading depending on who is asking, and lives in
/// [`crate::audit::decision_in`].
///
/// `errors/` is deliberately not one of these: a photo in it is not an answer
/// about the photo, it is a failure awaiting a retry, and `audit` must not read a
/// gesture into it. `rebuild` reads that folder anyway — an errored photo's JPEG is
/// stamped, so its identity and hashes are recoverable even when its decision is
/// not — and says so with its own kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
  Final,
  Review,
  Exclude,
}

impl Folder {
  /// The row state this folder implies. `review/` is a state the `decision`
  /// column spells, not a different status: both folders hold photos still in
  /// the library. The `decision` half is less mechanical, and is the audit's.
  pub(crate) fn status(self) -> Status {
    match self {
      Folder::Final | Folder::Review => Status::Placed,
      Folder::Exclude => Status::Excluded,
    }
  }
}

/// The output folders, spelled the way rows record them.
///
/// Shared with [`crate::rebuild`], which reads the same three folders plus
/// `errors/` and needs the same canonical spelling the rows use: two resolvers of
/// `[paths]` would disagree about where the library is, and a rebuild that reads a
/// different folder than an ingest writes is a rebuild that reports an empty library.
pub struct Dirs {
  pub final_dir: PathBuf,
  pub review_dir: PathBuf,
  /// Where excluded photos live, whoever excluded them.
  pub exclude_dir: PathBuf,
  /// Absent when `[paths].errors` is unset: failures then leave no file.
  pub errors_dir: Option<PathBuf>,
}

impl Dirs {
  /// Resolve without creating, so an audit can run against a library whose
  /// folders are missing. A path that cannot be canonicalized is used as
  /// given; that only happens when it does not exist yet.
  pub fn resolve(cfg: &Config) -> Result<Self> {
    let final_dir = cfg.paths.final_dir.as_ref().context(
      "no final directory: set [paths].final or pass --final",
    )?;
    let review_dir = cfg.paths.review.as_ref().context(
      "no review directory: set [paths].review or pass --review",
    )?;
    let exclude_dir = cfg.paths.exclude.as_ref().context(
      "no exclude directory: set [paths].exclude or pass --exclude",
    )?;
    Ok(Self {
      final_dir: canonical(final_dir),
      review_dir: canonical(review_dir),
      exclude_dir: canonical(exclude_dir),
      errors_dir: cfg.paths.errors.as_deref().map(canonical),
    })
  }

  /// The library rooted at a folder instead of at `[paths]`.
  ///
  /// The folder *names* still come from config where config has them, so a
  /// library whose keeper folder is called `keepers` rebuilds from a backup the
  /// way it ingests normally. What `--from` changes is the prefix, not the layout.
  ///
  /// `errors/` joins the sweep only when it is actually there. [`resolve`] reads
  /// whether to have one at all from `[paths].errors`; a re-rooted library has no
  /// setting to consult about a folder that may or may not have been backed up,
  /// and a missing one is a library that never had it rather than an error.
  pub fn from_root(root: &Path, cfg: &Config) -> Self {
    let pick = |configured: Option<&Path>, default: &str| {
      let name = configured
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| default.to_string());
      root.join(name)
    };
    let errors = pick(cfg.paths.errors.as_deref(), "errors");
    Self {
      final_dir: canonical(&pick(
        cfg.paths.final_dir.as_deref(),
        "final",
      )),
      review_dir: canonical(&pick(
        cfg.paths.review.as_deref(),
        "review",
      )),
      exclude_dir: canonical(&pick(
        cfg.paths.exclude.as_deref(),
        "exclude",
      )),
      errors_dir: errors.exists().then(|| canonical(&errors)),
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
      review_dir: canonical(&self.review_dir),
      exclude_dir: canonical(&self.exclude_dir),
      errors_dir: self.errors_dir.as_deref().map(canonical),
    })
  }

  /// Every folder config names, including the optional errors folder. What
  /// `rebuild` reads, and what a run creates, sweeps, and audits for orphans.
  ///
  /// The order is [`Dirs::answers`]' plus `errors/` last, and nothing leans on it:
  /// the two callers create folders and collect orphans, both of which sort or
  /// ignore the sequence. What matters is that this is the same three folders, plus
  /// the one that holds no answer.
  pub fn present(&self) -> impl Iterator<Item = &Path> {
    self
      .answers()
      .map(|(_, dir)| dir)
      .chain(self.errors_dir.as_deref())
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

  /// The three folders that hold an answer about a photo, in the order a search
  /// should ask them: an exclusion outranks a copy left behind in another folder,
  /// then acceptance, then the queue.
  ///
  /// A name really can be in two of them — a hand drags a keeper into `exclude/`
  /// and a stale copy survives where the run left it — and then the answer is the
  /// exclusion, because exclusion is the only folder someone empties on purpose.
  /// That is a rule, so it is written here once, for [`Dirs::locate`] and
  /// [`Dirs::present`]; `errors/` is absent because it holds no answer. See
  /// [`Folder`].
  pub fn answers(&self) -> impl Iterator<Item = (Folder, &Path)> {
    [Folder::Exclude, Folder::Final, Folder::Review]
      .into_iter()
      .map(|folder| (folder, self.dir_of(folder)))
  }

  /// Where this folder is in this library.
  pub fn dir_of(&self, folder: Folder) -> &Path {
    match folder {
      Folder::Final => self.final_dir.as_path(),
      Folder::Review => self.review_dir.as_path(),
      Folder::Exclude => self.exclude_dir.as_path(),
    }
  }

  /// Where a library's two records live: the parent of `exclude/`, whoever
  /// spelled the path.
  ///
  /// `exclude/`'s parent is the right one of the three — it is the folder whose
  /// contents get deleted on purpose, and the records' whole job is to outlive
  /// them; see [`crate::export`].
  ///
  /// **One function because two spellings of this rule are a quiet data-loss
  /// bug.** The command that renders the records and the one that reads them back
  /// ask this the same question, and the day one of them grows a fallback of its
  /// own — a configured path, a default when there is no parent — the reader looks
  /// in a folder the writer never wrote to, finds no `decisions.tsv`, and rebuilds
  /// a library with no exclusions in it while reporting success. The fallback
  /// decision is made here, once: no parent is an error, never a guess.
  ///
  /// The path is anchored but not canonicalized, which is deliberate.
  /// Canonicalizing `exclude/` and taking its parent — the obvious version — fails
  /// on a library that has not run yet, and the fallback then prints one spelling
  /// of the records folder before the first run and another after it, which is
  /// exactly the sort of thing a human comparing two `exports:` lines reads as two
  /// different folders. A relative `[paths].exclude = "exclude"` also has no
  /// parent until it is anchored, and an empty one would put the records in
  /// whatever directory the tool happened to be started from. Nothing here compares
  /// this path against a manifest path — the identity column comes from `src_path`,
  /// not from the folder — so the spelling only has to be the same twice, not the
  /// canonical one.
  pub fn records_dir(exclude: &Path) -> Result<PathBuf> {
    let exclude = if exclude.is_absolute() {
      exclude.to_path_buf()
    } else {
      std::env::current_dir()
        .context("finding the current directory")?
        .join(exclude)
    };
    exclude.parent().map(Path::to_path_buf).with_context(|| {
      format!(
        "{} has no parent folder to hold the records beside it",
        exclude.display()
      )
    })
  }
}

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

  /// The records folder, spelled by the command that writes the two files and by
  /// the one that reads them back.
  ///
  /// They used to be two functions walking up from `exclude/`, and they agree
  /// today only because neither grows a fallback the other does not — which is the
  /// failure this test exists to catch, since a reader that looks in the wrong
  /// folder reports an empty library rather than an error.
  #[test]
  fn export_and_rebuild_name_one_records_folder() {
    let tmp = TempDir::new("records");
    let root = tmp.0.join("lib");
    let exclude = root.join("exclude");
    std::fs::create_dir_all(&exclude).unwrap();
    let cfg = Config {
      paths: Paths {
        sources: vec![],
        final_dir: Some(root.join("final")),
        review: Some(root.join("review")),
        exclude: Some(exclude.clone()),
        errors: None,
      },
      ..Default::default()
    };

    // `photo-collect export`'s answer, which is the folder it writes into.
    let written = crate::export::prepare(&cfg).unwrap();
    // `photo-collect rebuild`'s answer, off the resolved library.
    let read =
      Dirs::records_dir(&Dirs::resolve(&cfg).unwrap().exclude_dir)
        .unwrap();
    assert_eq!(written, read);
    assert_eq!(written, root, "beside `exclude/`, not inside it");

    // Re-rooting at a library moves the records with it: a restored backup carries
    // its own history, and reading the live library's would be reading another
    // library's decisions.
    let rooted =
      Dirs::records_dir(&Dirs::from_root(&root, &cfg).exclude_dir)
        .unwrap();
    assert_eq!(rooted, root);
  }

  /// `--from` re-roots the four folders and nothing else: the names stay the
  /// operator's, the errors folder appears only when it exists.
  #[test]
  fn a_rooted_library_keeps_the_configured_names() {
    let tmp = TempDir::new("rooted");
    let root = &tmp.0;
    let keepers = root.join("keepers");
    let broken = root.join("broken");
    std::fs::create_dir_all(&keepers).unwrap();
    std::fs::create_dir_all(&broken).unwrap();
    let cfg = Config {
      paths: Paths {
        sources: vec![],
        final_dir: Some(PathBuf::from("/live/keepers")),
        review: Some(PathBuf::from("/live/review")),
        exclude: Some(PathBuf::from("/live/exclude")),
        errors: Some(PathBuf::from("/live/broken")),
      },
      ..Default::default()
    };

    let dirs = Dirs::from_root(root, &cfg);
    assert_eq!(dirs.final_dir, keepers);
    assert_eq!(dirs.review_dir, root.join("review"));
    assert_eq!(dirs.exclude_dir, root.join("exclude"));
    assert_eq!(
      dirs.errors_dir.as_deref(),
      Some(broken.as_path()),
      "a backup that has the errors folder is swept for it"
    );
    assert_eq!(dirs.present().count(), 4);

    // A backup with no errors folder is a library that never had one, not a
    // missing sweep.
    std::fs::remove_dir_all(&broken).unwrap();
    assert_eq!(
      Dirs::from_root(root, &cfg).errors_dir,
      None,
      "`--from` has no `[paths].errors` to consult"
    );
  }

  /// The order [`Dirs::answers`] asks the folders in *is* the audit's precedence
  /// rule, so it is asserted rather than left to the shape of a list: a photo
  /// dragged into `exclude/` while a copy of it survives in another folder is an
  /// exclusion, and reading it the other way round files a veto back into the
  /// library.
  #[test]
  fn a_photo_in_two_folders_is_in_the_one_that_outranks_it() {
    let tmp = TempDir::new("order");
    let dirs = Dirs {
      final_dir: tmp.0.join("final"),
      review_dir: tmp.0.join("review"),
      exclude_dir: tmp.0.join("exclude"),
      errors_dir: None,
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
    // fourth folder added to one list cannot go missing from the other.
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

  /// A folder's row state, which unlike its `decision` has no second reading:
  /// `review/` is a state the `decision` column spells, not a status of its own.
  #[test]
  fn two_folders_are_one_status() {
    assert_eq!(Folder::Final.status(), Status::Placed);
    assert_eq!(Folder::Review.status(), Status::Placed);
    assert_eq!(Folder::Exclude.status(), Status::Excluded);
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
