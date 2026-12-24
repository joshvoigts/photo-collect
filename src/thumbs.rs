//! Generate and fill the thumbnail cache.
//!
//! See [the thumbnail notes](../docs/internals.md#thumbs).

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

/// Map a keeper to its thumbnail path, always using a `.jpg` suffix.
pub(crate) fn path_for(dir: &Path, keeper: &Path) -> Option<PathBuf> {
  let mut name = keeper.file_stem()?.to_os_string();
  name.push(".jpg");
  Some(dir.join(name))
}

/// Fit and encode upright pixels without metadata.
pub(crate) fn encode(img: RgbImage, cfg: &Thumbs) -> Result<Vec<u8>> {
  encode_jpeg(&decode::fit(img, cfg.long_side), cfg.quality)
}

/// Decode a keeper and render its thumbnail.
fn render(keeper: &Path, cfg: &Thumbs) -> Result<Vec<u8>> {
  let bytes = std::fs::read(keeper)
    .with_context(|| format!("reading {}", keeper.display()))?;
  // Decode applies orientation before resizing.
  let decoded = decode::decode(keeper, &bytes, cfg.long_side)?;
  encode_jpeg(&decoded.image, cfg.quality)
}

/// Thumbnail output state for one run.
pub(crate) struct Sink<'a> {
  dir: PathBuf,
  cfg: &'a Thumbs,
  /// Whether the directory has been created.
  made: AtomicBool,
  /// Whether the sink can still write.
  live: AtomicBool,
}

impl<'a> Sink<'a> {
  /// Create a sink and remove stale partial files.
  pub(crate) fn new(dir: PathBuf, cfg: &'a Thumbs) -> Self {
    sweep_parts(&dir);
    Self {
      dir,
      cfg,
      made: AtomicBool::new(false),
      live: AtomicBool::new(true),
    }
  }

  /// Whether the sink is still accepting writes.
  pub(crate) fn live(&self) -> bool {
    self.live.load(Ordering::Relaxed)
  }

  /// Write an already encoded thumbnail.
  pub(crate) fn write(&self, keeper: &Path, jpeg: &[u8]) {
    if let Err(error) = self.put(keeper, jpeg) {
      self.give_up(&error, keeper);
    }
  }

  /// Render and write one missing thumbnail.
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
    // Write partial files before renaming them into place.
    let tmp = path.with_extension("jpg.part");
    std::fs::write(&tmp, jpeg)
      .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
      .with_context(|| format!("placing {}", path.display()))?;
    Ok(())
  }

  /// Disable the sink after a folder-level write failure.
  fn give_up(&self, error: &anyhow::Error, keeper: &Path) {
    if !self.live.swap(false, Ordering::Relaxed) {
      return;
    }
    // Report the derived folder as well as the failing keeper.
    eprintln!(
      "no thumbnails this run: {error:#}\n  {} is the folder it wanted, made beside \
       the keepers; {} is left as a hole the next run fills, and `[thumbs] \
       on = false` stops asking for any",
      self.dir.display(),
      keeper.display()
    );
  }
}

/// Fill missing thumbnails in both output folders.
pub(crate) fn fill(
  dirs: &Dirs,
  cfg: &Config,
  dry_run: bool,
) -> Result<usize> {
  let Some(dir) = dirs.thumbs_dir(cfg) else {
    return Ok(0);
  };
  // Find missing thumbnails from the shared folder listing.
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
    // A complete cache is silent.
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
        // Check before taking more work after a folder failure.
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
      // A panicking worker leaves thumbnail holes for the next run.
      if handle.join().is_err() {
        eprintln!("a thumbnail worker thread panicked");
      }
    }
  });
  let made = made.load(Ordering::Relaxed);
  let failed = failed.load(Ordering::Relaxed);
  // Report failed and unattempted thumbnails separately.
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

  /// Image with varying pixels to make padding visible.
  fn gradient(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
      let v = ((x + y) % 250) as u8 + 3;
      image::Rgb([v, 255 - v, 128])
    })
  }

  /// Decode thumbnail pixels from JPEG bytes.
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

  /// Fixture colours chosen to survive JPEG round trips.
  const RED: [u8; 3] = [232, 24, 24];
  const GREEN: [u8; 3] = [24, 208, 24];
  const BLUE: [u8; 3] = [24, 24, 232];
  const WHITE: [u8; 3] = [244, 244, 244];

  /// Portrait with a distinct colour in each corner.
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

  /// Name the nearest fixture colour to a pixel.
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

  /// Read corner colours in top-left, top-right, bottom-left, bottom-right order.
  fn corners(img: &RgbImage) -> [&'static str; 4] {
    let (w, h) = img.dimensions();
    // Sample inside each colour block, away from JPEG ringing.
    let in_by = (w.min(h) / 8).max(1);
    [
      nearest(*img.get_pixel(in_by, in_by)),
      nearest(*img.get_pixel(w - 1 - in_by, in_by)),
      nearest(*img.get_pixel(in_by, h - 1 - in_by)),
      nearest(*img.get_pixel(w - 1 - in_by, h - 1 - in_by)),
    ]
  }

  /// Check for the EXIF marker without parsing it.
  fn carries_exif(bytes: &[u8]) -> bool {
    const MARKER: &[u8] = b"Exif\0\0";
    bytes.windows(MARKER.len()).any(|w| w == MARKER)
  }

  /// Add a minimal EXIF orientation segment to a JPEG fixture.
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

  /// Encode a high-quality JPEG fixture.
  fn jpeg(img: &RgbImage) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 92);
    enc.encode_image(img).unwrap();
    buf
  }

  /// Check that thumbnails are contained, never cropped or padded.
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
