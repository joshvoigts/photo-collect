use crate::decode;
use crate::progress::Beat;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Clone)]
pub struct Found {
  pub path: PathBuf,
  pub size: i64,
  pub mtime_ns: i64,
}

#[derive(Default)]
pub struct WalkResult {
  pub files: Vec<Found>,
  /// Paths the scan could not get past: a directory whose listing failed, and a
  /// file that was gone by the time it was stat'd. Sorted, and repeated paths
  /// collapsed — see [`walk_roots`].
  ///
  /// Any entry here means the scan is incomplete, and the caller must not trust it
  /// for deletions.
  pub unreadable: Vec<PathBuf>,
  /// Paths that are not valid UTF-8. The manifest keys rows by a `TEXT`
  /// path, and lossy-convert would let two different files collapse onto one
  /// key and overwrite each other's row, so these are skipped and reported.
  pub non_utf8: Vec<PathBuf>,
}

/// Collect photo files under every root, as one scan. The roots must not overlap
/// (the caller drops nested ones), and the result is sorted by path so a
/// multi-root run is as deterministic as a single-root one.
///
/// `unreadable` is sorted and deduplicated here rather than inside [`walk`], and
/// both halves are about the same warning line. A directory whose entries each
/// fail to stat pushes *itself* once per entry, so one flaky folder on a share is
/// five hundred unreadable paths and a run that says so; collapsing them is what
/// keeps that count the number of broken places rather than the number of failed
/// syscalls. Sorting is the reason the five paths printed under the warning are
/// the same five next time, which every other listing in this tool already
/// promises and this one did not.
///
/// One beat spans the whole scan, so several roots pace as one pass rather than each
/// restarting the clock.
pub fn walk_roots(roots: &[PathBuf]) -> WalkResult {
  let beat = Beat::counting("scanning", "photo");
  let mut out = WalkResult::default();
  for root in roots {
    let found = walk(root, &beat);
    out.files.extend(found.files);
    out.unreadable.extend(found.unreadable);
    out.non_utf8.extend(found.non_utf8);
  }
  out.files.sort_by(|a, b| a.path.cmp(&b.path));
  // Both lists are small whenever anything is right with the sources, so the
  // ordering costs nothing on the path that matters — unlike `files`, which is
  // sorted once here and would otherwise be sorted once per root for nothing.
  out.unreadable.sort();
  out.unreadable.dedup();
  out
}

/// Collect photo files under `root`, recursively. Hidden files and directories
/// are skipped; symlinks are never followed (they can loop, and on network
/// mounts they usually point somewhere we should not crawl).
///
/// Nothing here is fatal. A file deleted between `readdir` and `stat` is
/// ordinary on a network share, and aborting a 75k-photo scan over it would
/// throw away everything already done; such entries land in `unreadable`, which
/// also tells the caller to hold off on recording deletions.
///
/// Not sorted, and unreadable paths are not collapsed: [`walk_roots`] does both
/// over the whole scan, which is the only order anything reads.
fn walk(root: &Path, beat: &Beat) -> WalkResult {
  let mut files = Vec::new();
  let mut unreadable = Vec::new();
  let mut non_utf8 = Vec::new();
  let mut stack = vec![root.to_path_buf()];
  while let Some(dir) = stack.pop() {
    let entries = match std::fs::read_dir(&dir) {
      Ok(e) => e,
      Err(_) => {
        unreadable.push(dir);
        continue;
      }
    };
    for entry in entries {
      let entry = match entry {
        Ok(e) => e,
        Err(_) => {
          unreadable.push(dir.clone());
          continue;
        }
      };
      let ft = match entry.file_type() {
        Ok(t) => t,
        Err(_) => {
          unreadable.push(dir.clone());
          continue;
        }
      };
      let path = entry.path();
      if path.to_str().is_none() {
        non_utf8.push(path);
        continue;
      }
      let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
      if name.starts_with('.') {
        continue;
      }
      if ft.is_dir() {
        stack.push(path);
      } else if ft.is_file()
        && decode::format_for_ext(&path).is_some()
      {
        let md = match entry.metadata() {
          Ok(md) => md,
          Err(_) => {
            unreadable.push(path);
            continue;
          }
        };
        let size = md.len() as i64;
        let mtime_ns = md
          .modified()
          .ok()
          .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
          .map(|d| d.as_nanos() as i64)
          .unwrap_or(0);
        files.push(Found {
          path,
          size,
          mtime_ns,
        });
        // The folder is named so a run that goes quiet leaves a line saying where
        // it was last, which is where a search for the wedge starts.
        beat.tick(Some(&dir));
      }
    }
  }
  WalkResult {
    files,
    unreadable,
    non_utf8,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::atomic::{AtomicUsize, Ordering};

  static NEXT: AtomicUsize = AtomicUsize::new(0);

  struct TempDir(PathBuf);

  impl TempDir {
    fn new(tag: &str) -> Self {
      let p = std::env::temp_dir().join(format!(
        "photo-collect-{}-{}-{}",
        tag,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
      ));
      std::fs::create_dir_all(&p).unwrap();
      Self(p)
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  #[test]
  fn collects_photos_and_skips_junk() {
    let dir = TempDir::new("walk");
    let root = &dir.0;
    std::fs::write(root.join("a.jpg"), b"xx").unwrap();
    std::fs::write(root.join("B.HEIC"), b"xx").unwrap(); // uppercase extension
    std::fs::write(root.join("c.txt"), b"xx").unwrap();
    std::fs::write(root.join("noext"), b"xx").unwrap();
    std::fs::create_dir(root.join(".hidden")).unwrap();
    std::fs::write(root.join(".hidden/d.jpg"), b"xx").unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/e.cr2"), b"xxxx").unwrap();
    std::fs::write(root.join("sub/.f.png"), b"xx").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
      root.join("a.jpg"),
      root.join("link.jpg"),
    )
    .unwrap();

    let res = walk_roots(std::slice::from_ref(root));
    assert!(res.unreadable.is_empty());
    let names: Vec<String> = res
      .files
      .iter()
      .map(|f| {
        f.path.file_name().unwrap().to_string_lossy().into_owned()
      })
      .collect();
    assert_eq!(
      names,
      vec![
        "B.HEIC".to_string(),
        "a.jpg".to_string(),
        "e.cr2".to_string()
      ]
    );
    // sorted by full path: sub/e.cr2 vs top-level files...
    assert_eq!(res.files[0].path, root.join("B.HEIC"));
    assert!(res.files.iter().all(|f| f.size == 2 || f.size == 4));
    #[cfg(unix)]
    assert!(!names.iter().any(|n| n == "link.jpg"));
  }

  #[test]
  fn missing_root_is_unreadable_not_empty() {
    let dir = TempDir::new("walk-missing");
    let res = walk_roots(&[dir.0.join("nope")]);
    assert!(res.files.is_empty());
    assert_eq!(res.unreadable.len(), 1);
  }

  /// `walk_roots`' contract on `unreadable`: sorted, and one entry per path.
  ///
  /// The shape this is for — one folder whose 500 entries each fail to stat, pushing
  /// *the folder itself* 500 times — needs a share that blinks mid-listing, which no
  /// test can arrange on demand. What is checkable here is the guarantee the warning
  /// line is written against, and it is checked at both ends: the same unreadable
  /// path never appears twice, and the order does not depend on the order the roots
  /// were handed in. The count in `pipeline`'s warning and the five paths printed
  /// under it are both read off this list.
  #[test]
  fn unreadable_paths_are_sorted_and_collapsed() {
    let dir = TempDir::new("walk-unreadable");
    let a = dir.0.join("a-missing");
    let b = dir.0.join("b-missing");

    let res = walk_roots(&[a.clone(), b.clone()]);
    assert_eq!(
      res.unreadable,
      vec![a.clone(), b.clone()],
      "both broken places, in path order"
    );

    let res = walk_roots(&[b.clone(), a.clone()]);
    assert_eq!(
      res.unreadable,
      vec![a.clone(), b.clone()],
      "the same list, because the roots came in the other order"
    );

    let res = walk_roots(&[a.clone(), a.clone()]);
    assert_eq!(
      res.unreadable,
      vec![a],
      "and one entry per path, however many roots reach it"
    );
  }

  /// A path we cannot losslessly turn into a string would collide with
  /// another such path on the manifest's unique key, so it must be reported
  /// rather than ingested.
  ///
  /// macOS cannot build the fixture at all: APFS refuses a filename that is not
  /// UTF-8 with `EILSEQ` (`Illegal byte sequence`). The rule is still the right one
  /// on the Unix filesystems that allow such names, so the test stays there.
  #[cfg(all(unix, not(target_os = "macos")))]
  #[test]
  fn non_utf8_paths_are_skipped_and_reported() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = TempDir::new("walk-nonutf8");
    std::fs::write(dir.0.join("ok.jpg"), b"xx").unwrap();
    // "café.jpg" with a lone 0xe9 byte, invalid as UTF-8.
    let weird = dir.0.join(OsStr::from_bytes(b"caf\xe9.jpg"));
    std::fs::write(&weird, b"xx").unwrap();

    let res = walk_roots(&[dir.0.clone()]);
    assert!(res.unreadable.is_empty());
    assert_eq!(res.non_utf8, vec![weird]);
    let names: Vec<String> = res
      .files
      .iter()
      .map(|f| {
        f.path.file_name().unwrap().to_string_lossy().into_owned()
      })
      .collect();
    assert_eq!(names, vec!["ok.jpg".to_string()]);
  }
}
