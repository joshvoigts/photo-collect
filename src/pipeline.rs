use crate::config::{Config, NearPolicy};
use crate::decide::{self, Decision};
use crate::decode;
use crate::decode::Format;
use crate::manifest::{
    HashIndex, Manifest, Record, STATUS_DUP_EXACT, STATUS_DUP_NEAR, STATUS_ERROR, STATUS_GONE,
    STATUS_PLACED, STATUS_UNSUPPORTED,
};
use crate::naming;
use crate::phash;
use crate::walk::{self, Found};
use anyhow::{bail, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ureq::Agent;

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub retry_errors: bool,
    pub dry_run: bool,
    pub no_decide: bool,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub scanned: usize,
    pub todo: usize,
    pub gone: usize,
    pub placed: usize,
    pub dup_exact: usize,
    pub dup_near: usize,
    pub keep: usize,
    pub review: usize,
    pub exclude: usize,
    pub errors: usize,
    /// Failures that left a JPEG behind in the errors folder.
    pub error_jpegs: usize,
}

#[derive(Default)]
struct Counters {
    placed: AtomicUsize,
    dup_exact: AtomicUsize,
    dup_near: AtomicUsize,
    keep: AtomicUsize,
    review: AtomicUsize,
    exclude: AtomicUsize,
    errors: AtomicUsize,
    error_jpegs: AtomicUsize,
}

/// A failed attempt. `kept` is set when the photo was already converted: its
/// JPEG goes to the errors folder so a human can look at what the server choked
/// on, and the manifest row points at it so the next good attempt clears it.
struct AttemptFailed {
    error: anyhow::Error,
    kept: Option<PathBuf>,
}

impl From<anyhow::Error> for AttemptFailed {
    fn from(error: anyhow::Error) -> Self {
        Self { error, kept: None }
    }
}

struct Ctx<'a> {
    cfg: &'a Config,
    manifest: &'a Manifest,
    index: &'a Mutex<HashIndex>,
    agent: &'a Agent,
    counters: &'a Counters,
    final_dir: &'a Path,
    review_dir: &'a Path,
    /// Absent when `[paths].errors` is unset; failures then leave no file.
    errors_dir: Option<&'a Path>,
    /// Output names handed out this run, so two workers cannot both settle on
    /// the same name and overwrite each other.
    claimed: &'a Mutex<HashSet<String>>,
    no_decide: bool,
}

pub fn run(cfg: &Config, opts: Options, state_path: &Path) -> Result<Summary> {
    cfg.validate()?;
    let source = cfg
        .paths
        .source
        .as_ref()
        .context("no source directory: set [paths].source or pass --source")?
        .clone();
    let final_dir = cfg
        .paths
        .final_dir
        .as_ref()
        .context("no final directory: set [paths].final or pass --final")?
        .clone();
    let review_dir = cfg
        .paths
        .review
        .as_ref()
        .context("no review directory: set [paths].review or pass --review")?
        .clone();

    if !source.exists() {
        bail!(
            "source does not exist: {} (an unmounted SMB share looks like this; refusing to guess)",
            source.display()
        );
    }
    // The manifest keys rows by these paths and `mark_gone` matches on the
    // source prefix, so `--source photos` and `--source ./photos` have to mean
    // the same files.
    let source = std::fs::canonicalize(&source).unwrap_or(source);
    if !opts.no_decide && cfg.model.url.is_none() {
        bail!("no model server: set [model].url or pass --server, or use --no-decide");
    }

    let manifest = Manifest::open(state_path)?;
    let walked = walk::walk(&source);
    if !walked.unreadable.is_empty() {
        eprintln!(
            "warning: {} directories could not be read (incomplete scan; deletions will not be recorded)",
            walked.unreadable.len()
        );
        for d in walked.unreadable.iter().take(5) {
            eprintln!("  unreadable: {}", d.display());
        }
    }
    if !walked.non_utf8.is_empty() {
        eprintln!(
            "warning: {} files have names that are not valid UTF-8 and were skipped (rows are keyed by path text)",
            walked.non_utf8.len()
        );
        for p in walked.non_utf8.iter().take(5) {
            eprintln!("  skipped: {}", p.display());
        }
    }

    let mut todo = Vec::new();
    let mut seen: Vec<String> = Vec::with_capacity(walked.files.len());
    // Move files out of the walk: cloning a &Found clones the reference, which
    // would borrow walked.files into the 'static worker closures.
    for f in walked.files {
        let key = f.path.to_string_lossy().into_owned();
        let row = manifest.get(&key)?;
        let process = needs_processing(row.as_ref(), &f, opts);
        seen.push(key);
        if process {
            todo.push(f);
        }
    }

    let mut summary = Summary {
        scanned: seen.len(),
        todo: todo.len(),
        ..Default::default()
    };

    if opts.dry_run {
        println!(
            "scanned {} photos, {} to process",
            summary.scanned, summary.todo
        );
        return Ok(summary);
    }
    if todo.is_empty() {
        println!("nothing to do");
        return Ok(summary);
    }

    // Only trust deletions when the scan was complete.
    if walked.unreadable.is_empty() {
        summary.gone = manifest.mark_gone(&source.to_string_lossy(), &seen)?;
    }

    std::fs::create_dir_all(&final_dir)?;
    std::fs::create_dir_all(&review_dir)?;
    let final_dir = std::fs::canonicalize(&final_dir).unwrap_or(final_dir);
    let review_dir = std::fs::canonicalize(&review_dir).unwrap_or(review_dir);
    // A killed run leaves `.part` files behind. They are ours and are never
    // valid output, so clear them out before writing anything new.
    sweep_parts(&final_dir);
    sweep_parts(&review_dir);
    // Optional: without an errors folder a failure leaves only a manifest row.
    let errors_dir = match cfg.paths.errors.clone() {
        Some(dir) => {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
            sweep_parts(&dir);
            Some(dir)
        }
        None => None,
    };

    let index = Arc::new(Mutex::new(manifest.load_hashes()?));
    let manifest = Arc::new(manifest);
    let counters = Arc::new(Counters::default());
    let done = Arc::new(AtomicUsize::new(0));
    let claimed = Arc::new(Mutex::new(HashSet::new()));

    // Connect and body timeouts, not just connect: without a body timeout one
    // stalled inference server parks a worker forever. Statuses are handled by
    // `decide` so the server's own error text reaches the operator.
    let agent = Agent::new_with_config(
        Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_send_body(Some(Duration::from_secs(60)))
            .timeout_recv_response(Some(Duration::from_secs(300)))
            .timeout_recv_body(Some(Duration::from_secs(300)))
            .build(),
    );

    let workers = cfg.workers.count.filter(|n| *n > 0).unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    });
    let total = todo.len();
    // Workers pull the next file from a shared queue. A std mpsc receiver
    // cannot be shared, and dynamic pulling beats static chunking when one
    // worker draws a handful of large RAWs.
    let queue = Arc::new(Mutex::new(todo));

    let mut handles = Vec::new();
    for _ in 0..workers {
        let queue = Arc::clone(&queue);
        let index = Arc::clone(&index);
        let manifest = Arc::clone(&manifest);
        let counters = Arc::clone(&counters);
        let done = Arc::clone(&done);
        let claimed = Arc::clone(&claimed);
        let cfg = cfg.clone();
        let agent = agent.clone();
        let final_dir = final_dir.clone();
        let review_dir = review_dir.clone();
        let errors_dir = errors_dir.clone();
        handles.push(std::thread::spawn(move || {
            let ctx = Ctx {
                cfg: &cfg,
                manifest: &manifest,
                index: &index,
                agent: &agent,
                counters: &counters,
                final_dir: &final_dir,
                review_dir: &review_dir,
                errors_dir: errors_dir.as_deref(),
                claimed: &claimed,
                no_decide: opts.no_decide,
            };
            loop {
                let next = queue.lock().unwrap_or_else(|e| e.into_inner()).pop();
                let Some(f) = next else { break };
                process_file(&f, &ctx);
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_multiple_of(100) || n == total {
                    println!(
                        "[{n}/{total}] placed={} dup_exact={} dup_near={} keep={} review={} exclude={} errors={}",
                        counters.placed.load(Ordering::Relaxed),
                        counters.dup_exact.load(Ordering::Relaxed),
                        counters.dup_near.load(Ordering::Relaxed),
                        counters.keep.load(Ordering::Relaxed),
                        counters.review.load(Ordering::Relaxed),
                        counters.exclude.load(Ordering::Relaxed),
                        counters.errors.load(Ordering::Relaxed),
                    );
                }
            }
        }));
    }
    for h in handles {
        h.join()
            .map_err(|_| anyhow::anyhow!("worker thread panicked"))?;
    }

    summary.placed = counters.placed.load(Ordering::Relaxed);
    summary.dup_exact = counters.dup_exact.load(Ordering::Relaxed);
    summary.dup_near = counters.dup_near.load(Ordering::Relaxed);
    summary.keep = counters.keep.load(Ordering::Relaxed);
    summary.review = counters.review.load(Ordering::Relaxed);
    summary.exclude = counters.exclude.load(Ordering::Relaxed);
    summary.errors = counters.errors.load(Ordering::Relaxed);
    summary.error_jpegs = counters.error_jpegs.load(Ordering::Relaxed);
    Ok(summary)
}

/// Decide whether a found file needs (re)processing, given its manifest row.
fn needs_processing(row: Option<&Record>, f: &Found, opts: Options) -> bool {
    match row {
        None => true,
        // Size or mtime changed: reprocess.
        Some(r) if r.size != f.size || r.mtime_ns != f.mtime_ns => true,
        Some(r) => match r.status.as_str() {
            STATUS_ERROR => opts.retry_errors,
            // gone means it reappeared.
            STATUS_GONE => true,
            // A build without HEIC recorded those files as unsupported; once
            // the feature is compiled in they are worth another attempt. With
            // it still off, retrying would only repeat the same outcome.
            STATUS_UNSUPPORTED => heic_supported(),
            // Placed but never decided came from a --no-decide pass: a run that
            // does have a model should finish the job instead of skipping it.
            // Either way, a row whose JPEG is no longer on disk is worth doing
            // again: outputs get moved or deleted by hand, and the manifest has
            // no other way to notice, since "placed" is otherwise terminal.
            STATUS_PLACED => (r.decision.is_none() && !opts.no_decide) || output_missing(r),
            // Exact and near duplicates stay as they are.
            _ => false,
        },
    }
}

/// The manifest says this photo was placed, but the file is not there. Statting
/// each placed row on every run is the price of trusting the disk over the
/// database, and it is a cheap price.
fn output_missing(r: &Record) -> bool {
    r.out_path
        .as_deref()
        .is_some_and(|p| !Path::new(p).exists())
}

/// Remove `.part` files a killed run left in an output folder.
fn sweep_parts(dir: &Path) {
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

fn process_file(f: &Found, ctx: &Ctx<'_>) {
    let key = f.path.to_string_lossy().into_owned();
    if let Err(fail) = try_process(f, ctx, &key) {
        ctx.counters.errors.fetch_add(1, Ordering::Relaxed);
        // Give back the place this photo reserved in the dedup index. Leaving
        // it there means every later copy is recorded as a duplicate of a file
        // that was never placed — and "duplicate" is terminal, so one inference
        // error would lose a whole burst for good.
        {
            let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
            idx.sha.retain(|_, path| *path != key);
            idx.near.retain(|(_, path)| *path != key);
        }
        if fail.kept.is_some() {
            ctx.counters.error_jpegs.fetch_add(1, Ordering::Relaxed);
        }
        let rec = Record {
            src_path: key.clone(),
            size: f.size,
            mtime_ns: f.mtime_ns,
            status: STATUS_ERROR.into(),
            error: Some(format!("{:#}", fail.error)),
            // Set only for the copy in the errors folder; `mark_error` leaves
            // an existing output path alone otherwise, because that file is
            // still on disk.
            out_path: fail.kept.map(|p| p.to_string_lossy().into_owned()),
            ..Default::default()
        };
        // This updates status and error: the hashes and output path from an
        // earlier success still describe a file that exists on disk.
        if let Err(me) = ctx.manifest.mark_error(&rec) {
            eprintln!("manifest write failed for {}: {me:#}", f.path.display());
        }
        eprintln!("error processing {}: {:#}", f.path.display(), fail.error);
    }
}

/// Lowercase hex. `sha2` 0.11's digest is a plain byte array with no `LowerHex`,
/// and a two-push loop beats a `hex` dependency for one 32-byte digest.
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// One file, start to finish. The output from a previous ingest is removed only
/// after this attempt succeeds; deleting it up front would mean a transient
/// failure (a share that blinked, a server that is down) costs us a photo we
/// already had.
fn try_process(f: &Found, ctx: &Ctx<'_>, key: &str) -> Result<Option<PathBuf>, AttemptFailed> {
    // Take the row's output path only if the file is still there. A path whose
    // file is gone is why this photo is being processed again at all, and
    // treating it as a live output would leave the new JPEG unreachable.
    let previous = ctx
        .manifest
        .get(key)?
        .and_then(|r| r.out_path)
        .filter(|p| Path::new(p).exists());
    let placed = process_one(f, ctx, key, previous.as_deref())?;
    if let Some(old) = &previous {
        if placed.as_deref() != Some(Path::new(old)) {
            let _ = std::fs::remove_file(old);
        }
    }
    Ok(placed)
}

/// `previous` is a live output an earlier run placed for this photo, if any; it
/// is ours to reuse as an output name. Returns the path written, or `None` when
/// the file produced no output (duplicate or unsupported format).
fn process_one(
    f: &Found,
    ctx: &Ctx<'_>,
    key: &str,
    previous: Option<&str>,
) -> Result<Option<PathBuf>, AttemptFailed> {
    let format = decode::format_for_ext(&f.path).context("unrecognized photo format")?;

    // HEIC without the feature compiled in: record and move on, before reading
    // and hashing a file we are about to skip.
    if format == Format::Heic && !heic_supported() {
        let rec = Record {
            src_path: key.into(),
            size: f.size,
            mtime_ns: f.mtime_ns,
            status: STATUS_UNSUPPORTED.into(),
            ..Default::default()
        };
        ctx.manifest.upsert(&rec)?;
        return Ok(None);
    }

    let bytes = std::fs::read(&f.path).with_context(|| format!("reading {}", f.path.display()))?;
    let sha = hex(&Sha256::digest(&bytes));

    // Exact-duplicate check. The hash is reserved under the lock so two
    // workers can never both claim the same bytes. The index has an entry for
    // this photo too — being seen before is why it is being reprocessed — so a
    // photo must not be reported as a duplicate of itself.
    let exact_of = {
        let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
        idx.sha
            .insert(sha.clone(), key.to_string())
            .filter(|other| other != key)
    };
    if let Some(other) = exact_of {
        let rec = Record {
            src_path: key.into(),
            size: f.size,
            mtime_ns: f.mtime_ns,
            sha256: Some(sha),
            status: STATUS_DUP_EXACT.into(),
            near_of: Some(other),
            ..Default::default()
        };
        ctx.manifest.upsert(&rec)?;
        ctx.counters.dup_exact.fetch_add(1, Ordering::Relaxed);
        return Ok(None);
    }

    let decoded = decode::decode(&f.path, &bytes, ctx.cfg.output.long_side)?;
    let img = decoded.image;
    let h = phash::phash(&img);
    let phash_hex = format!("{h:016x}");

    // Near-duplicate check, atomic with inserting ourselves.
    let near = {
        let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
        let best = idx
            .near
            .iter()
            .filter(|(_, other)| other != key)
            .map(|(p, s)| (phash::hamming(h, *p), s.clone()))
            .min_by_key(|(d, _)| *d);
        // Replace this photo's own entry rather than adding another one: a
        // reprocess would otherwise grow the index by one hash per run.
        idx.near.retain(|(_, other)| other != key);
        idx.near.push((h, key.to_string()));
        best.filter(|(d, _)| (*d as u64) <= ctx.cfg.dedup.near_threshold as u64)
    };
    if let Some((dist, src)) = &near {
        if ctx.cfg.dedup.near == NearPolicy::Skip {
            let rec = Record {
                src_path: key.into(),
                size: f.size,
                mtime_ns: f.mtime_ns,
                sha256: Some(sha),
                phash: Some(phash_hex),
                format: Some(format.as_str().into()),
                taken_at: None,
                status: STATUS_DUP_NEAR.into(),
                decision: None,
                p_keep: None,
                p_sensitive: None,
                p_blur: None,
                near_of: Some(src.clone()),
                near_dist: Some(*dist as i64),
                out_path: None,
                out_bytes: 0,
                error: None,
            };
            ctx.manifest.upsert(&rec)?;
            ctx.counters.dup_near.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        // NearPolicy::Keep falls through; the near-duplicate is placed like
        // any other photo and flagged in its row.
    }

    let jpeg = encode_jpeg(img, ctx.cfg.output.quality)?;

    let stamp = naming::stamp(
        decoded
            .exif_date
            .as_deref()
            .and_then(naming::normalize_exif),
        f.mtime_ns,
    );
    let stem = naming::output_stem(&stamp, h);
    let taken_at = format!("{}-{}", stamp.0, stamp.1);

    let (decision, probs) = if ctx.no_decide {
        (None, None)
    } else {
        let url = ctx
            .cfg
            .model
            .url
            .as_deref()
            .context("no model server configured")?;
        let p = match decide::ask(ctx.agent, url, &ctx.cfg.model.name, &jpeg) {
            Ok(p) => p,
            Err(error) => {
                // The conversion worked and only the decision failed, so keep
                // what we have: a human can open the JPEG the server choked on
                // instead of looking at an error string. A photo that already
                // has an output has something to look at, so no second copy.
                let kept = match (ctx.errors_dir, previous) {
                    (Some(dir), None) => write_output(dir, None, &stem, &jpeg, ctx.claimed).ok(),
                    _ => None,
                };
                return Err(AttemptFailed { error, kept });
            }
        };
        let d = decide::classify(
            p,
            ctx.cfg.model.review_lo,
            ctx.cfg.model.review_hi,
            ctx.cfg.model.keep_threshold,
        );
        (Some(d), Some(p))
    };

    let dir = match decision {
        Some(Decision::Keep) => ctx.final_dir,
        // Excluded, unsure, and undecided all wait for a human. Undecided means
        // a --no-decide pass got here; the next run with a model configured
        // reprocesses it (see `needs_processing`).
        _ => ctx.review_dir,
    };
    let out_path = write_output(dir, previous, &stem, &jpeg, ctx.claimed)?;
    let out_bytes = jpeg.len() as i64;

    let rec = Record {
        src_path: key.into(),
        size: f.size,
        mtime_ns: f.mtime_ns,
        sha256: Some(sha),
        phash: Some(phash_hex),
        format: Some(format.as_str().into()),
        taken_at: Some(taken_at),
        status: STATUS_PLACED.into(),
        decision: decision.map(|d| d.as_str().to_string()),
        p_keep: probs.map(|p| p.keep),
        p_sensitive: probs.map(|p| p.sensitive),
        p_blur: probs.map(|p| p.blur),
        near_of: near.as_ref().map(|(_, s)| s.clone()),
        near_dist: near.as_ref().map(|(d, _)| *d as i64),
        out_path: Some(out_path.to_string_lossy().into_owned()),
        out_bytes,
        error: None,
    };
    ctx.manifest.upsert(&rec)?;

    ctx.counters.placed.fetch_add(1, Ordering::Relaxed);
    match decision {
        Some(Decision::Keep) => {
            ctx.counters.keep.fetch_add(1, Ordering::Relaxed);
        }
        Some(Decision::Review) => {
            ctx.counters.review.fetch_add(1, Ordering::Relaxed);
        }
        Some(Decision::Exclude) => {
            ctx.counters.exclude.fetch_add(1, Ordering::Relaxed);
        }
        None => {}
    }
    Ok(Some(out_path))
}

fn encode_jpeg(img: RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(&img).context("JPEG encoding")?;
    Ok(buf)
}

/// Write `jpeg` into `dir` under a name nothing else owns and return its path.
/// The bytes land in a `.part` file first, so a killed run cannot leave a
/// half-written JPEG that looks like finished output.
fn write_output(
    dir: &Path,
    previous: Option<&str>,
    stem: &str,
    jpeg: &[u8],
    claimed: &Mutex<HashSet<String>>,
) -> Result<PathBuf> {
    let out_path = claim_output_name(dir, stem, previous, claimed);
    let tmp = out_path.with_extension("jpg.part");
    std::fs::write(&tmp, jpeg).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &out_path).with_context(|| format!("placing {}", out_path.display()))?;
    Ok(out_path)
}

/// Pick an output path that nothing else is using.
///
/// The name is the capture second plus 32 bits of perceptual hash, so two
/// near-duplicates photographed in the same second really can want the same
/// name — with `near = "keep"` they would rename over each other and leave two
/// manifest rows pointing at one file. `previous` is the name this source path
/// already owns (it gets reused rather than pushed to `-2`), and `claimed`
/// covers names handed out to other workers in this run.
fn claim_output_name(
    dir: &Path,
    stem: &str,
    previous: Option<&str>,
    claimed: &Mutex<HashSet<String>>,
) -> PathBuf {
    let mut claimed = claimed.lock().unwrap_or_else(|e| e.into_inner());
    let mut n = 1u32;
    loop {
        let name = naming::variant(stem, n);
        let path = dir.join(&name);
        let already_ours = previous.is_some_and(|old| old == path.as_os_str());
        if already_ours || (!claimed.contains(&name) && !path.exists()) {
            claimed.insert(name);
            return path;
        }
        n += 1;
    }
}

/// True when this build can decode HEIC files.
#[cfg(feature = "heic")]
fn heic_supported() -> bool {
    true
}

#[cfg(not(feature = "heic"))]
fn heic_supported() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Paths, Workers};

    /// A run with a model configured.
    const DECIDING: Options = Options {
        retry_errors: false,
        dry_run: false,
        no_decide: false,
    };
    const RETRYING: Options = Options {
        retry_errors: true,
        dry_run: false,
        no_decide: false,
    };
    const SKIPPING_DECISIONS: Options = Options {
        retry_errors: false,
        dry_run: false,
        no_decide: true,
    };

    fn found(size: i64, mtime: i64) -> Found {
        Found {
            path: "/x/a.jpg".into(),
            size,
            mtime_ns: mtime,
        }
    }

    fn row(status: &str, size: i64, mtime: i64) -> Record {
        Record {
            src_path: "/x/a.jpg".into(),
            size,
            mtime_ns: mtime,
            status: status.into(),
            ..Default::default()
        }
    }

    #[test]
    fn new_files_are_processed() {
        assert!(needs_processing(None, &found(1, 1), DECIDING));
    }

    #[test]
    fn unchanged_terminal_files_are_skipped() {
        for s in [STATUS_DUP_EXACT, STATUS_DUP_NEAR] {
            assert!(!needs_processing(
                Some(&row(s, 1, 1)),
                &found(1, 1),
                DECIDING
            ));
        }
    }

    #[test]
    fn errors_respect_the_flag() {
        assert!(!needs_processing(
            Some(&row(STATUS_ERROR, 1, 1)),
            &found(1, 1),
            DECIDING
        ));
        assert!(needs_processing(
            Some(&row(STATUS_ERROR, 1, 1)),
            &found(1, 1),
            RETRYING
        ));
    }

    #[test]
    fn changed_or_reappeared_files_are_reprocessed() {
        assert!(needs_processing(
            Some(&row(STATUS_PLACED, 2, 1)),
            &found(1, 1),
            DECIDING
        )); // size changed
        assert!(needs_processing(
            Some(&row(STATUS_PLACED, 1, 2)),
            &found(1, 1),
            DECIDING
        )); // mtime changed
        assert!(needs_processing(
            Some(&row(STATUS_GONE, 1, 1)),
            &found(1, 1),
            DECIDING
        )); // reappeared
    }

    /// A --no-decide pass leaves photos in the review folder with no decision.
    /// A later run that has a model has to finish them; otherwise they sit there
    /// forever, because the row otherwise looks terminal.
    #[test]
    fn undecided_photos_are_decided_by_a_later_run() {
        let mut placed = row(STATUS_PLACED, 1, 1);
        placed.decision = None;
        assert!(needs_processing(Some(&placed), &found(1, 1), DECIDING));
        // Without a model there is nothing to add, so do not churn the library.
        assert!(!needs_processing(
            Some(&placed),
            &found(1, 1),
            SKIPPING_DECISIONS
        ));
        // A decided photo stays decided.
        placed.decision = Some("keep".into());
        assert!(!needs_processing(Some(&placed), &found(1, 1), DECIDING));
    }

    /// A placed row whose output is still on disk is done; one whose output has
    /// gone missing is not, whatever the manifest remembers.
    #[test]
    fn a_placed_row_whose_output_is_gone_is_live_again() {
        let mut placed = row(STATUS_PLACED, 1, 1);
        placed.decision = Some("keep".into());
        placed.out_path = Some("/definitely/not/there/20101031-090053_230e1387.jpg".into());
        assert!(needs_processing(Some(&placed), &found(1, 1), DECIDING));
        // Even a --no-decide run restores a file that went missing.
        assert!(needs_processing(
            Some(&placed),
            &found(1, 1),
            SKIPPING_DECISIONS
        ));
        // With the file present the same row is left alone.
        placed.out_path = None;
        assert!(!needs_processing(Some(&placed), &found(1, 1), DECIDING));
    }

    /// Files recorded as unsupported by a build without HEIC should be retried
    /// once the feature is compiled in, and left alone while it is not.
    #[test]
    fn unsupported_files_are_retried_only_when_this_build_can_read_them() {
        assert_eq!(
            needs_processing(Some(&row(STATUS_UNSUPPORTED, 1, 1)), &found(1, 1), DECIDING),
            heic_supported()
        );
    }

    /// Write a 96x96 JPEG whose content depends on `mode`, so distinct modes
    /// produce perceptually distinct images.
    fn make_jpeg(path: &Path, mode: u8) {
        let (w, h) = (96u32, 96u32);
        let img = RgbImage::from_fn(w, h, |x, y| {
            match mode {
                0 => image::Rgb([((x * 255) / w) as u8, 40, 200]), // horizontal gradient
                _ => image::Rgb([((y * 255) / h) as u8, 40, 200]), // vertical gradient
            }
        });
        let mut buf = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut buf, 92);
        enc.encode_image(&img).unwrap();
        std::fs::write(path, buf).unwrap();
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("pc-e2e-{}-{}", std::process::id(), name));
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

    #[test]
    fn end_to_end_places_resizes_and_dedupes() {
        let src = TempDir::new("src");
        let fin = TempDir::new("fin");
        let rev = TempDir::new("rev");
        let state = TempDir::new("state");

        let s = src.0.join("s");
        let f = fin.0.join("f");
        let r = rev.0.join("r");
        std::fs::create_dir_all(&s).unwrap();

        make_jpeg(&s.join("a.jpg"), 0);
        make_jpeg(&s.join("b.jpg"), 0); // byte-identical to a.jpg -> dup_exact
        make_jpeg(&s.join("c.jpg"), 1); // distinct -> placed

        let mut cfg = Config {
            paths: Paths {
                source: Some(s.clone()),
                final_dir: Some(f.clone()),
                review: Some(r.clone()),
                errors: None,
            },
            ..Default::default()
        };
        cfg.output.long_side = 32; // force a resize from 96px
        let db = state.0.join("db.sqlite3");

        // The dry run must not populate the output dirs.
        std::fs::create_dir_all(&f).unwrap();
        std::fs::create_dir_all(&r).unwrap();

        // Dry run touches nothing.
        let dry = run(
            &cfg,
            Options {
                retry_errors: false,
                dry_run: true,
                no_decide: true,
            },
            &db,
        )
        .unwrap();
        assert_eq!(dry.scanned, 3);
        assert_eq!(dry.todo, 3);
        assert_eq!(dry.placed, 0);
        assert!(std::fs::read_dir(&f).unwrap().next().is_none());

        let summary = run(
            &cfg,
            Options {
                retry_errors: false,
                dry_run: false,
                no_decide: true,
            },
            &db,
        )
        .unwrap();
        assert_eq!(summary.scanned, 3);
        assert_eq!(summary.placed, 2, "a (or b) and c should be placed");
        assert_eq!(summary.dup_exact, 1, "the byte-identical copy is skipped");

        // Nothing was decided, so nothing belongs in the keeper folder: the two
        // converted photos wait in review/ until a run with a model decides.
        let placed: Vec<_> = std::fs::read_dir(&r)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(placed.len(), 2);
        assert!(
            std::fs::read_dir(&f).unwrap().next().is_none(),
            "final/ holds keepers only"
        );

        // Each output is resized so its long side is 32.
        for p in &placed {
            let bytes = std::fs::read(p).unwrap();
            let img = image::load_from_memory(&bytes).unwrap();
            assert_eq!(
                img.width().max(img.height()),
                32,
                "long side should be 32 for {}",
                p.display()
            );
        }

        // Re-running is a no-op: nothing new to process.
        let again = run(
            &cfg,
            Options {
                retry_errors: false,
                dry_run: false,
                no_decide: true,
            },
            &db,
        )
        .unwrap();
        assert_eq!(again.todo, 0, "second run should find nothing new");

        // Manifest reflects the outcome.
        let m = Manifest::open(&db).unwrap();
        assert_eq!(
            m.stats()
                .unwrap()
                .by_status
                .iter()
                .filter(|(k, _)| k == &STATUS_PLACED)
                .map(|(_, v)| *v)
                .sum::<i64>(),
            2
        );
        // Written bytes are counted, not the originals behind them.
        assert!(m.stats().unwrap().placed_out_bytes > 0);
    }

    struct Fixture {
        s: PathBuf,
        f: PathBuf,
        r: PathBuf,
        e: PathBuf,
        db: PathBuf,
        // Held so the folders survive the test body.
        _dirs: (TempDir, TempDir, TempDir, TempDir, TempDir),
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let src = TempDir::new(&format!("{tag}-src"));
            let fin = TempDir::new(&format!("{tag}-fin"));
            let rev = TempDir::new(&format!("{tag}-rev"));
            let err = TempDir::new(&format!("{tag}-err"));
            let state = TempDir::new(&format!("{tag}-state"));
            let s = src.0.join("s");
            let f = fin.0.join("f");
            let r = rev.0.join("r");
            let e = err.0.join("e");
            for d in [&s, &f, &r, &e] {
                std::fs::create_dir_all(d).unwrap();
            }
            Self {
                // `run` canonicalizes the source, and so must we to look rows up.
                s: std::fs::canonicalize(&s).unwrap(),
                f,
                r,
                e: std::fs::canonicalize(&e).unwrap(),
                db: state.0.join("db.sqlite3"),
                _dirs: (src, fin, rev, err, state),
            }
        }

        fn config(&self) -> Config {
            let mut cfg = Config {
                paths: Paths {
                    source: Some(self.s.clone()),
                    final_dir: Some(self.f.clone()),
                    review: Some(self.r.clone()),
                    errors: Some(self.e.clone()),
                },
                // One worker: the order files are handled in stops depending on
                // thread timing.
                workers: Workers { count: Some(1) },
                ..Default::default()
            };
            cfg.output.long_side = 32;
            cfg
        }
    }

    /// A photo that fails must give back its slot in the dedup index. If it
    /// keeps it, every later copy is recorded as a duplicate of a photo that was
    /// never placed — and "duplicate" is terminal, so a burst lost its first
    /// frame to one bad inference and then quietly lost the rest forever.
    #[test]
    fn a_failed_photo_does_not_swallow_the_photos_like_it() {
        let fx = Fixture::new("swallow");
        // Two byte-identical files that cannot be decoded, so both fail after
        // their content hash has already been reserved.
        std::fs::write(fx.s.join("a.jpg"), b"truncated download").unwrap();
        std::fs::write(fx.s.join("b.jpg"), b"truncated download").unwrap();
        let mut cfg = fx.config();
        cfg.model.url = Some("http://127.0.0.1:1".into());

        let summary = run(&cfg, DECIDING, &fx.db).unwrap();
        assert_eq!(summary.errors, 2, "both should be retried and fail");
        assert_eq!(
            summary.dup_exact, 0,
            "b must not be filed as a duplicate of a failure"
        );
        assert_eq!(summary.placed, 0);
        assert!(std::fs::read_dir(&fx.f).unwrap().next().is_none());
        assert!(std::fs::read_dir(&fx.r).unwrap().next().is_none());
        assert!(
            std::fs::read_dir(&fx.e).unwrap().next().is_none(),
            "files that cannot be decoded were never converted, so there is nothing to keep"
        );
    }

    /// A rerun that fails must not take away the JPEG the previous run placed.
    #[test]
    fn a_failed_rerun_keeps_the_previous_output() {
        let fx = Fixture::new("keepy");
        make_jpeg(&fx.s.join("a.jpg"), 0);
        run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();

        let m = Manifest::open(&fx.db).unwrap();
        let out = m
            .get(&fx.s.join("a.jpg").to_string_lossy())
            .unwrap()
            .expect("row for a.jpg")
            .out_path
            .expect("a.jpg was placed");
        assert!(Path::new(&out).exists());

        // Different bytes, so the file looks changed and gets reprocessed...
        std::fs::write(fx.s.join("a.jpg"), b"truncated download").unwrap();
        let mut cfg = fx.config();
        cfg.model.url = Some("http://127.0.0.1:1".into());
        let summary = run(&cfg, DECIDING, &fx.db).unwrap();

        assert_eq!(summary.errors, 1, "the changed file should be retried");
        assert!(
            Path::new(&out).exists(),
            "a failed rerun deleted the JPEG we already had: {out}"
        );
        // And the row still points at it, so it is not orphaned.
        let row = m
            .get(&fx.s.join("a.jpg").to_string_lossy())
            .unwrap()
            .unwrap();
        assert_eq!(row.status, STATUS_ERROR);
        assert_eq!(row.out_path.as_deref(), Some(out.as_str()));
        assert!(
            std::fs::read_dir(&fx.e).unwrap().next().is_none(),
            "the photo already has an output to look at; do not keep a second copy"
        );
    }

    /// A photo that converts but cannot be decided keeps its JPEG in the errors
    /// folder: a human can open the photo the server choked on instead of
    /// reading an error string. The row points at that copy, so the next
    /// attempt that gets further clears it away.
    #[test]
    fn a_failed_decision_keeps_the_jpeg_in_the_errors_folder() {
        let fx = Fixture::new("keepjpeg");
        make_jpeg(&fx.s.join("a.jpg"), 0);
        let mut cfg = fx.config();
        cfg.model.url = Some("http://127.0.0.1:1".into()); // nothing listens there

        let failed = run(&cfg, DECIDING, &fx.db).unwrap();
        assert_eq!(failed.errors, 1);
        assert_eq!(failed.error_jpegs, 1);

        let kept: Vec<PathBuf> = std::fs::read_dir(&fx.e)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1, "the converted JPEG is kept, not lost");
        image::load_from_memory(&std::fs::read(&kept[0]).unwrap())
            .expect("the kept file is a readable JPEG");

        let m = Manifest::open(&fx.db).unwrap();
        let key = fx.s.join("a.jpg").to_string_lossy().into_owned();
        let row = m.get(&key).unwrap().expect("row for a.jpg");
        assert_eq!(row.status, STATUS_ERROR);
        assert_eq!(
            row.out_path.as_deref(),
            kept[0].to_str(),
            "the row owns the kept copy, otherwise nobody can clean it up"
        );
        assert!(std::fs::read_dir(&fx.r).unwrap().next().is_none());

        // Retrying without the model gets the photo placed for real, and the
        // copy it was holding goes away.
        let retried = run(
            &cfg,
            Options {
                retry_errors: true,
                dry_run: false,
                no_decide: true,
            },
            &fx.db,
        )
        .unwrap();
        assert_eq!(retried.placed, 1);
        assert_eq!(std::fs::read_dir(&fx.r).unwrap().count(), 1);
        assert!(
            std::fs::read_dir(&fx.e).unwrap().next().is_none(),
            "the kept copy should be removed once the photo is placed"
        );
    }

    /// A placed photo whose JPEG was deleted or moved by hand is invisible to
    /// the manifest: "placed" is terminal, so without statting the output the
    /// file is gone for good and every run cheerfully reports nothing to do.
    #[test]
    fn a_vanished_output_is_placed_again() {
        let fx = Fixture::new("vanish");
        make_jpeg(&fx.s.join("a.jpg"), 0);
        assert_eq!(
            run(&fx.config(), SKIPPING_DECISIONS, &fx.db)
                .unwrap()
                .placed,
            1
        );

        let m = Manifest::open(&fx.db).unwrap();
        let key = fx.s.join("a.jpg").to_string_lossy().into_owned();
        let out = m.get(&key).unwrap().unwrap().out_path.unwrap();
        std::fs::remove_file(&out).unwrap();

        let again = run(&fx.config(), SKIPPING_DECISIONS, &fx.db).unwrap();
        assert_eq!(
            again.todo, 1,
            "the row is live again now that the file is gone"
        );
        assert_eq!(again.placed, 1);
        assert!(
            Path::new(&out).exists(),
            "the name it owns is reused: {out}"
        );
    }

    #[test]
    fn two_photos_cannot_claim_the_same_output_name() {
        let dir = TempDir::new("claim");
        let claimed = Mutex::new(HashSet::new());
        let stem = "20240714-143022_a1b2c3d4";

        let first = claim_output_name(&dir.0, stem, None, &claimed);
        std::fs::write(&first, b"x").unwrap();
        let second = claim_output_name(&dir.0, stem, None, &claimed);
        assert_ne!(first, second, "the first name is taken");
        assert_eq!(
            second.file_name().unwrap().to_string_lossy(),
            "20240714-143022_a1b2c3d4-2.jpg"
        );
        // A photo that is reprocessing itself reuses the name it already owns.
        let reused = claim_output_name(&dir.0, stem, Some(&first.to_string_lossy()), &claimed);
        assert_eq!(reused, first);
    }

    #[test]
    fn sweep_removes_only_partial_files() {
        let dir = TempDir::new("sweep");
        let partial = dir.0.join("20240714-143022_deadbeef.jpg.part");
        let keeper = dir.0.join("keeper.jpg");
        std::fs::write(&partial, b"half a file").unwrap();
        std::fs::write(&keeper, b"a whole file").unwrap();

        sweep_parts(&dir.0);

        assert!(!partial.exists(), "a killed run's leftovers are cleared");
        assert!(keeper.exists(), "finished output is untouched");
    }
}
