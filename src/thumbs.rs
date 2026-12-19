//! `thumbs/`: one small JPEG per keeper, for a wall of them.
//!
//! The point is another program. A tile that is a full keeper scaled down in the
//! browser works exactly as long as the wall is the handful of photos a display has
//! already fetched, and stops working the moment anyone wants to see more than six.
//!
//! **A cache, and nothing else** — derived from a keeper, read back into no decision,
//! so deleting the folder loses only the decode the next run pays to refill it. Four
//! rules follow, each with the test that holds it down:
//!
//! - **Contained, never cropped** — [`crate::decode::fit`] is the whole resize, so a
//!   tile's picture edges are the photo's. `a_thumbnail_fits_and_never_crops`.
//! - **Made at the encode, not at the stamp** — the thumbnail belongs to the image, so
//!   it is produced where the image is, and a packet rewrite cannot reach it.
//!   `rewriting_a_packet_leaves_the_thumbnails_alone`.
//! - **A hole is filled** — [`fill`] runs at the end of every ingest, and absence here
//!   is a hole to fill rather than, as it is for the two record folders, a fact to
//!   distrust. `a_deleted_thumbnail_is_made_and_the_next_run_makes_none`.
//! - **An orphan is left alone** — a keeper that leaves `final/` keeps its thumbnail,
//!   which is what makes the rescue free. `a_keeper_that_leaves_the_library_keeps_its_thumbnail`.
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
use crate::dirs::{sweep_parts, Dirs, Folder};
use crate::pipeline::encode_jpeg;
use crate::progress::Beat;
use anyhow::{Context, Result};
use image::RgbImage;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// The thumbnail belonging to a keeper: the keeper's own file name, unchanged, in
/// `thumbs/`.
///
/// The name *is* the mapping, which is the whole reason it is a copy rather than
/// something derived. A rename carries, a move carries, and a program that has a
/// keeper and a directory listing can find its thumbnail with a string comparison —
/// no database, no sidecar, nothing this tool has to be part of.
///
/// `None` for a path with no file name to carry, which is a path no caller here has:
/// both come out of a folder listing or out of a write that just landed.
pub(crate) fn path_for(dir: &Path, keeper: &Path) -> Option<PathBuf> {
  Some(dir.join(keeper.file_name()?))
}

/// The thumbnail of pixels this run just made: [`crate::decode::fit`] to
/// `[thumbs].long_side`, then encoded.
///
/// Fit rather than resized to a box: the long edge goes to `long_side` and the short
/// one follows the source's own ratio, so a landscape and a portrait come out `320×240`
/// and `240×320` and never both `320×320`. Nothing is composited into the leftover
/// space, either — the canvas *is* the picture.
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

  /// `jpeg` into the folder under `keeper`'s own name.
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
/// **`final/` only.** Nothing here wants a JPEG of an exclusion: `exclude/` is where
/// photos a person may never see again go, and the rule that an orphan's thumbnail
/// survives is about a keeper that left, not about a photo that was never in. Note
/// what *keeper* means to this pass, since it is the folder and not the manifest it
/// asks: every JPEG standing in `final/` gets a thumbnail, including one no row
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
/// keeper it already decided about, which is minutes on a real one and looks exactly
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
  // than a second walker that could disagree about what counts as a JPEG. It walks
  // `exclude/` too, which is the price of owning one rule about JPEGs instead of two:
  // what this pass then costs per keeper is a name comparison and a `stat`, and no
  // file opened at all on a library that already has its wall.
  let holes: Vec<PathBuf> = dirs
    .jpegs()
    .into_iter()
    .filter(|(folder, _)| *folder == Folder::Final)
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

  /// The load-bearing rule of the whole feature: **contained, not cropped**.
  ///
  /// A landscape and a portrait at the same long edge come out as the same two
  /// numbers rotated, and never as two squares — because a frame draws a tile and the
  /// full photo with the same "fit this box" maths, so the tile's picture edges have
  /// to be the photo's or the expansion jumps at the handover.
  ///
  /// The second half of the assertion is that nothing was *padded*: a canvas letterboxed
  /// out to `320×320` would have the right picture in it and the wrong edges, and the
  /// only cheap way to tell the two apart is that this fixture changes value at every
  /// pixel, so a flat band is impossible to mistake for the photo.
  ///
  /// 2000×1500 rather than the 4000×3000 a phone actually writes: same ratio, same code
  /// path, and a sixth of the pixels to resample, which is the difference between this
  /// test costing a tenth of a second and a quarter of the whole suite. The number that
  /// has to be exact is the 320, because that is the one in `[thumbs]`.
  #[test]
  fn a_thumbnail_fits_and_never_crops() {
    let cfg = Thumbs::default();
    assert_eq!(
      cfg.long_side, 320,
      "the default the frame is built against"
    );
    let wide = encode(gradient(2000, 1500), &cfg).unwrap();
    let tall = encode(gradient(1500, 2000), &cfg).unwrap();
    let (wide, tall) = (pixels(&wide), pixels(&tall));
    assert_eq!(
      wide.dimensions(),
      (320, 240),
      "landscape, letterbox-free"
    );
    assert_eq!(
      tall.dimensions(),
      (240, 320),
      "portrait, the same rule"
    );
    for (what, img) in [("landscape", &wide), ("portrait", &tall)] {
      let (w, h) = img.dimensions();
      assert_ne!((w, h), (320, 320), "{what} was squared");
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

  /// The other half of "fit": a keeper smaller than the long side is copied rather
  /// than scaled *up*, or a library of 600px web saves would arrive at 320px with
  /// soft edges nothing had a pixel to draw.
  #[test]
  fn a_small_keeper_is_never_upscaled() {
    let cfg = Thumbs::default();
    let small = encode(gradient(200, 120), &cfg).unwrap();
    assert_eq!(pixels(&small).dimensions(), (200, 120));
  }

  /// The mapping is the name and nothing else, so a rename carries and a program
  /// outside this tool can do it with a string.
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
    assert_eq!(path_for(dir, Path::new("/")), None);
  }

  /// The name of the folder is the contract with the frame, so it is spelled once
  /// and pinned here rather than agreed in prose between two repositories.
  #[test]
  fn the_folder_is_named_thumbs() {
    assert_eq!(THUMBS, "thumbs");
  }
}
