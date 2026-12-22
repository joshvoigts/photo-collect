use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Offsets from UTC are whole hours or fractions of a quarter-hour (India is
/// +5:30, Nepal +5:45), so the difference between an EXIF stamp and the same
/// moment's mtime is bucketed in quarter-hours: fine enough for every zone
/// actually in use, coarse enough that the few seconds of drift between a
/// shutter and a file write cannot move a photo into another bucket.
const QUARTER_HOURS: i64 = 15 * 60;

/// Nanoseconds in a second: the conversion between a stored `mtime_ns` and the
/// seconds every timestamp in this tool is finally compared in.
pub(crate) const NANOS: i64 = 1_000_000_000;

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
  exif.unwrap_or_else(|| stamp_from_epoch(mtime_ns.div_euclid(NANOS)))
}

/// Whether a stored `taken_at` is exactly what the mtime fallback would have
/// written for this file — which is how a row says, with no column recording it,
/// that its timestamp came from the filesystem rather than from EXIF.
///
/// The one place that question is asked, because two things derive from the
/// answer: the offset the library votes on, and which rows an occasion's span may
/// be measured across. A photo *with* EXIF whose stamp happens to land on the
/// same second as its mtime is classed with the fallback and positioned
/// identically either way; it only loses its vote on the offset.
pub fn from_fallback(stored: &str, mtime_ns: i64) -> bool {
  stored == taken_at(&stamp(None, mtime_ns))
}

/// How off this library's clock is: the most common difference between an
/// EXIF stamp and the same photo's file mtime, and how many photos agreed.
///
/// **The only correct answer to that question, and the only one here.** EXIF
/// stamps are local and the mtime fallback is UTC, so one afternoon photographed
/// both ways reads as two days. Nothing is configured and nothing is stored: the
/// base is already in the rows, because [`from_fallback`] says which of them came
/// from EXIF, and `taken_at - mtime` on one of those *is* that camera's offset
/// from UTC plus a few seconds of drift the bucketing absorbs. The mode over a
/// library is the library's own answer, so no timezone database ships and no
/// column records what can be measured — and a derived value that turns out wrong
/// is re-derivable, where a stored one would be a lie with a timestamp on it.
///
/// Takes `(taken_at, mtime_ns)` pairs: the two stamps every row carries, spelled
/// as the manifest and a `sqlite3` query spell them, so a caller that buckets by
/// capture time has nothing to prepare before asking. Returns
/// `(offset_seconds, agreed)`, and `(0, 0)` when nothing here has EXIF to
/// compare against.
///
/// A library spanning a daylight-savings boundary has two peaks an hour apart and
/// the vote can only pick one. Survivable rather than solved: a whole season
/// moves together, so the occasions inside it stay whole, and the lost hour only
/// bites where a photo positioned by its mtime sits within an hour of a gap limit.
pub fn offset<'a>(
  rows: impl IntoIterator<Item = (&'a str, i64)>,
) -> (i64, usize) {
  let mut buckets: HashMap<i64, usize> = HashMap::new();
  for (taken_at, mtime_ns) in rows {
    let mtime = mtime_ns.div_euclid(NANOS);
    // `mtime > 0`: a source that could not be stat'd carries no information
    // about a clock. A photo whose mtime was rewritten by a copy does carry a
    // difference, but it is a story about the copy, not about the timezone —
    // and it cannot win a vote against the thousands that were never moved.
    // Asked first because [`from_fallback`] formats two strings to answer, and
    // this is a pass over every row in the library.
    if mtime <= 0 || from_fallback(taken_at, mtime_ns) {
      continue;
    }
    let Some(raw) = epoch_from_taken_at(taken_at) else {
      continue;
    };
    // Rounded, not floored: EXIF is truncated to the second and a copy's mtime
    // is written later than the shutter, so the differences cluster just
    // *under* the true offset and flooring them would shift the library by 15
    // minutes.
    let bucket =
      (raw - mtime + QUARTER_HOURS / 2).div_euclid(QUARTER_HOURS);
    *buckets.entry(bucket).or_default() += 1;
  }
  // A total order, so the same library settles the same way every run: the more
  // common bucket, then the smaller skew, then the lower offset. Without that
  // last step a library split exactly evenly between, say, +5h and -5h would be
  // decided by `HashMap` iteration order, which changes between runs and would
  // quietly regroup the whole library each time.
  let (bucket, agreed) = buckets
    .into_iter()
    .max_by_key(|(bucket, n)| {
      (*n, Reverse(bucket.abs()), Reverse(*bucket))
    })
    .unwrap_or((0, 0));
  (bucket * QUARTER_HOURS, agreed)
}

/// The one-string spelling the manifest keeps in `photos.taken_at`, and the one
/// occasion ids are taken from.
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

/// "20240714-143022_a1b2c3d4" — the capture second, then a visible dedup handle: the
/// high 32 bits of the perceptual hash, matching the leading characters of the
/// manifest's full 64-bit one. The manifest holds the whole provenance, so the name
/// stays short.
///
/// **The ordering is part of the format, not a property of it.** The first fifteen
/// characters are the stamp, they come first, and everything else — the hash, then any
/// `-2` a collision adds — is behind them. So a flat folder of these names, listed, *is*
/// a timeline, and a reader that wants keepers in capture order needs a directory
/// listing rather than this tool's database or a pass over forty thousand files reading
/// their `DateTimeOriginal`.
///
/// That reader now exists: `photo-frame` hands its displays a listing and lets the
/// display sort it, and the order a person reaches for is *by name*, which is only a
/// timeline because of the rule above. That is why the guarantee is written down and
/// tested ([`keeper_names_sort_by_the_clock_that_named_them`]) rather than left as a
/// clause in a comment, which is the kind of sentence a tidy-up deletes — a format
/// with two readers is a format somebody eventually tidies, and the tidying that
/// breaks this one is invisible: the library still works, the names still parse, and
/// only a wall somewhere is quietly no longer in date order.
pub fn output_stem(stamp: &(String, String), phash: u64) -> String {
  format!("{}-{}_{:08x}", stamp.0, stamp.1, (phash >> 32) as u32)
}

/// Name for the `n`th attempt at `stem`: the bare stem first, then `-2`, `-3`, used
/// when the name is already taken by another photo.
///
/// The suffix goes *behind* the stamp rather than in front of it, and that is the half
/// of [`output_stem`]'s ordering that a collision could have wrecked: two photos taken in
/// the same second stay adjacent to each other instead of being scattered by a leading
/// digit, and a collision on the later photo still sorts after every collision on the
/// earlier one.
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

  /// The guarantee another program now depends on: **the first fifteen characters of
  /// a keeper's name sort chronologically, and every suffix a collision adds comes
  /// after them.**
  ///
  /// This is a format with two readers. Nothing in this repository needs the ordering —
  /// the manifest has `taken_at`, and a directory listing nobody sorts is not a
  /// timeline — but `photo-frame`'s by-name wall orders itself off *a listing of
  /// `final/`*, because the alternative is opening forty thousand JPEGs to read their
  /// `DateTimeOriginal` in order to hang six of them on a wall. That reader is why the
  /// rule has to be written down as a test rather than as a clause in
  /// [`output_stem`]'s comment, which is the kind of sentence a tidy-up deletes.
  ///
  /// [`variant`] is the half that could silently break it. `-2` goes *behind* the stamp
  /// rather than in front of it, so two photos taken in the same second stay adjacent
  /// instead of scattering — and, the case a year apart makes visible, a collision on
  /// the later photo still sorts after every collision on the earlier one, because the
  /// two names disagree inside the date and never reach the suffix.
  #[test]
  fn keeper_names_sort_by_the_clock_that_named_them() {
    use std::cmp::Ordering;
    let earlier = output_stem(
      &("20230714".to_string(), "143022".to_string()),
      0xffff_ffff_00000000,
    );
    let later = output_stem(
      &("20240714".to_string(), "000001".to_string()),
      0x0000_0000_00000000,
    );
    // The suffix is deliberately worst-against: the earlier photo carries the highest
    // possible hash and the later one the lowest, so the only thing that can order
    // them is the stamp.
    assert_eq!(
      earlier.cmp(&later),
      Ordering::Less,
      "{earlier} vs {later}"
    );
    // The fifteen characters a reader slices off are exactly the capture second, and
    // slicing them off changes nothing about the answer.
    assert_eq!(&earlier[..15], "20230714-143022");
    assert_eq!(&later[..15], "20240714-000001");
    assert_eq!(earlier[..15].cmp(&later[..15]), Ordering::Less);
    // Any variant of the later stem outranks any variant of the earlier one, which is
    // what a wall sorted by name is actually doing when two photos collided in both
    // seconds.
    for n in 1..=9u32 {
      assert_eq!(
        variant(&earlier, n).cmp(&variant(&later, 1)),
        Ordering::Less,
        "the whole of {earlier}-{n} must sort before {later}"
      );
    }
    // And within one second, where the phash is the only difference, a collision's
    // suffix never touches the part that sorts. It is worth saying out loud that the
    // collision numbers do *not* run in numeric order — `-` is below `.` byte for byte,
    // so `-2` sorts before the bare name — and that it costs nothing: every name for
    // one capture second shares its first fifteen characters, which is the whole of the
    // guarantee. Two photos taken in the same second will not be *ordered* by a wall
    // that sorts by name, and no wall has ever cared.
    let same_second: Vec<String> =
      (1..=4u32).map(|n| variant(&later, n)).collect();
    assert!(
      same_second
        .iter()
        .all(|name| name.get(..15).as_deref() == Some("20240714-000001")),
      "a collision moved a photo out of its own second: {same_second:?}"
    );
  }

  /// Occasion ids are taken from `taken_at` and compared as moments, so the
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
  /// and an occasion's span now rely on.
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

  /// The clock vote on its own, away from the grouping that spends it: which
  /// rows are allowed to cast one, and what a few seconds of drift costs.
  #[test]
  fn the_clock_vote_reads_only_the_rows_with_two_stamps() {
    // 2024-07-14 14:30:22Z.
    let utc = 1_720_967_422_i64;
    // A row off a camera that stamps local time, `drift` seconds between the
    // shutter and the file write.
    let camera = |skew: i64, drift: i64| {
      (
        taken_at(&stamp_from_epoch(utc + skew)),
        (utc + drift) * NANOS,
      )
    };
    let rows: Vec<(String, i64)> = (0..3)
      .map(|i| camera(5 * 3600, i))
      .chain([
        // A scanned print: no EXIF, so its stamp *is* its mtime. That is the
        // fallback, and there is no second clock here to compare it with.
        camera(0, 0),
        // A source that could not be stat'd carries no information about one.
        ("20240714-193022".to_string(), 0),
        // A stamp that will not parse has no difference to offer either.
        ("sometime in june".to_string(), utc * NANOS),
      ])
      .collect();

    assert_eq!(
      offset(rows.iter().map(|(t, ns)| (t.as_str(), *ns))),
      (5 * 3600, 3),
      "the three rows with a difference to compare agree on +5h, and the \
       seconds of drift did not move them"
    );
    assert_eq!(
      offset([]),
      (0, 0),
      "a library with nothing to compare says so rather than guessing"
    );
  }

  /// A library split exactly evenly between two offsets has no majority to find,
  /// and still has to settle the same way twice: `HashMap` iteration order is not
  /// an answer, and a flip-flopping offset regroups the whole library each run.
  #[test]
  fn an_evenly_split_library_still_picks_one_offset() {
    let utc = 1_720_967_422_i64;
    let camera = |skew: i64| {
      (taken_at(&stamp_from_epoch(utc + skew)), utc * NANOS)
    };
    let rows = [camera(5 * 3600), camera(-5 * 3600)];
    let vote =
      || offset(rows.iter().map(|(t, ns)| (t.as_str(), *ns)));
    assert_eq!(
      vote(),
      (-5 * 3600, 1),
      "same skew either way, so the tie goes to the lower offset"
    );
    assert_eq!(vote(), vote(), "and it is the same answer twice");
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
