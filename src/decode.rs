//! Decode photos, apply orientation, and resize them.
//!
//! See [the decoder notes](../docs/internals.md#decode).
use anyhow::{bail, Context, Result};
use image::{
  imageops::{self, FilterType},
  ImageFormat, RgbImage,
};
use std::fmt::{self, Display, Formatter};
use std::io::Cursor;
use std::path::Path;
#[cfg(feature = "heic")]
use zune_heic::zune_core::colorspace::ColorSpace;

/// A photo format we know how to decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
  Jpeg,
  Png,
  Tiff,
  Heic,
  Raw,
}

impl Format {
  /// All known formats.
  pub const ALL: [Format; 5] = [
    Format::Jpeg,
    Format::Png,
    Format::Tiff,
    Format::Heic,
    Format::Raw,
  ];

  pub fn as_str(self) -> &'static str {
    match self {
      Format::Jpeg => "jpeg",
      Format::Png => "png",
      Format::Tiff => "tiff",
      Format::Heic => "heic",
      Format::Raw => "raw",
    }
  }

  /// Parse a stored format name.
  pub fn parse(text: &str) -> Option<Format> {
    Format::ALL.into_iter().find(|f| f.as_str() == text)
  }

  /// Optional feature required by this format, if any.
  pub fn feature(self) -> Option<&'static str> {
    match self {
      Format::Heic => Some("heic"),
      Format::Raw => Some("raw"),
      _ => None,
    }
  }

  /// Whether this build includes the decoder.
  pub fn supported(self) -> bool {
    match self {
      Format::Jpeg | Format::Png | Format::Tiff => true,
      Format::Heic => cfg!(feature = "heic"),
      Format::Raw => cfg!(feature = "raw"),
    }
  }
}

impl Display for Format {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}

/// Classify by file extension, case-insensitively.
pub fn format_for_ext(path: &Path) -> Option<Format> {
  let ext = path.extension()?.to_str()?.to_ascii_lowercase();
  match ext.as_str() {
    "jpg" | "jpeg" => Some(Format::Jpeg),
    "png" => Some(Format::Png),
    "tif" | "tiff" => Some(Format::Tiff),
    "heic" | "heif" => Some(Format::Heic),
    // Recognize RAW files even when this build cannot decode them.
    "cr2" | "cr3" | "crw" | "nef" | "nrw" | "dng" | "arw" | "arq"
    | "srf" | "sr2" | "raf" | "orf" | "rw2" | "pef" | "dcr"
    | "kdc" | "mos" | "mef" | "mrw" | "srw" | "iiq" | "erf"
    | "3fr" => Some(Format::Raw),
    _ => None,
  }
}

/// Decoded image and available capture metadata.
pub struct Decoded {
  pub image: RgbImage,
  /// Original dimensions after orientation, before resizing.
  pub size: (u32, u32),
  /// Raw EXIF capture date, if present.
  pub exif_date: Option<String>,
}

/// Decode, apply EXIF orientation, and resize so the long side is at most
/// `long_side` pixels (never upscales).
pub fn decode(
  path: &Path,
  bytes: &[u8],
  long_side: u32,
) -> Result<Decoded> {
  // Report empty or interrupted copies directly.
  if bytes.is_empty() {
    bail!("empty file (0 bytes)");
  }
  let format =
    format_for_ext(path).context("unrecognized photo format")?;
  let (img, exif_date) = match format {
    Format::Jpeg | Format::Png | Format::Tiff => {
      decode_raster(bytes, format, path)?
    }
    #[cfg(feature = "heic")]
    Format::Heic => decode_heic(bytes)?,
    #[cfg(feature = "raw")]
    Format::Raw => decode_raw(bytes)?,
    // Report formats whose decoder was not compiled in.
    #[allow(unreachable_patterns)]
    f => bail!(
      "{f} support is not compiled in; rebuild with --features {}",
      f.feature().expect(
        "`decode` fell through for a format that needs no feature"
      )
    ),
  };
  let size = (img.width(), img.height());
  Ok(Decoded {
    image: fit(img, long_side),
    size,
    exif_date,
  })
}

/// Fit within `long_side` without cropping, padding, or upscaling.
pub(crate) fn fit(img: RgbImage, long_side: u32) -> RgbImage {
  let (w, h) = (img.width(), img.height());
  let long = w.max(h);
  if long == 0 || long <= long_side {
    return img;
  }
  let (nw, nh) = if w >= h {
    (
      long_side,
      ((long_side as u64 * h as u64) / w as u64).max(1) as u32,
    )
  } else {
    (
      ((long_side as u64 * w as u64) / h as u64).max(1) as u32,
      long_side,
    )
  };
  let out: RgbImage =
    imageops::resize(&img, nw, nh, FilterType::Lanczos3);
  out
}

fn decode_raster(
  bytes: &[u8],
  format: Format,
  path: &Path,
) -> Result<(RgbImage, Option<String>)> {
  let hinted = match format {
    Format::Jpeg => ImageFormat::Jpeg,
    Format::Png => ImageFormat::Png,
    Format::Tiff => ImageFormat::Tiff,
    _ => unreachable!("raster formats only"),
  };
  // Fall back to content detection for mislabeled files.
  let dyn_img = image::load_from_memory_with_format(bytes, hinted)
    .or_else(|_| image::load_from_memory(bytes))
    .with_context(|| format!("decoding {}", path.display()))?;
  let (orientation, date) = read_exif(bytes).unwrap_or((1, None));
  let mut rgb = dyn_img.to_rgb8();
  apply_orientation(&mut rgb, orientation);
  Ok((rgb, date))
}

/// Read orientation and date from EXIF when present.
fn read_exif(bytes: &[u8]) -> Option<(u16, Option<String>)> {
  use exif::{In, Reader, Tag, Value};
  let mut cursor = Cursor::new(bytes);
  let exif = Reader::new().read_from_container(&mut cursor).ok()?;
  // Accept BYTE, SHORT, and LONG orientation values.
  let orientation = exif
    .get_field(Tag::Orientation, In::PRIMARY)
    .and_then(|f| f.value.get_uint(0))
    .unwrap_or(1) as u16;
  let date = [Tag::DateTimeOriginal, Tag::DateTime]
    .into_iter()
    .filter_map(|t| exif.get_field(t, In::PRIMARY))
    .find_map(|f| match &f.value {
      Value::Ascii(v) => v
        .first()
        .map(|b| {
          String::from_utf8_lossy(b)
            .trim_end_matches('\0')
            .to_string()
        })
        .filter(|s| s.len() >= 19),
      _ => None,
    });
  Some((orientation, date))
}

#[cfg(feature = "heic")]
fn decode_heic(bytes: &[u8]) -> Result<(RgbImage, Option<String>)> {
  use anyhow::anyhow;
  use zune_heic::zune_core::bytestream::ZCursor;
  use zune_heic::zune_core::options::DecoderOptions;
  use zune_heic::HeifDecoder;

  // Use deterministic software decoding so hashes match across platforms.
  let options =
    DecoderOptions::default().hvec_set_use_videotoolbox(false);
  let mut decoder =
    HeifDecoder::new_with_options(ZCursor::new(bytes), options);
  decoder
    .decode_headers()
    .map_err(|e| anyhow!("heic headers: {e:?}"))?;
  let width = decoder.width().context("heic: missing width")?;
  let height = decoder.height().context("heic: missing height")?;
  let colorspace =
    decoder.colorspace().context("heic: missing colorspace")?;
  // The decoder already applies crop, rotation, and mirroring.
  let pixels = decoder
    .decode()
    .map_err(|e| anyhow!("heic decode: {e:?}"))?;
  let (channels, has_alpha) = match colorspace {
    ColorSpace::RGB => (3usize, false),
    ColorSpace::Luma => (1, false),
    ColorSpace::RGBA => (3, true),
    ColorSpace::LumaA => (1, true),
    other => bail!("unsupported heic colorspace: {other:?}"),
  };
  let rgb = heic_to_rgb(width, height, channels, has_alpha, &pixels)?;
  // Only the EXIF date remains to be read.
  let (_, date) = read_exif(bytes).unwrap_or((1, None));
  Ok((rgb, date))
}

/// Convert decoder samples to RGB, flattening alpha onto white.
#[cfg(feature = "heic")]
fn heic_to_rgb(
  width: usize,
  height: usize,
  channels: usize,
  has_alpha: bool,
  pixels: &[u8],
) -> Result<RgbImage> {
  let mut out = Vec::with_capacity(width * height * 3);
  match (channels, has_alpha) {
        (3, false) => out.extend_from_slice(pixels),
        (1, false) => {
            for &g in pixels {
                out.extend_from_slice(&[g, g, g]);
            }
        }
        (3, true) => {
            for px in pixels.chunks_exact(4) {
                let a = px[3] as u32;
                for &c in px.iter().take(3) {
                    let v = (c as u32 * a + 255 * (255 - a)) / 255;
                    out.push(v as u8);
                }
            }
        }
        (1, true) => {
            for px in pixels.chunks_exact(2) {
                let g = px[0] as u32;
                let a = px[1] as u32;
                let v = (g * a + 255 * (255 - a)) / 255;
                out.extend_from_slice(&[v as u8, v as u8, v as u8]);
            }
        }
        _ => bail!("unsupported heic layout: {channels} channels, alpha={has_alpha}"),
    }
  RgbImage::from_raw(width as u32, height as u32, out)
    .context("heic decode returned unexpected pixel count")
}

#[cfg(feature = "raw")]
fn decode_raw(bytes: &[u8]) -> Result<(RgbImage, Option<String>)> {
  use anyhow::anyhow;
  use rawler::{
    decoders::RawDecodeParams, imgop::develop::RawDevelop,
    rawsource::RawSource,
  };

  let source = RawSource::new_from_slice(bytes);
  let decoder = rawler::get_decoder(&source)
    .map_err(|e| anyhow!("raw: no decoder for this file: {e:?}"))?;
  let params = RawDecodeParams::default();
  let rawimage = decoder
    .raw_image(&source, &params, false)
    .map_err(|e| anyhow!("raw decode failed: {e:?}"))?;
  // Develop to 16-bit sRGB before converting to RGB8.
  let intermediate = RawDevelop::default()
    .develop_intermediate(&rawimage)
    .map_err(|e| anyhow!("raw develop failed: {e:?}"))?;
  let dyn_img = intermediate
    .to_dynamic_image()
    .context("raw develop produced no image")?;
  let mut img = dyn_img.to_rgb8();
  // RAW is TIFF-based; check for double orientation if rawler changes.
  let (orientation, date) = read_exif(bytes).unwrap_or((1, None));
  apply_orientation(&mut img, orientation);
  Ok((img, date))
}

/// Apply an EXIF orientation value (1–8) to make pixels upright.
pub fn apply_orientation(img: &mut RgbImage, orientation: u16) {
  match orientation {
    1 => {}
    2 => flip_horizontal(img),
    3 => rotate_180(img),
    4 => flip_vertical(img),
    5 => {
      rotate_cw(img);
      flip_horizontal(img);
    }
    6 => rotate_cw(img),
    7 => {
      rotate_cw(img);
      flip_vertical(img);
    }
    8 => {
      rotate_cw(img);
      rotate_cw(img);
      rotate_cw(img);
    }
    _ => {}
  }
}

fn rotate_cw(img: &mut RgbImage) {
  let (w, h) = (img.width() as usize, img.height() as usize);
  let src = img.as_raw().clone();
  let mut out = vec![0u8; w * h * 3];
  for r in 0..w {
    for c in 0..h {
      let si = ((h - 1 - c) * w + r) * 3;
      let di = (r * h + c) * 3;
      out[di..di + 3].copy_from_slice(&src[si..si + 3]);
    }
  }
  *img = RgbImage::from_raw(h as u32, w as u32, out)
    .expect("rotate: pixel count mismatch");
}

fn rotate_180(img: &mut RgbImage) {
  flip_vertical(img);
  flip_horizontal(img);
}

fn flip_horizontal(img: &mut RgbImage) {
  let (w, h) = (img.width() as usize, img.height() as usize);
  let data = img.as_mut();
  for y in 0..h {
    for i in 0..w / 2 {
      let a = y * w * 3 + i * 3;
      let b = y * w * 3 + (w - 1 - i) * 3;
      data.swap(a, b);
      data.swap(a + 1, b + 1);
      data.swap(a + 2, b + 2);
    }
  }
}

fn flip_vertical(img: &mut RgbImage) {
  let (w, h) = (img.width() as usize, img.height() as usize);
  let data = img.as_mut();
  for y in 0..h / 2 {
    for i in 0..w * 3 {
      let a = y * w * 3 + i;
      let b = (h - 1 - y) * w * 3 + i;
      data.swap(a, b);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use image::codecs::jpeg::JpegEncoder;

  /// Two-by-two image with distinct corner pixels.
  fn two_by_two() -> RgbImage {
    RgbImage::from_raw(
      2,
      2,
      vec![
        255, 0, 0, 0, 255, 0, // a b
        0, 0, 255, 255, 255, 0, // c d
      ],
    )
    .unwrap()
  }

  fn pixels(img: &RgbImage) -> Vec<[u8; 3]> {
    img.pixels().map(|p| p.0).collect()
  }

  #[test]
  fn rotate_90_cw() {
    let mut img = two_by_two();
    rotate_cw(&mut img);
    // c a / d b
    assert_eq!(
      pixels(&img),
      vec![[0, 0, 255], [255, 0, 0], [255, 255, 0], [0, 255, 0]]
    );
  }

  /// Check all eight EXIF orientation values.
  ///
  /// That is what makes this a table rather than a smoke test: an assertion about where
  /// the red pixel lands is an assertion about the frame, and it is the only kind that
  /// separates 5, 6, 7 and 8, which all share one pair of dimensions. Which matters
  /// because this is not the family's only copy of the eight cases — `photo-frame` holds
  /// its own and rotates at draw time instead of at decode time — and two repositories
  /// each keeping the table is fine while both are pinned to corner destinations. It is
  /// prose otherwise, and prose does not fail a build.
  ///
  /// The two spell the diagonal cases differently: "turn clockwise, then mirror" here,
  /// "mirror, then turn" there. Worked through, `rotate_cw` then `flip_horizontal` is the
  /// transpose and `rotate_cw` then `flip_vertical` the transverse, which is exactly what
  /// 5 and 7 are — the same transform under two names, agreeing at the corners, which is
  /// where a wall notices.
  #[test]
  fn orientation_maps() {
    let expect = |o: u16| {
      let mut img = two_by_two();
      apply_orientation(&mut img, o);
      pixels(&img)
    };
    // a b / c d
    assert_eq!(
      expect(1),
      vec![[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]]
    );
    // b a / d c
    assert_eq!(
      expect(2),
      vec![[0, 255, 0], [255, 0, 0], [255, 255, 0], [0, 0, 255]]
    );
    // d c / b a
    assert_eq!(
      expect(3),
      vec![[255, 255, 0], [0, 0, 255], [0, 255, 0], [255, 0, 0]]
    );
    // c d / a b
    assert_eq!(
      expect(4),
      vec![[0, 0, 255], [255, 255, 0], [255, 0, 0], [0, 255, 0]]
    );
    // a c / b d  (transpose)
    assert_eq!(
      expect(5),
      vec![[255, 0, 0], [0, 0, 255], [0, 255, 0], [255, 255, 0]]
    );
    // c a / d b
    assert_eq!(
      expect(6),
      vec![[0, 0, 255], [255, 0, 0], [255, 255, 0], [0, 255, 0]]
    );
    // d b / c a  (transverse)
    assert_eq!(
      expect(7),
      vec![[255, 255, 0], [0, 255, 0], [0, 0, 255], [255, 0, 0]]
    );
    // b d / a c
    assert_eq!(
      expect(8),
      vec![[0, 255, 0], [255, 255, 0], [255, 0, 0], [0, 0, 255]]
    );
  }

  #[test]
  fn format_detection() {
    assert_eq!(
      format_for_ext(Path::new("a/b/photo.JPG")),
      Some(Format::Jpeg)
    );
    assert_eq!(
      format_for_ext(Path::new("x.heif")),
      Some(Format::Heic)
    );
    assert_eq!(
      format_for_ext(Path::new("x.TIFF")),
      Some(Format::Tiff)
    );
    assert_eq!(format_for_ext(Path::new("x.dng")), Some(Format::Raw));
    assert_eq!(format_for_ext(Path::new("notes.txt")), None);
    assert_eq!(format_for_ext(Path::new("noext")), None);
  }

  /// An empty keeper is not a decoding mystery: it has no bytes to be a format.
  /// Saying so beats image-rs's generic "format could not be determined", which is
  /// what the thumbnail pass used to print about the zero-byte files a lost write
  /// left behind.
  #[test]
  fn an_empty_file_is_not_a_photo() {
    let err = match decode(Path::new("a.jpg"), &[], 100) {
      Err(e) => format!("{e:#}"),
      Ok(_) => panic!("an empty file decoded as a photo"),
    };
    assert!(err.contains("empty file (0 bytes)"), "{err}");
  }

  /// The RAW list is the optional decoder's list, so it is long. A Sony ARW
  /// and a Leica RW2 are as much a photo library's property as a Canon CR2,
  /// and naming them in a build *without* the feature is the point: the walk
  /// finds them, the manifest calls them `unsupported`, and turning the
  /// feature on is a re-run rather than a discovery.
  #[test]
  fn every_raw_extension_the_decoder_reads_is_a_photo() {
    for ext in [
      "CR2", "cr3", "crw", "nef", "nrw", "dng", "arw", "arq", "srf",
      "sr2", "RAF", "orf", "rw2", "pef", "dcr", "kdc", "mos", "mef",
      "mrw", "srw", "iiq", "erf", "3fr",
    ] {
      assert_eq!(
        format_for_ext(Path::new(&format!("x.{ext}"))),
        Some(Format::Raw),
        "{ext} is a RAW the decoder reads"
      );
    }
  }

  /// A row's `format` column is written from [`Format::as_str`] and read back
  /// by [`Format::parse`], so the two have to be each other's inverse. A name
  /// from a newer build is not a format, and saying so is a `None` rather than
  /// a panic.
  ///
  /// Off [`Format::ALL`] rather than a spelled-out list: the point is that the
  /// one table has no second copy to fall out of step with, and a list written
  /// here as well would only agree with the type by luck.
  #[test]
  fn a_format_round_trips_through_its_own_name() {
    for f in Format::ALL {
      assert_eq!(Format::parse(f.as_str()), Some(f));
    }
    assert_eq!(Format::parse(""), None);
    assert_eq!(Format::parse("avif"), None);
  }

  /// What a build can read, and what it says about what it cannot. The two
  /// gated answers are spelled from the features rather than hard-coded, so
  /// this holds in a `--features raw` build and a `--no-default-features` one
  /// alike — which is the same trick the queue's table test plays.
  #[test]
  fn a_build_says_what_it_can_read() {
    assert!(Format::Jpeg.supported());
    assert!(Format::Png.supported());
    assert!(Format::Tiff.supported());
    assert_eq!(Format::Heic.supported(), cfg!(feature = "heic"));
    assert_eq!(Format::Raw.supported(), cfg!(feature = "raw"));

    // The one direction the two answers have to agree in, over the whole type:
    // a format that names no feature is never the one this build is missing, so
    // the catch-all in `decode` always has a real feature to send an operator
    // off to build. The other direction is not an invariant and is not asserted
    // — naming a feature only says a build *could* leave that decoder out.
    for f in Format::ALL {
      assert!(
        f.feature().is_some() || f.supported(),
        "{f} needs no feature to be read, so it should not be the one this \
         build cannot read"
      );
    }

    let err = match decode(Path::new("x.dng"), b"junk", 512) {
      Ok(_) => panic!("a RAW made of junk bytes decoded"),
      Err(e) => e,
    };
    if cfg!(feature = "raw") {
      assert!(
        !err.to_string().contains("not compiled in"),
        "a build with the decoder fails on the bytes rather than on the \
         build: {err}"
      );
    } else {
      assert_eq!(
        err.to_string(),
        "raw support is not compiled in; rebuild with --features raw"
      );
    }
  }

  #[test]
  fn resize_never_upscales() {
    let img = RgbImage::new(10, 20);
    let out = fit(img, 2048);
    assert_eq!((out.width(), out.height()), (10, 20));
  }

  #[test]
  fn resize_long_side() {
    let img = RgbImage::new(4000, 2000);
    let out = fit(img, 2048);
    assert_eq!((out.width(), out.height()), (2048, 1024));
  }

  #[test]
  fn exif_orientation_of_synthetic_jpeg() {
    // Sanity: a JPEG without EXIF reads as orientation 1 / no date.
    let mut buf = Vec::new();
    let img = RgbImage::new(4, 4);
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 92);
    enc.encode_image(&img).unwrap();
    let (o, d) = read_exif(&buf).unwrap_or((1, None));
    assert_eq!(o, 1);
    assert!(d.is_none());
  }

  #[cfg(feature = "heic")]
  #[test]
  fn heic_to_rgb_passthrough() {
    // 2x1 colour, no alpha: samples are already RGB.
    let img =
      heic_to_rgb(2, 1, 3, false, &[1, 2, 3, 4, 5, 6]).unwrap();
    assert_eq!(pixels(&img), vec![[1, 2, 3], [4, 5, 6]]);
  }

  #[cfg(feature = "heic")]
  #[test]
  fn heic_to_rgb_luma() {
    // 2x1 greyscale: each sample replicated across R,G,B.
    let img = heic_to_rgb(2, 1, 1, false, &[100, 200]).unwrap();
    assert_eq!(pixels(&img), vec![[100, 100, 100], [200, 200, 200]]);
  }

  #[cfg(feature = "heic")]
  #[test]
  fn heic_to_rgb_rgba_flattens_on_white() {
    // Opaque red stays red; fully transparent black becomes white.
    let img =
      heic_to_rgb(2, 1, 3, true, &[255, 0, 0, 255, 0, 0, 0, 0])
        .unwrap();
    assert_eq!(pixels(&img), vec![[255, 0, 0], [255, 255, 255]]);
  }

  #[cfg(feature = "heic")]
  #[test]
  fn heic_to_rgb_luma_a_flattens_on_white() {
    // Opaque grey 200 stays; fully transparent grey 100 becomes white.
    let img =
      heic_to_rgb(2, 1, 1, true, &[200, 255, 100, 0]).unwrap();
    assert_eq!(pixels(&img), vec![[200, 200, 200], [255, 255, 255]]);
  }
}
