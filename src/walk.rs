use crate::decode;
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
    /// Directories we could not read, and entries we could not stat. Any entry
    /// here means the scan is incomplete, and the caller must not trust it for
    /// deletions.
    pub unreadable: Vec<PathBuf>,
    /// Paths that are not valid UTF-8. The manifest keys rows by a `TEXT`
    /// path, and lossy-convert would let two different files collapse onto one
    /// key and overwrite each other's row, so these are skipped and reported.
    pub non_utf8: Vec<PathBuf>,
}

/// Recursively collect photo files under every root, as one scan. The roots
/// must not overlap (the caller drops nested ones), and the result is sorted by
/// path so a multi-root run is as deterministic as a single-root one.
pub fn walk_roots(roots: &[PathBuf]) -> WalkResult {
    let mut out = WalkResult::default();
    for root in roots {
        let found = walk(root);
        out.files.extend(found.files);
        out.unreadable.extend(found.unreadable);
        out.non_utf8.extend(found.non_utf8);
    }
    out.files.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Recursively collect photo files under `root`. Hidden files and directories
/// are skipped; symlinks are never followed (they can loop, and on network
/// mounts they usually point somewhere we should not crawl).
///
/// Nothing here is fatal. A file deleted between `readdir` and `stat` is
/// ordinary on a network share, and aborting a 75k-photo scan over it would
/// throw away everything already done; such entries land in `unreadable`, which
/// also tells the caller to hold off on recording deletions.
pub fn walk(root: &Path) -> WalkResult {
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
            } else if ft.is_file() && decode::format_for_ext(&path).is_some() {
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
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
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
        std::os::unix::fs::symlink(root.join("a.jpg"), root.join("link.jpg")).unwrap();

        let res = walk(root);
        assert!(res.unreadable.is_empty());
        let names: Vec<String> = res
            .files
            .iter()
            .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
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
        let res = walk(&dir.0.join("nope"));
        assert!(res.files.is_empty());
        assert_eq!(res.unreadable.len(), 1);
    }

    /// A path we cannot losslessly turn into a string would collide with
    /// another such path on the manifest's unique key, so it must be reported
    /// rather than ingested.
    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_skipped_and_reported() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = TempDir::new("walk-nonutf8");
        std::fs::write(dir.0.join("ok.jpg"), b"xx").unwrap();
        // "café.jpg" with a lone 0xe9 byte, invalid as UTF-8.
        let weird = dir.0.join(OsStr::from_bytes(b"caf\xe9.jpg"));
        std::fs::write(&weird, b"xx").unwrap();

        let res = walk(&dir.0);
        assert!(res.unreadable.is_empty());
        assert_eq!(res.non_utf8, vec![weird]);
        let names: Vec<String> = res
            .files
            .iter()
            .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["ok.jpg".to_string()]);
    }
}
