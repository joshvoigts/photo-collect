use std::time::{SystemTime, UNIX_EPOCH};

/// Days since the Unix epoch -> (year, month, day). Howard Hinnant's
/// `civil_from_days` algorithm; exact for the whole proleptic Gregorian
/// calendar, no dependencies.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
  let z = z + 719468;
  let era = if z >= 0 { z } else { z - 146096 } / 146097;
  let doe = (z - era * 146097) as u64; // [0, 146096]
  let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
  let y = yoe as i64 + era * 400;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
  let mp = (5 * doy + 2) / 153; // [0, 11], March-based year
  let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
  let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
  (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// (year, month, day) -> days since the Unix epoch. The inverse of
/// `civil_from_days`, same algorithm run backwards.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
  let y = if m <= 2 { y - 1 } else { y };
  let era = if y >= 0 { y } else { y - 399 } / 400;
  let yoe = y - era * 400; // [0, 399]
  let mp = if m > 2 { m - 3 } else { m + 9 } as i64; // [0, 11]
  let doy = (153 * mp + 2) / 5 + d as i64 - 1; // [0, 365]
  let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
  era * 146097 + doe - 719_468
}

/// Unix seconds -> ("20240714", "143022").
pub fn stamp_from_epoch(secs: i64) -> (String, String) {
  let days = secs.div_euclid(86_400);
  let rem = secs.rem_euclid(86_400);
  let (y, m, d) = civil_from_days(days);
  (
    format!("{y:04}{m:02}{d:02}"),
    format!(
      "{:02}{:02}{:02}",
      rem / 3600,
      (rem % 3600) / 60,
      rem % 60
    ),
  )
}

/// EXIF date-time ("2024:07:14 14:30:22") -> ("20240714", "143022").
/// Returns None for anything that does not parse sanely.
pub fn normalize_exif(s: &str) -> Option<(String, String)> {
  let (date, time) = s.split_once(' ')?;
  let d: Vec<&str> = date.split(':').collect();
  let t: Vec<&str> = time.split(':').collect();
  if d.len() != 3 || t.len() < 3 {
    return None;
  }
  let (y, mo, da): (u32, u32, u32) =
    (d[0].parse().ok()?, d[1].parse().ok()?, d[2].parse().ok()?);
  let (h, mi, se): (u32, u32, u32) =
    (t[0].parse().ok()?, t[1].parse().ok()?, t[2].parse().ok()?);
  if !(1970..=2200).contains(&y)
    || !(1..=12).contains(&mo)
    || !(1..=31).contains(&da)
    || h > 23
    || mi > 59
    || se > 60
  {
    return None;
  }
  Some((
    format!("{y:04}{mo:02}{da:02}"),
    format!("{h:02}{mi:02}{se:02}"),
  ))
}

/// Best available timestamp: EXIF date if present, else file mtime.
pub fn stamp(
  exif: Option<(String, String)>,
  mtime_ns: i64,
) -> (String, String) {
  exif.unwrap_or_else(|| {
    stamp_from_epoch(mtime_ns.div_euclid(1_000_000_000))
  })
}

/// Whether a stored `taken_at` is exactly what the mtime fallback would have
/// written for this file — which is how a row says, with no column recording it,
/// that its timestamp came from the filesystem rather than from EXIF.
///
/// The one place that question is asked, because two things derive from the
/// answer: the offset the library votes on, and which rows a session's span may
/// be measured across. A photo *with* EXIF whose stamp happens to land on the
/// same second as its mtime is classed with the fallback and positioned
/// identically either way; it only loses its vote on the offset.
pub fn from_fallback(stored: &str, mtime_ns: i64) -> bool {
  stored == taken_at(&stamp(None, mtime_ns))
}

/// The one-string spelling the manifest keeps in `photos.taken_at`, and the one
/// session ids are taken from.
pub fn taken_at(stamp: &(String, String)) -> String {
  format!("{}-{}", stamp.0, stamp.1)
}

/// A month's length, leap years included.
///
/// Stricter than `normalize_exif`, which only bounds the day at 31, and the
/// asymmetry is deliberate: whatever the writer emits is valid, so this only
/// ever fires on junk — and junk is worth less to the occasion grouper than a
/// phantom day would be. `20240231` has to come back as `None`, not as March 2.
fn days_in_month(y: i64, m: u32) -> u32 {
  const LEN: [u32; 12] =
    [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
  match m {
    2 if leap => 29,
    m => LEN[(m - 1) as usize],
  }
}

/// ("20240714", "143022") -> Unix seconds, the stamp read as if it were UTC.
/// The inverse of `stamp_from_epoch`.
///
/// Timezone-naive on purpose: comparing two stamps off the same clock needs no
/// zone, only the *difference* between two clocks does — which is what
/// `occasion` derives from a whole library rather than guessing per photo.
pub fn epoch_from_stamp(date: &str, time: &str) -> Option<i64> {
  if date.len() != 8 || time.len() != 6 {
    return None;
  }
  // `get`, not slicing: a multibyte character could put a slice boundary
  // inside one, and a stored stamp is data, not a promise.
  let at = |s: &str, from: usize| -> Option<u32> {
    s.get(from..from + 2)?.parse().ok()
  };
  let y: i64 = date.get(0..4)?.parse().ok()?;
  let (mo, d) = (at(date, 4)?, at(date, 6)?);
  let (h, mi, se) = (at(time, 0)?, at(time, 2)?, at(time, 4)?);
  if !(1970..=2200).contains(&y)
    || !(1..=12).contains(&mo)
    || !(1..=days_in_month(y, mo)).contains(&d)
    || h > 23
    || mi > 59
    || se > 60
  {
    return None;
  }
  Some(
    days_from_civil(y, mo, d) * 86_400
      + h as i64 * 3600
      + mi as i64 * 60
      + se as i64,
  )
}

/// The same, for the joined `taken_at` spelling.
pub fn epoch_from_taken_at(s: &str) -> Option<i64> {
  let (date, time) = s.split_once('-')?;
  epoch_from_stamp(date, time)
}

/// `taken_at` in the spelling EXIF uses for its date tags: `2024:07:14 14:30:22`.
///
/// The inverse of `normalize_exif`, and validated by `epoch_from_stamp` rather
/// than by a second set of bounds written here: a stamp that would not parse
/// coming back is not written into a file at all.
pub fn exif_datetime(taken: &str) -> Option<String> {
  let (date, time) = taken.split_once('-')?;
  epoch_from_stamp(date, time)?;
  Some(format!(
    "{}:{}:{} {}:{}:{}",
    date.get(0..4)?,
    date.get(4..6)?,
    date.get(6..8)?,
    time.get(0..2)?,
    time.get(2..4)?,
    time.get(4..6)?
  ))
}

/// "20240714-143022_a1b2c3d4" — sorts chronologically, and the phash suffix is
/// a visible dedup handle. The suffix is the high 32 bits, matching the leading
/// characters of the manifest's full 64-bit phash. The manifest holds the full
/// provenance, so the name stays short.
pub fn output_stem(stamp: &(String, String), phash: u64) -> String {
  format!("{}-{}_{:08x}", stamp.0, stamp.1, (phash >> 32) as u32)
}

/// Name for the `n`th attempt at `stem`: the bare stem first, then "-2", "-3",
/// used when the name is already taken by another photo.
pub fn variant(stem: &str, n: u32) -> String {
  if n <= 1 {
    format!("{stem}.jpg")
  } else {
    format!("{stem}-{n}.jpg")
  }
}

pub fn now_secs() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_secs() as i64)
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The stamp written into `DateTimeOriginal` has to survive the trip back
  /// through `normalize_exif`, or the capture date in a file is a claim nothing can
  /// check. Junk is refused rather than written at all.
  #[test]
  fn exif_datetime_is_the_spelling_normalize_exif_reads() {
    assert_eq!(
      exif_datetime("20240714-143022").as_deref(),
      Some("2024:07:14 14:30:22")
    );
    let round = exif_datetime("20240229-000000").unwrap();
    assert_eq!(normalize_exif(&round).unwrap().0, "20240229");
    assert_eq!(exif_datetime("20240231-000000"), None, "not a day");
    assert_eq!(exif_datetime("2024-07-14"), None, "no time to write");
  }

  #[test]
  fn epoch_dates() {
    assert_eq!(civil_from_days(0), (1970, 1, 1));
    assert_eq!(civil_from_days(19918), (2024, 7, 14));
    assert_eq!(civil_from_days(-1), (1969, 12, 31));
    assert_eq!(
      stamp_from_epoch(0),
      ("19700101".to_string(), "000000".to_string())
    );
    assert_eq!(
      stamp_from_epoch(1_720_967_422),
      ("20240714".to_string(), "143022".to_string())
    );
  }

  #[test]
  fn exif_normalization() {
    assert_eq!(
      normalize_exif("2024:07:14 14:30:22"),
      Some(("20240714".to_string(), "143022".to_string()))
    );
    assert_eq!(normalize_exif("2024:07:14 14:30:22\0"), None); // NUL-padded values are trimmed upstream; a raw NUL here means garbage
    assert_eq!(normalize_exif("not a date"), None);
    assert_eq!(normalize_exif("2024:99:99 99:99:99"), None);
  }

  #[test]
  fn stamp_falls_back_to_mtime() {
    let s = stamp(Some(("20240714".into(), "143022".into())), 0);
    assert_eq!(s, ("20240714".to_string(), "143022".to_string()));
    let s = stamp(None, 1_720_967_422_000_000_000);
    assert_eq!(s, ("20240714".to_string(), "143022".to_string()));
  }

  #[test]
  fn name_shape() {
    let stem = output_stem(
      &("20240714".to_string(), "143022".to_string()),
      0xa1b2c3d4_e0f10203,
    );
    assert_eq!(stem, "20240714-143022_a1b2c3d4");
    assert_eq!(variant(&stem, 1), "20240714-143022_a1b2c3d4.jpg");
    assert_eq!(variant(&stem, 2), "20240714-143022_a1b2c3d4-2.jpg");
    assert_eq!(
      taken_at(&stamp(None, 1_720_967_422_000_000_000)),
      "20240714-143022"
    );
  }

  /// Session ids are taken from `taken_at` and compared as moments, so the
  /// round trip has to be exact — including the leap days and the new year,
  /// which is where a hand-rolled calendar usually breaks.
  #[test]
  fn stamp_and_epoch_are_inverses() {
    for secs in [
      0,
      1_720_967_422,
      1_704_067_199, // 2023-12-31 23:59:59
      1_704_067_200, // 2024-01-01 00:00:00
      1_709_164_800, // 2024-02-29 00:00:00
      1_709_251_199, // 2024-02-29 23:59:59
      2_147_483_647, // 2038: the classic
    ] {
      let (date, time) = stamp_from_epoch(secs);
      assert_eq!(
        epoch_from_stamp(&date, &time),
        Some(secs),
        "{date}-{time}"
      );
    }
    assert_eq!(
      epoch_from_taken_at("20240714-143022"),
      Some(1_720_967_422)
    );
  }

  /// Which clock a stored stamp came from — the one test both the offset vote
  /// and a session's span now rely on.
  #[test]
  fn a_row_that_matches_the_fallback_admits_it_has_no_exif() {
    let ns = 1_720_967_422_000_000_000_i64; // 2024-07-14 14:30:22 UTC
    assert!(from_fallback("20240714-143022", ns));
    // The same instant five hours east, off a camera that stamps local time: a
    // different family, and the grouping treats it as one.
    assert!(!from_fallback("20240714-193022", ns));
    // A few seconds of shutter-to-write drift is enough to separate the two,
    // which is why the offset vote buckets rather than compares exactly.
    assert!(!from_fallback("20240714-143022", ns + 2_000_000_000));
    assert!(!from_fallback("sometime in june", ns));
  }

  /// A stored stamp is data, not a promise: junk has to come back as `None`
  /// rather than as a moment in 1970 or a panic.
  #[test]
  fn unparseable_stamps_are_none() {
    for bad in [
      "",
      "20240714",
      "2024071-",
      "20240714-14302",
      "20241332-000000", // month 13
      "20240714-250000", // hour 25
      "20240714-143070", // second 70
      // Days a calendar does not have. These are the ones that would otherwise
      // come back as a real moment a few days on, and land a photo on a phantom
      // afternoon rather than outside the grouping.
      "20240231-000000", // Feb 31, in a leap year at that
      "20230229-000000", // Feb 29, not in a common year
      "21000229-000000", // 2100 is divisible by 4 and not a leap year
      "20240431-000000", // April has 30
      "19691231-235959", // before the range the writer uses
      "22010101-000000",
      "20é4123-143022", // multibyte: no slice may straddle it
      "abcdefgh-ijklmn",
    ] {
      assert_eq!(epoch_from_taken_at(bad), None, "{bad}");
    }
  }
}
