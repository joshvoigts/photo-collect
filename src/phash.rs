use image::{
    imageops::{self, FilterType},
    RgbImage,
};
use std::cmp::Ordering;
use std::f64::consts::PI;

const SIZE: usize = 32; // DCT size
const KEEP: usize = 8; // low-frequency block kept (KEEP*KEEP - 1 bits, DC excluded)

/// 64-bit perceptual hash: grayscale luma, 32x32, 2-D DCT, threshold the
/// low-frequency 8x8 block (minus DC) at its median. Robust to recompression,
/// resizing, and format changes; that robustness is the point — the same shot
/// saved as JPEG, RAW, or HEIC hashes (nearly) alike.
pub fn phash(img: &RgbImage) -> u64 {
    let small: RgbImage = imageops::resize(img, SIZE as u32, SIZE as u32, FilterType::Triangle);
    let mut g = [[0f64; SIZE]; SIZE];
    for (x, y, p) in small.enumerate_pixels() {
        g[y as usize][x as usize] = 0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64;
    }
    dct2d(&mut g);

    let mut coeffs = Vec::with_capacity(KEEP * KEEP - 1);
    for (y, row) in g.iter().enumerate().take(KEEP) {
        for (x, &v) in row.iter().take(KEEP).enumerate() {
            if x != 0 || y != 0 {
                coeffs.push(v);
            }
        }
    }
    let mut sorted = coeffs.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let median = sorted[sorted.len() / 2];

    let mut hash = 0u64;
    for (i, c) in coeffs.iter().enumerate() {
        if *c > median {
            hash |= 1 << i;
        }
    }
    hash
}

pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// In-place 2-D DCT-II via row pass then column pass. The column pass is
/// inherently index-based; iterators would only obscure the access pattern.
#[allow(clippy::needless_range_loop)]
fn dct2d(m: &mut [[f64; SIZE]; SIZE]) {
    let mut cos = [[0f64; SIZE]; SIZE];
    for k in 0..SIZE {
        for i in 0..SIZE {
            cos[k][i] = (((2 * i + 1) as f64) * (k as f64) * PI / ((2 * SIZE) as f64)).cos();
        }
    }
    for y in 0..SIZE {
        let src = m[y]; // copy the row; we overwrite it in place
        for k in 0..SIZE {
            let mut s = 0.0;
            for i in 0..SIZE {
                s += src[i] * cos[k][i];
            }
            m[y][k] = s;
        }
    }
    for x in 0..SIZE {
        let mut col = [0f64; SIZE];
        for y in 0..SIZE {
            col[y] = m[y][x];
        }
        for k in 0..SIZE {
            let mut s = 0.0;
            for i in 0..SIZE {
                s += col[i] * cos[k][i];
            }
            m[k][x] = s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;

    /// Deterministic 64x48 test image: gradient plus a bright disc.
    fn test_image() -> RgbImage {
        let mut img = RgbImage::new(64, 48);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let dx = x as i32 - 32;
            let dy = y as i32 - 24;
            let in_disc = dx * dx + dy * dy < 144;
            *p = if in_disc {
                image::Rgb([255, 255, 255])
            } else {
                image::Rgb([(x * 4) as u8, (y * 5) as u8, 128])
            };
        }
        img
    }

    fn checkerboard() -> RgbImage {
        let mut img = RgbImage::new(64, 48);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let v = if (x / 4 + y / 4) % 2 == 0 { 255 } else { 0 };
            *p = image::Rgb([v, v, v]);
        }
        img
    }

    #[test]
    fn deterministic() {
        assert_eq!(phash(&test_image()), phash(&test_image()));
    }

    #[test]
    fn survives_jpeg_roundtrip() {
        let img = test_image();
        let mut buf = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut buf, 90);
        enc.encode_image(&img).unwrap();
        let reloaded = image::load_from_memory(&buf).unwrap().to_rgb8();
        let d = hamming(phash(&img), phash(&reloaded));
        assert!(d <= 6, "jpeg roundtrip changed hash by {d} bits");
    }

    #[test]
    fn unrelated_images_are_far() {
        let d = hamming(phash(&test_image()), phash(&checkerboard()));
        assert!(d >= 15, "expected large distance, got {d}");
    }

    #[test]
    fn hamming_basics() {
        assert_eq!(hamming(0, u64::MAX), 64);
        assert_eq!(hamming(0b1010, 0b1001), 2);
        assert_eq!(hamming(42, 42), 0);
    }
}
