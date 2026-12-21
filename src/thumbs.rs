//! `thumbs/`: one small JPEG per photo, for a wall of them.
//!
//! The point is another program. A tile that is a full keeper scaled down in the
//! browser works exactly as long as the wall is the handful of photos a display has
//! already fetched, and stops working the moment anyone wants to see more than six.
//!
//! **A cache, and nothing else** — derived from a keeper, read back into no decision,
//! so deleting the folder loses only the decode the next run pays to refill it. Five
//! rules follow, each with the test that holds it down:
//!
//! - **Contained, never cropped** — [`crate::decode::fit`] is the whole resize, so a
//!   tile's picture edges are the photo's. `a_thumbnail_fits_and_never_crops`.
//! - **Upright in its pixels, and silent about it** — the turn a phone recorded is in
//!   the samples, and a thumbnail carries no `Orientation` tag for a viewer to disagree
//!   about. `a_thumbnail_is_upright_in_its_pixels_and_says_nothing`.
//! - **Made at the encode, not at the stamp** — the thumbnail belongs to the image, so
//!   it is produced where the image is, and a packet rewrite cannot reach it.
//!   `rewriting_a_packet_leaves_the_thumbnails_alone`.
//! - **A hole is filled** — [`fill`] runs at the end of every ingest, and absence here
//!   is a hole to fill rather than, as it is for the two record folders, a fact to
//!   distrust. `a_deleted_thumbnail_is_made_and_the_next_run_makes_none`.
//! - **An orphan is left alone** — a photo that leaves `final/` keeps its thumbnail,
//!   which is what makes the rescue free and the hide cost nothing.
//!   `a_keeper_that_leaves_the_library_keeps_its_thumbnail`.
//!
//! And **the folder is the verdict, and the verdict is not the cache's business.** Both
//! `final/` and `exclude/` get a tile, under one name, because a tile belongs to the
//! photograph and not to what a model or a person said about it. Which of the two a
//! photo stands in decides whether a display may *see* it, and that decision is made by
//! the reader: `photo-frame` answers `/thumbs/<name>` only for a photo its own scan of
//! `final/` handed out. So the cache is complete and the gate is a fact about a listing,
//! not about the shape of the folder.
//!
//! And **nothing here is allowed to cost a photo**, with the two ways that could go
//! wrong answered apart: a keeper that will not decode is printed with its own name
//! and the pass moves to the next one, while a folder that will not receive a
//! thumbnail is printed *once* and the [`Sink`] switches itself off for the rest of
//! the run. The same bargain [`crate::pipeline::stamped`] strikes with the provenance
//! packet, and the reason one truncated file in `final/` cannot cost forty thousand
//! tiles. [Why the folder is not a `Folder`, and the rest](../docs/internals.md#thumbs).

use crate::config::{Config, Thumbs};
use crate::decode;
use crate::dirs::{sweep_parts, Dirs};
use crate::pipeline::encode_jpeg;
use crate::progress::Beat;
use anyhow::{Context, Result};
use image::RgbImage;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// The thumbnail belonging to a keeper: the keeper's own stem with `.jpg` on the
/// end, in `thumbs/`.
///
/// The name *is* the mapping, which is the whole reason it is a copy rather than
/// something derived. A rename carries, a move carries, and a program that has a
/// keeper and a directory listing can find its thumbnail with a string comparison —
/// no database, no sidecar, nothing this tool has to be part of.
///
/// **The stem rather than the whole file name, because a thumbnail is always a
/// JPEG.** For every keeper this tool writes the two spellings are the same string —
/// `naming` puts `.jpg` on everything — and the difference shows up only for a keeper
/// somebody else dropped into `final/` or `exclude/`. The reason the rule matters is
/// the one on the other side: `photo-frame` asks for `<stem>.jpg` whatever the keeper's
/// own extension (`library::thumb_name`), so a tile written under the keeper's unchanged
/// name would be JPEG bytes standing under a `.png` name. [`fill`] walks JPEGs and
/// nothing else (`jpegs()` is a rebuild concern, not a walker for every format), so such
/// a keeper's tile is one the frame makes itself, under the spelling it asks for. Say
/// `final/IMG_4000.png` and
/// taking the name unchanged writes `thumbs/IMG_4000.png` full of JPEG bytes: one keeper
/// with two tiles beside the frame's `IMG_4000.jpg`, and ours served with a
/// `Content-Type` contradicted by its own bytes — a thing a desktop browser forgives by
/// sniffing and a thing not to bet an iPad 2 on. One rule for both folders, and it is
/// the rule the frame already applies.
///
/// Collect's `final/` is flat and [`fill`] does not recurse into it, so a keeper in a
/// subfolder is never named here: the frame alone handles one, and the two rules agree
/// wherever this tool can produce a name.
///
/// A `thumbs/IMG_4000.png` an older build wrote is left exactly where it is, which is
/// what "a cache" and "an orphan is left alone" already mean: nobody asks for it, the
/// next [`fill`] sees no `IMG_4000.jpg` and makes one, and nothing about the change
/// deletes, reports, or fails a run over bytes it did not write.
///
/// The one thing the rule gives up is that it is many-to-one, and that the two claimants
/// no longer have to sit in the same folder: `final/X.jpg` and `exclude/X.jpg` share one
/// tile, since a tile answers to the photograph and not to the folder it stands in. So
/// is a `final/` holding both `IMG_4000.jpg` and `IMG_4000.png` — which `naming` never
/// writes, because a taken stem grows `-2`, but a hand can — has two keepers claiming one
/// tile. Both are claimed and both are written, because [`fill`] takes its holes from a
/// single listing made before any work starts and [`Sink::put`] asks nothing about what
/// the folder already holds:
/// the tile that survives is the last one written, which with more than one worker is
/// not the same keeper from run to run, and the line says `2 made` over one file on
/// disk. A wall drawing one of the two photographs is the price of the rule, and it is
/// written down here rather than left to be noticed on the glass. Keeping the extension
/// so the two could be told apart buys that collision back at the price of the original
/// fault — JPEG bytes standing under a `.png` name, which a desktop browser forgives by
/// sniffing and an iPad 2 need not.
///
/// `None` for a path with no file name to carry, which is a path no caller here has:
/// both come out of a folder listing or out of a write that just landed.
pub(crate) fn path_for(dir: &Path, keeper: &Path) -> Option<PathBuf> {
  let mut name = keeper.file_stem()?.to_os_string();
  name.push(".jpg");
  Some(dir.join(name))
}

/// The thumbnail of pixels this run just made: [`crate::decode::fit`] to
/// `[thumbs].long_side`, then encoded.
///
/// Fit rather than resized to a box: the long edge goes to `long_side` and the short
/// one follows the source's own ratio, so a landscape and a portrait come out `640×480`
/// and `480×640` and never both `640×640`. Nothing is composited into the leftover
/// space, either — the canvas *is* the picture.
///
/// What goes in is upright pixels — EXIF orientation was applied at the decode, before
/// the resize — and what comes out is [`encode_jpeg`]: a fresh encoder over raw
/// samples, JFIF and nothing else. No APP1, so no `0x0112` standing in a tile for a
/// viewer to honour or ignore, which is the one arrangement correct on a canvas that
/// paints stored pixels and on a browser that reads the tag. Both thumbnail paths end
/// here, and neither reaches for the source's metadata.
pub(crate) fn encode(img: RgbImage, cfg: &Thumbs) -> Result<Vec<u8>> {
  encode_jpeg(&decode::fit(img, cfg.long_side), cfg.quality)
}

/// The thumbnail of one keeper, off the keeper's own file.
///
/// The keeper and not the source, for the reason the caption pass and
/// [`crate::backfill`] give for reading it too: it is already decoded-and-oriented
/// territory, resized by `[output].long_side` once rather than once per pass, and a
/// library whose source drive is asleep can still be given thumbnails.
fn render(keeper: &Path, cfg: &Thumbs) -> Result<Vec<u8>> {
  let bytes = std::fs::read(keeper)
    .with_context(|| format!("reading {}", keeper.display()))?;
  // `long_side` handed to the decoder is the resize: `decode` applies it after
  // orientation, so the thumbnail is fitted from the oriented picture rather than
  // from a raw one that happens to be sideways.
  let decoded = decode::decode(keeper, &bytes, cfg.long_side)?;
  encode_jpeg(&decoded.image, cfg.quality)
}

/// Where a run's thumbnails land, and whether they still can.
///
/// Both halves are here so that no caller has to remember the second one: an ingest
/// that is writing thumbnails is holding a `Sink`, and the first refusal turns it off
/// for the rest of the run with one printed reason. That is the whole difference
/// between a folder that cannot be written and forty thousand lines saying so.
pub(crate) struct Sink<'a> {
  dir: PathBuf,
  cfg: &'a Thumbs,
  /// The folder exists, as far as this run knows. Checked rather than assumed because
  /// the run that makes the folder is not the run that filled it: `[thumbs].on`
  /// flipping on over a settled library is the common case.
  made: AtomicBool,
  /// Still writing. `false` once something has refused a thumbnail and been printed,
  /// so a read-only share costs one line rather than one per keeper.
  live: AtomicBool,
}

impl<'a> Sink<'a> {
  /// A sink for `dir`, whose leftovers from a killed run are cleared on the way in —
  /// the same courtesy [`crate::dirs::Dirs::prepare`] pays the two answer folders,
  /// since a thumbnail is written `.part`-then-renamed exactly as they are.
  pub(crate) fn new(dir: PathBuf, cfg: &'a Thumbs) -> Self {
    sweep_parts(&dir);
    Self {
      dir,
      cfg,
      made: AtomicBool::new(false),
      live: AtomicBool::new(true),
    }
  }

  /// Whether this run is still writing thumbnails at all.
  ///
  /// Read by the encode so it can skip the *resize* too, which is the part that
  /// costs: a run whose thumbnail folder went read-only two thousand photos in stops
  /// resizing rather than discovering the same refusal forty thousand times.
  pub(crate) fn live(&self) -> bool {
    self.live.load(Ordering::Relaxed)
  }

  /// The thumbnail of pixels already in hand, written as `keeper`'s.
  ///
  /// Nothing comes back, because nothing can use it: the caller is mid-`process_one`,
  /// its counts are counts of what happened to the *photo*, and a thumbnail that did
  /// not land changes none of them. [`fill`] is the one caller that counts, and it goes
  /// through [`Sink::make`].
  pub(crate) fn write(&self, keeper: &Path, jpeg: &[u8]) {
    if let Err(error) = self.put(keeper, jpeg) {
      self.give_up(&error, keeper);
    }
  }

  /// The thumbnail of one keeper, decoded off the keeper's file: [`fill`]'s unit of
  /// work, and — like [`Sink::write`] — one that returns nothing a caller could use to
  /// fail a run.
  ///
  /// **The two halves fail differently, and answering them the same way is the bug
  /// this shape exists to prevent.** Reading `keeper` is about one photo — a
  /// truncated JPEG is the ordinary shape of a library half-copied onto a new drive,
  /// and a hand can drop anything into `final/` — so it is printed with its own name
  /// and the pool moves to the next keeper. Writing the folder is about the folder,
  /// which answers the same way for every keeper left in the queue, so it reaches
  /// [`Sink::give_up`]. Run through one arm, the first unreadable file in `final/`
  /// would have ended the pass and printed a message pointing at a folder that was
  /// guilty of nothing.
  fn make(&self, keeper: &Path) -> bool {
    let jpeg = match render(keeper, self.cfg) {
      Ok(jpeg) => jpeg,
      Err(error) => {
        eprintln!("no thumbnail for {}: {error:#}", keeper.display());
        return false;
      }
    };
    match self.put(keeper, &jpeg) {
      Ok(()) => true,
      Err(error) => {
        self.give_up(&error, keeper);
        false
      }
    }
  }

  /// `jpeg` into the folder, under [`path_for`]'s spelling of `keeper`.
  fn put(&self, keeper: &Path, jpeg: &[u8]) -> Result<()> {
    let path = path_for(&self.dir, keeper).with_context(|| {
      format!("{} has no file name to carry", keeper.display())
    })?;
    if !self.made.load(Ordering::Relaxed) {
      std::fs::create_dir_all(&self.dir).with_context(|| {
        format!("creating {}", self.dir.display())
      })?;
      self.made.store(true, Ordering::Relaxed);
    }
    // `.part` first, so a run killed mid-write cannot leave a half a thumbnail that
    // looks finished: the next run would call it done and draw nothing.
    let tmp = path.with_extension("jpg.part");
    std::fs::write(&tmp, jpeg)
      .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
      .with_context(|| format!("placing {}", path.display()))?;
    Ok(())
  }

  /// One printed reason, and the sink switches itself off.
  ///
  /// **Only a folder's own failure arrives here**, from [`Sink::put`]: a share that
  /// went read-only, a quota that filled, a tree mounted by somebody who did not
  /// intend to be written to, a file standing where the folder belongs. Every one of
  /// those answers the same way for the next forty thousand keepers, which is what
  /// earns one line instead of forty thousand. A keeper this pass could not read is a
  /// different complaint and is printed one per photo, in [`Sink::make`] — a cache is
  /// allowed to have holes in it, and one hole is not evidence about the folder.
  ///
  /// Off rather than on-and-on, and quiet afterwards, because a thumbnail is a cache:
  /// the next run fills whatever is missing and prints nothing about it.
  fn give_up(&self, error: &anyhow::Error, keeper: &Path) {
    if !self.live.swap(false, Ordering::Relaxed) {
      return;
    }
    // Names the folder rather than only the failing file, because the path is the
    // likely reason: `thumbs/` is derived, sitting beside whatever `[paths].final`
    // points at, so a keeper folder at the root of a mount puts its thumbnails in the
    // mount's parent — a place that has every right to refuse them.
    eprintln!(
      "no thumbnails this run: {error:#}\n  {} is the folder it wanted, made beside \
       the keepers; {} is left as a hole the next run fills, and `[thumbs] \
       on = false` stops asking for any",
      self.dir.display(),
      keeper.display()
    );
  }
}

/// Make the thumbnails this library is missing, or — for `--dry-run` — price them.
///
/// The queue is a folder listing and a name comparison, so it costs a `stat` per
/// keeper and a decode only for the holes: a run over a library that already has its
/// thumbnails finds nothing, prints nothing, and opens no file. That is also what
/// makes `on = false` needing no second code path — this returns at the door, and
/// turning the feature on later is just the run with a folder full of holes.
///
/// **Both folders, one rule.** `final/` and `exclude/` are the two answers a photo can
/// get, and a tile belongs to the photograph rather than to the verdict, so the pass
/// looks for holes in each. Whether a display may draw one is a question for the
/// reader: `photo-frame` answers only for a photo in its own scan of `final/`, so the
/// cache being complete about an exclusion costs nothing on the glass. Note what
/// *keeper* means to this pass, since it is the folder and not the manifest it asks:
/// every JPEG standing in `final/` or `exclude/` gets a thumbnail, including one no row
/// claims, which is what a `rebuild` calls a finding and what a wall pointed at the
/// folder intends to draw anyway.
///
/// Returns what it made, or on a `--dry-run` what a real run would make — the number
/// the line says, handed back as well so the claim is assertable without reading
/// stdout. [`crate::pipeline::ingest`] prints it and ignores the return. A run that
/// made fewer than it promised says the difference on its own line rather than
/// leaving it to be subtracted, because "the folder is full" and "the folder stopped
/// taking writes" are different things to act on.
///
/// The line is the whole cost of `[thumbs].on = true` being the default, and the
/// reason the beats are worth having: a first run over a settled library decodes every
/// photo it already decided about, which is minutes on a real one and looks exactly
/// like a hang if nothing says which pass it is in.
pub(crate) fn fill(
  dirs: &Dirs,
  cfg: &Config,
  dry_run: bool,
) -> Result<usize> {
  let Some(dir) = dirs.thumbs_dir(cfg) else {
    return Ok(0);
  };
  // The run's own list of what the folders hold — the same call `reconcile` makes at
  // the front and a `rebuild` makes whole — with the keepers picked out of it, rather
  // than a second walker that could disagree about what counts as a JPEG. Both folders
  // are in it because a tile belongs to the photograph and not to its verdict: what
  // this pass then costs per photo is a name comparison and a `stat`, and no file
  // opened at all on a library that already has its wall.
  let holes: Vec<PathBuf> = dirs
    .jpegs()
    .into_iter()
    .filter_map(|(_, keeper)| {
      let thumb = path_for(&dir, &keeper)?;
      (!thumb.exists()).then_some(keeper)
    })
    .collect();
  let total = holes.len();
  if total == 0 {
    // Silent, and that is the promise: `thumbs: 41220 to make` prints once and then
    // nothing ever again, on the run after the one that filled the folder.
    return Ok(0);
  }
  if dry_run {
    println!("thumbs: {total} to make");
    return Ok(total);
  }
  let sink = Sink::new(dir, &cfg.thumbs);
  let made = AtomicUsize::new(0);
  let failed = AtomicUsize::new(0);
  let beat = Beat::of_total("thumbnails", total);
  let queue = Mutex::new(VecDeque::from(holes));
  let pool = cfg.worker_count().max(1).min(total);
  std::thread::scope(|scope| {
    let mut handles = Vec::new();
    for _ in 0..pool {
      handles.push(scope.spawn(|| loop {
        // Checked before taking the next keeper, not after finishing one: a folder
        // that has stopped receiving thumbnails answers the same way for every keeper
        // left in the queue, and each of those is a 2048px decode spent on a file
        // that will be thrown away. The ingest queue stops on its model for the same
        // reason.
        if !sink.live() {
          break;
        }
        let next =
          queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(keeper) = next else { break };
        if sink.make(&keeper) {
          made.fetch_add(1, Ordering::Relaxed);
        } else {
          failed.fetch_add(1, Ordering::Relaxed);
        }
        beat.tick(Some(keeper.parent().unwrap_or(Path::new("."))));
      }));
    }
    for handle in handles {
      // A panicking worker takes the pool down with it; the thumbnails it was
      // making are holes again, which is the whole of the damage.
      if handle.join().is_err() {
        eprintln!("a thumbnail worker thread panicked");
      }
    }
  });
  let made = made.load(Ordering::Relaxed);
  let failed = failed.load(Ordering::Relaxed);
  // Three numbers, because a pass that promised `41220 to make` and printed
  // `3 made` described 41216 photos that appeared in no report at all. `failed` is
  // what this pass tried and could not do — every one of them printed with its own
  // name above — and `left` is what it never opened, because the sink had already
  // given up on the folder. The two read differently: the first says *these keepers
  // have no tile*, the second says *this run is not the one that finishes the wall*,
  // and the second is the one that should send somebody to the mount.
  let left = total - made - failed;
  let tail = match (failed, left) {
    (0, 0) => String::new(),
    (0, left) => format!(" · {left} left for the next run"),
    (failed, 0) => format!(" · {failed} failed"),
    (failed, left) => {
      format!(" · {failed} failed · {left} left for the next run")
    }
  };
  println!("thumbs: {made} made{tail}");
  Ok(made)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::dirs::THUMBS;
  use image::codecs::jpeg::JpegEncoder;
  use image::ImageFormat;

  /// A picture whose every pixel differs from its neighbours, so a band of padding
  /// has nowhere to hide: a letterboxed canvas would show up as a row or column of
  /// one value at its own colour.
  fn gradient(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
      let v = ((x + y) % 250) as u8 + 3;
      image::Rgb([v, 255 - v, 128])
    })
  }

  /// A thumbnail's pixels, off the bytes it was written as.
  fn pixels(jpeg: &[u8]) -> RgbImage {
    image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg)
      .expect("a thumbnail is a JPEG")
      .to_rgb8()
  }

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

  /// The four colours a fixture's corners are painted, far enough apart that a JPEG
  /// round trip at `[thumbs].quality` cannot move a sample onto the wrong one.
  const RED: [u8; 3] = [232, 24, 24];
  const GREEN: [u8; 3] = [24, 208, 24];
  const BLUE: [u8; 3] = [24, 24, 232];
  const WHITE: [u8; 3] = [244, 244, 244];

  /// A portrait with a colour painted in each corner, so "which way up is it" has a
  /// name for every answer instead of only two numbers to compare.
  ///
  /// The gradient underneath stays everywhere else, so the swatches are the only flat
  /// thing in the picture and a thumbnail that lost its way would show it at the edges
  /// as well as at the corners.
  fn portrait(w: u32, h: u32) -> RgbImage {
    let mut img = gradient(w, h);
    let side = (w.min(h) / 4).max(1);
    for (x, y, colour) in [
      (0, 0, RED),
      (w - side, 0, GREEN),
      (0, h - side, BLUE),
      (w - side, h - side, WHITE),
    ] {
      for dy in 0..side {
        for dx in 0..side {
          img.put_pixel(x + dx, y + dy, image::Rgb(colour));
        }
      }
    }
    img
  }

  /// Which corner colour a pixel is nearest to.
  ///
  /// Nearest rather than equal, because the picture is re-encoded on the way into a
  /// thumbnail: a flat swatch comes back a few units off in each channel, and ringing at
  /// the swatch's own edge is enough to make an exact match a coin toss. [`corners`]
  /// samples well inside the blocks for the same reason.
  fn nearest(p: image::Rgb<u8>) -> &'static str {
    [
      ("red", RED),
      ("green", GREEN),
      ("blue", BLUE),
      ("white", WHITE),
    ]
    .into_iter()
    .map(|(name, c)| {
      let away: i32 = (0..3)
        .map(|i| {
          let d = p.0[i] as i32 - c[i] as i32;
          d * d
        })
        .sum();
      (away, name)
    })
    .min()
    .expect("four colours")
    .1
  }

  /// The frame's four corners, as the names of the swatches painted in them, read
  /// `[top-left, top-right, bottom-left, bottom-right]`.
  ///
  /// Corner destinations rather than dimensions, because two numbers can only say a
  /// picture turned through a right angle *somewhere*: orientations 5 through 8 all
  /// exchange width for height, so `225×300` is one answer shared by four mistakes, and
  /// only a corner says which one ran.
  fn corners(img: &RgbImage) -> [&'static str; 4] {
    let (w, h) = img.dimensions();
    // Half-way into the blocks, which are half again as wide as this: far enough from
    // the block's own edge to ignore a hard colour change's ringing, far enough from the
    // picture's edge to be the corner of the *photo* rather than of its border.
    let in_by = (w.min(h) / 8).max(1);
    [
      nearest(*img.get_pixel(in_by, in_by)),
      nearest(*img.get_pixel(w - 1 - in_by, in_by)),
      nearest(*img.get_pixel(in_by, h - 1 - in_by)),
      nearest(*img.get_pixel(w - 1 - in_by, h - 1 - in_by)),
    ]
  }

  /// Whether a file holds the EXIF marker `Exif\0\0` anywhere in it.
  ///
  /// **A byte scan and not a parse, because that is the claim being made**: *there is
  /// nothing there for a canvas to read*. Read the tag and assert it says `1`, and a
  /// parser that quietly defaults a file it cannot read to `1` passes the test for the
  /// wrong reason — the reason it has to fail is that a viewer which obeys the tag and a
  /// viewer which ignores it would draw the same bytes a quarter turn apart.
  fn carries_exif(bytes: &[u8]) -> bool {
    const MARKER: &[u8] = b"Exif\0\0";
    bytes.windows(MARKER.len()).any(|w| w == MARKER)
  }

  /// `jpeg` with a one-field EXIF APP1 spliced in behind SOI, saying `orientation`.
  ///
  /// Hand-written — twenty-odd bytes of little-endian TIFF with `0x0112` in it — rather
  /// than reached for with another crate, because this is the exact thing a thumbnail
  /// must *not* contain and the test should own the whole of it: the marker, the
  /// segment, and the tag. It is the shape `provenance::splice_app1` uses for a keeper,
  /// which is precisely the shortcut a well-meant change to a thumbnail would take.
  fn tag_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
    let mut tiff: Vec<u8> = Vec::new();
    tiff.extend_from_slice(b"II"); // little-endian
    tiff.extend_from_slice(&[0x2A, 0x00]); // TIFF magic
    tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 starts here
    tiff.extend_from_slice(&1u16.to_le_bytes()); // one entry
    tiff.extend_from_slice(&[0x12, 0x01]); // 0x0112: Orientation
    tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
    tiff.extend_from_slice(&1u32.to_le_bytes()); // one value
    tiff.extend_from_slice(&(orientation as u32).to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes()); // no IFD1

    let payload: Vec<u8> = [b"Exif\0\0".as_slice(), &tiff].concat();
    let segment_len = (payload.len() + 2) as u16;
    let mut out =
      Vec::with_capacity(jpeg.len() + segment_len as usize);
    out.extend_from_slice(&jpeg[..2]); // SOI
    out.extend_from_slice(&[0xFF, 0xE1]); // APP1
    out.extend_from_slice(&segment_len.to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&jpeg[2..]);
    out
  }

  /// `img` as JPEG, at a quality high enough that the fixture survives its own round
  /// trip — the thumbnail's own quality is set by `cfg`.
  fn jpeg(img: &RgbImage) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 92);
    enc.encode_image(img).unwrap();
    buf
  }

  /// The load-bearing rule of the whole feature: **contained, not cropped**.
  ///
  /// A landscape and a portrait at the same long edge come out as the same two
  /// numbers rotated, and never as two squares — because a frame draws a tile and the
  /// full photo with the same "fit this box" maths, so the tile's picture edges have
  /// to be the photo's or the expansion jumps at the handover.
  ///
  /// The second half of the assertion is that nothing was *padded*: a canvas letterboxed
  /// out to `640×640` would have the right picture in it and the wrong edges, and the
  /// only cheap way to tell the two apart is that this fixture changes value at every
  /// pixel, so a flat band is impossible to mistake for the photo.
  ///
  /// 2000×1500 rather than the 4000×3000 a phone actually writes: same ratio, same code
  /// path, and a sixth of the pixels to resample, which is the difference between this
  /// test costing a tenth of a second and a quarter of the whole suite. The number that
  /// has to be exact is the 640, because that is the one in `[thumbs]` — and the reason
  /// for 640 is the glass rather than a taste for round figures: a wall tile is a fixed
  /// number of CSS pixels baked at the device pixel ratio it is drawn on, roughly 311 on
  /// an iPad 2 and roughly 620 on a retina display. The frame's own generator cites the
  /// same glass, which is the only way two programs writing one folder end up with one
  /// tile size instead of whichever one arrived first.
  #[test]
  fn a_thumbnail_fits_and_never_crops() {
    let cfg = Thumbs::default();
    assert_eq!(
      cfg.long_side, 640,
      "a wall tile at a retina device pixel ratio, whatever is drawing the wall"
    );
    let wide = encode(gradient(2000, 1500), &cfg).unwrap();
    let tall = encode(gradient(1500, 2000), &cfg).unwrap();
    let (wide, tall) = (pixels(&wide), pixels(&tall));
    assert_eq!(
      wide.dimensions(),
      (640, 480),
      "landscape, letterbox-free"
    );
    assert_eq!(
      tall.dimensions(),
      (480, 640),
      "portrait, the same rule"
    );
    for (what, img) in [("landscape", &wide), ("portrait", &tall)] {
      let (w, h) = img.dimensions();
      assert_ne!((w, h), (640, 640), "{what} was squared");
      // No flat edge, which is what a padded band looks like: the four corners of a
      // fitted gradient are four different colours, and the four corners of a
      // letterbox are two of them and two of the padding.
      let corners = [
        *img.get_pixel(0, 0),
        *img.get_pixel(w - 1, 0),
        *img.get_pixel(0, h - 1),
        *img.get_pixel(w - 1, h - 1),
      ];
      assert_eq!(
        corners
          .iter()
          .collect::<std::collections::HashSet<_>>()
          .len(),
        4,
        "{what} has a flat corner, which is padding, not picture"
      );
    }
  }

  /// The other half of the promise to the second program: a tile is **upright in its own
  /// samples and says nothing about orientation**, so every viewer that draws it draws
  /// the same photograph.
  ///
  /// A JPEG's pixels are not necessarily the picture. A phone held sideways when the
  /// shutter went stores the frame lying on its side and writes `Orientation = 6` to say
  /// so — and then two renderers that are both doing their best disagree, because the tag
  /// is a suggestion: iOS 9's canvas paints the samples exactly as stored and never looks
  /// at it, while every browser of this decade applies it. The same bytes are upright in
  /// one and a quarter turn off in the other, and nothing on the glass explains why the
  /// wall is right on one machine. A thumbnail made from pixels turned at the decode and
  /// re-encoded from raw samples is the one arrangement correct on both.
  ///
  /// **This is the rule that breaks quietly.** Somebody gives the tiles their capture date
  /// so a wall can order itself without reading the names, and the cheap implementation
  /// copies the source's APP1 across or splices a TIFF in the way
  /// [`crate::pipeline::stamped`] does for a keeper. Every tile goes a quarter turn
  /// sideways, the folder still fills on schedule, the line still prints `thumbs: 41220
  /// made`, and every other test in this repository still passes — dimensions and padding
  /// are not things a metadata change disturbs.
  ///
  /// The fixture is therefore a portrait *stored sideways*, the way the phone does it, so
  /// the turn has to be earned out of the tag rather than read off the file's own shape.
  #[test]
  fn a_thumbnail_is_upright_in_its_pixels_and_says_nothing() {
    // The photo as taken: portrait, one colour per corner. Then as stored — the same
    // picture turned back through 270°, with the tag that says "turn me clockwise and I
    // stand up", which is what a phone writes when it is held sideways at the shutter.
    let upright = portrait(450, 600);
    let mut sideways = upright.clone();
    decode::apply_orientation(&mut sideways, 8);
    let bytes = tag_orientation(&jpeg(&sideways), 6);
    let dir = TempDir::new("upright");
    let keeper = dir.0.join("IMG_4000.jpg");
    std::fs::write(&keeper, &bytes).unwrap();

    // Three claims about the fixture before anything is made from it, because a fixture
    // that quietly lost its tag would let everything below pass by proving nothing: the
    // picture would already be upright and there would be no tag to leave out.
    let raw = pixels(&bytes);
    assert!(
      raw.width() > raw.height(),
      "{}×{}: the fixture is already upright, so whatever portrait arrives at the other \
       end is something the file was rather than something the decoder made",
      raw.width(),
      raw.height()
    );
    assert_eq!(
      corners(&raw),
      ["green", "white", "red", "blue"],
      "the fixture is the same picture rotated back and not a different one; the red \
       corner is where a 270° turn puts it"
    );
    assert!(
      carries_exif(&bytes),
      "the fixture carries no EXIF, which means it is just an upright photo wearing a \
       `.jpg` name and the assertions below are testing nothing"
    );

    // 300 rather than the default 640 so the resize runs too: the whole chain — decode,
    // turn, fit, encode — is the one both paths use, in the order they use it.
    let cfg = Thumbs {
      long_side: 300,
      ..Default::default()
    };
    // The production decode, which is where the tag is honoured. `size` is the pair
    // measured after orientation and before the resize, so it is the decoder saying what
    // it made of the tag rather than what this test hopes it did.
    let decoded =
      decode::decode(&keeper, &bytes, cfg.long_side).unwrap();
    assert_eq!(
      decoded.size,
      (450, 600),
      "the photo is 450 wide by 600 tall once turned — the file's own numbers are the \
       other way round"
    );

    // Both ways a thumbnail is ever made, checked identically: [`render`], which is what
    // [`fill`] runs over a library it did not write, and [`encode`], which is what an
    // ingest runs beside the keeper out of the pixels it just decoded. Either one
    // reaching for the source's metadata is enough to turn a wall sideways.
    for (how, thumb) in [
      ("fill", render(&keeper, &cfg).unwrap()),
      ("ingest", encode(decoded.image, &cfg).unwrap()),
    ] {
      let img = pixels(&thumb);
      assert!(
        img.height() > img.width(),
        "{how}: a {w}×{h} tile is the photo lying on its side, which is exactly what a \
         viewer that ignores `Orientation` will draw",
        w = img.width(),
        h = img.height()
      );
      assert_eq!(
        corners(&img),
        ["red", "green", "blue", "white"],
        "{how}: the tile's corners are the photo's corners, so the turn went into the \
         samples rather than into a tag"
      );
      assert!(
        !carries_exif(&thumb),
        "{how}: a thumbnail carrying an EXIF marker is a tile whose uprightness is an \
         opinion the viewer is asked to hold, and half of them disagree"
      );
    }
  }

  /// The other half of "fit": a keeper smaller than the long side is copied rather
  /// than scaled *up*, or a library of 600px web saves would arrive at 640px with
  /// soft edges nothing had a pixel to draw.
  #[test]
  fn a_small_keeper_is_never_upscaled() {
    let cfg = Thumbs::default();
    let small = encode(gradient(200, 120), &cfg).unwrap();
    assert_eq!(pixels(&small).dimensions(), (200, 120));
  }

  /// The mapping is the name and nothing else, so a rename carries and a program
  /// outside this tool can do it with a string — and the one thing the name does *not*
  /// carry is the keeper's extension, because a thumbnail is always a JPEG whatever the
  /// keeper was.
  #[test]
  fn a_thumbnails_name_is_the_keepers_name() {
    let dir = Path::new("/lib/thumbs");
    let keeper = Path::new("/lib/final/20240714-143022_a1b2c3d4.jpg");
    assert_eq!(
      path_for(dir, keeper),
      Some(PathBuf::from("/lib/thumbs/20240714-143022_a1b2c3d4.jpg"))
    );
    // A collision's suffix travels with it: `-2` is part of the keeper's name, and
    // its thumbnail has to be findable by the same rule.
    assert_eq!(
      path_for(
        dir,
        &keeper.with_file_name("20240714-143022_a1b2c3d4-2.jpg")
      ),
      Some(PathBuf::from(
        "/lib/thumbs/20240714-143022_a1b2c3d4-2.jpg"
      ))
    );
    // A keeper this tool did not write — `fill` asks the folder and not the manifest,
    // so it gets one either way — gets a JPEG under the name that says JPEG. Taking
    // the file name unchanged would leave `IMG_4000.png` holding JPEG bytes beside the
    // `IMG_4000.jpg` a frame writes for the same keeper: one photo, two tiles, and the
    // one under a `.png` name served with a `Content-Type` contradicted by its own
    // bytes, which a desktop browser forgives by sniffing and an iPad 2 need not.
    assert_eq!(
      path_for(dir, Path::new("/lib/final/IMG_4000.png")),
      Some(PathBuf::from("/lib/thumbs/IMG_4000.jpg")),
      "the stem plus `.jpg`, whatever the keeper ends in"
    );
    // The half that separates "replace the extension" from "refuse anything that is not
    // already `.jpg`": the ordinary keeper, which is every keeper this tool writes,
    // comes out under exactly the name it would have had before.
    assert_eq!(
      path_for(dir, Path::new("/lib/final/IMG_4000.jpg")),
      Some(PathBuf::from("/lib/thumbs/IMG_4000.jpg")),
      "a `.jpg` keeper keeps the name its thumbnail already had"
    );
    assert_eq!(path_for(dir, Path::new("/")), None);
  }

  /// The same table as `photo-frame`'s `library` tests, kept in step on purpose: for a
  /// flat `final/` the two programs must name a tile identically, or the wall is a
  /// folder of holes. `path_for` is handed a keeper's file name here because
  /// collect's `final/` is flat; a nested keeper is the frame's alone.
  #[test]
  fn the_name_rule_matches_the_frame() {
    let dir = Path::new("/lib/thumbs");
    for (keeper, tile) in [
      (
        "20240714-143022_a1b2c3d4.jpg",
        "20240714-143022_a1b2c3d4.jpg",
      ),
      (
        "20240714-143022_a1b2c3d4-2.jpg",
        "20240714-143022_a1b2c3d4-2.jpg",
      ),
      ("IMG_4000.png", "IMG_4000.jpg"),
      ("IMG_4000.JPG", "IMG_4000.jpg"),
      (".keep.jpg", ".keep.jpg"),
      ("a photo with spaces.jpeg", "a photo with spaces.jpg"),
    ] {
      let got = path_for(dir, &Path::new("/lib/final").join(keeper))
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
      assert_eq!(got, tile, "{keeper}");
    }
  }

  /// The name of the folder is the contract with the frame, so it is spelled once
  /// and pinned here rather than agreed in prose between two repositories.
  #[test]
  fn the_folder_is_named_thumbs() {
    assert_eq!(THUMBS, "thumbs");
  }
}
