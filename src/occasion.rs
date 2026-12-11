//! Occasions: the runs of photos that came off one camera in one afternoon.
//!
//! The `occasion` question asks whether a celebration is *visible in the frame*.
//! It cannot answer which photos belong to the party, and no question can: that
//! fact is in none of the four hundred shots, it is in the fact that they were
//! taken between one lunch and one dinner. So it is not asked, it is derived —
//! from `taken_at`, which every placed row already has.
//!
//! Nothing here decides anything. A session is metadata on the row: no photo
//! changes folder, category, or decision because of what it landed next to. That
//! is what makes the whole step cheap to undo, and cheap to get wrong.
//!
//! The derivation is total — it reads the manifest and rewrites `occasion_id`
//! from scratch — so nothing goes stale. `gap_hours` and `min_photos` are config
//! precisely because a wrong answer is a config edit away rather than a
//! migration: running it twice writes the same ids, and a library that changes
//! shape is corrected by the next pass.

use crate::config::Occasions;
use crate::manifest::Manifest;
use crate::naming;
use anyhow::{bail, Result};
use std::cmp::Reverse;
use std::collections::HashMap;

/// Offsets from UTC are whole hours or fractions of a quarter-hour (India is
/// +5:30, Nepal +5:45), so the difference between an EXIF stamp and the same
/// moment's mtime is bucketed in quarter-hours: fine enough for every zone
/// actually in use, coarse enough that the few seconds of drift between a
/// shutter and a file write cannot move a photo into another bucket.
const QUARTER_HOURS: i64 = 15 * 60;

/// One placed photo as the grouper sees it. Everything is read off the row —
/// including which clock the timestamp came from, so no column has to record it.
///
/// Borrows rather than owns: a refresh touches every placed row, and a path
/// copied into the points, again into its session, and a third time into the
/// change list is what turns a few tens of megabytes into a few hundred.
struct Point<'a> {
  src_path: &'a str,
  /// As the manifest stores it, and as the JPEG in `final/` was named from it.
  taken_at: &'a str,
  /// `taken_at` read as if it were UTC. `None` when it will not parse.
  raw: Option<i64>,
  /// The source file's mtime in seconds, which is UTC by construction.
  mtime: i64,
  /// True when `taken_at` is exactly what the mtime fallback would have written.
  /// That equality is how a row admits it has no EXIF — and so how the library's
  /// offset can be measured against rows that do.
  from_mtime: bool,
}

impl<'a> Point<'a> {
  fn new(
    src_path: &'a str,
    taken_at: &'a str,
    mtime_ns: i64,
  ) -> Self {
    let mtime = mtime_ns.div_euclid(1_000_000_000);
    Self {
      src_path,
      taken_at,
      raw: naming::epoch_from_taken_at(taken_at),
      mtime,
      from_mtime: naming::from_fallback(taken_at, mtime_ns),
    }
  }

  /// Where the photo sits on the one axis grouping happens on: EXIF stamps
  /// pulled back to UTC by the library's offset, everything else already there.
  fn at(&self, offset: i64) -> Option<i64> {
    if self.from_mtime {
      Some(self.mtime)
    } else {
      self.raw.map(|raw| raw - offset)
    }
  }
}

/// The library's offset between EXIF stamps and file mtimes: the most common
/// difference between the two, in quarter-hours.
///
/// EXIF stamps are local and the mtime fallback is UTC, so one afternoon
/// photographed both ways reads as two days — which is the rough edge this
/// exists to remove. The base is already in the rows: a photo whose `taken_at`
/// is *not* the mtime fallback came from EXIF, and `taken_at - mtime` is that
/// camera's offset from UTC plus a few seconds of drift the bucketing absorbs.
/// The mode over a library is the library's own answer, so no timezone database
/// ships and no field records what can be measured.
///
/// Returns the offset and how many photos agreed. Zero agreement means nothing
/// here has EXIF, and there is nothing to correct.
///
/// A library spanning a daylight-savings boundary has two peaks an hour apart and
/// the vote can only pick one. Survivable rather than solved: a whole season
/// moves together, so the sessions inside it stay whole, and the lost hour only
/// bites where a photo positioned by its mtime sits within an hour of a gap limit.
fn exif_offset(points: &[Point<'_>]) -> (i64, usize) {
  let mut buckets: HashMap<i64, usize> = HashMap::new();
  for p in points {
    // `mtime > 0`: a source that could not be stat'd carries no information
    // about a clock. A photo whose mtime was rewritten by a copy does carry a
    // difference, but it is a story about the copy, not about the timezone —
    // and it cannot win a vote against the thousands that were never moved.
    if p.from_mtime || p.mtime <= 0 {
      continue;
    }
    let Some(raw) = p.raw else { continue };
    // Rounded, not floored: EXIF is truncated to the second and a copy's mtime
    // is written later than the shutter, so the differences cluster just
    // *under* the true offset and flooring them would shift the library by 15
    // minutes.
    let bucket =
      (raw - p.mtime + QUARTER_HOURS / 2).div_euclid(QUARTER_HOURS);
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

/// Split into sessions: photos no further apart than `gap_hours`, in runs of at
/// least `min_photos`.
///
/// Returns `(id, src_paths)` sorted by id. The id is the earliest member's
/// `taken_at`, spelled exactly as the JPEGs were named, so a session id and the
/// filenames under it read the same and the id can be reproduced from the data
/// by anyone with a shell.
fn group<'a>(
  points: &[Point<'a>],
  offset: i64,
  cfg: &Occasions,
) -> Vec<(&'a str, Vec<&'a str>)> {
  let gap = (cfg.gap_hours * 3600.0).round() as i64;
  let mut moments: Vec<(i64, &Point)> = points
    .iter()
    .filter_map(|p| p.at(offset).map(|t| (t, p)))
    .collect();
  // `src_path` breaks a tie so two photos taken in the same second cannot trade
  // places between runs and change a session id.
  moments.sort_unstable_by(|a, b| {
    a.0.cmp(&b.0).then_with(|| a.1.src_path.cmp(b.1.src_path))
  });

  let mut sessions: HashMap<&str, Vec<&str>> = HashMap::new();
  let mut run: Vec<(i64, &Point)> = Vec::new();
  for entry in moments {
    // A gap of exactly `gap_hours` still belongs to the run; only a longer one
    // says the afternoon ended.
    if !run.is_empty() && entry.0 - run[run.len() - 1].0 > gap {
      close(&run, cfg, &mut sessions);
      run.clear();
    }
    run.push(entry);
  }
  close(&run, cfg, &mut sessions);

  let mut out: Vec<(&str, Vec<&str>)> =
    sessions.into_iter().collect();
  for (_, srcs) in &mut out {
    srcs.sort();
  }
  out.sort_by(|a, b| a.0.cmp(b.0));
  out
}

/// End one run: keep it if it is long enough to be an occasion.
fn close<'a>(
  run: &[(i64, &Point<'a>)],
  cfg: &Occasions,
  sessions: &mut HashMap<&'a str, Vec<&'a str>>,
) {
  let Some((_, first)) = run.first() else {
    return;
  };
  if run.len() < cfg.min_photos {
    return;
  }
  // Two runs that start in the same second are the same moment however they got
  // separated, so they share an id and merge on the way out rather than
  // producing two sessions a `GROUP BY` cannot tell apart.
  sessions
    .entry(first.taken_at)
    .or_default()
    .extend(run.iter().map(|(_, p)| p.src_path));
}

/// What a refresh did.
#[derive(Debug)]
pub struct Refresh {
  pub sessions: usize,
  pub photos: usize,
  /// Rows whose `occasion_id` actually changed. Zero means the library already
  /// looked like this, which is worth knowing before a run claims to have done
  /// something.
  pub changed: usize,
  /// The offset EXIF stamps were pulled back by, and how many photos agreed it
  /// was right.
  pub offset: i64,
  pub agreed: usize,
}

/// Recompute `photos.occasion_id` from `taken_at`. One pass over the placed
/// rows: milliseconds at library size, which is what lets it run at the end of
/// every ingest rather than needing to be clever about what changed.
pub fn refresh(
  manifest: &Manifest,
  cfg: &Occasions,
) -> Result<Refresh> {
  let rows = manifest.occasion_rows()?;
  // Only photos still in the library are grouped. A row that left keeps its
  // timestamp, and a timestamp is not a reason to stay in the session.
  let points: Vec<Point<'_>> = rows
    .iter()
    .filter(|r| r.placed)
    .map(|r| Point::new(&r.src_path, &r.taken_at, r.mtime_ns))
    .collect();
  let (offset, agreed) = exif_offset(&points);
  let sessions = group(&points, offset, cfg);

  let mut owner: HashMap<&str, &str> = HashMap::new();
  for (id, srcs) in &sessions {
    for src in srcs {
      owner.insert(src, id);
    }
  }
  // Write only the rows that moved. The first refresh after an upgrade is the
  // expensive one; after that it is the new photos and whatever a hand move
  // just joined or left.
  let mut changes: Vec<(String, Option<String>)> = Vec::new();
  for row in &rows {
    let want = owner.get(row.src_path.as_str()).copied();
    if want != row.occasion_id.as_deref() {
      let id = want.map(str::to_string);
      changes.push((row.src_path.clone(), id));
    }
  }
  manifest.set_occasions(&changes)?;
  Ok(Refresh {
    sessions: sessions.len(),
    photos: owner.len(),
    changed: changes.len(),
    offset,
    agreed,
  })
}

/// How the offset reads next to a listing: the skew it corrected, or nothing
/// when there was no skew to correct (a library that is all EXIF, or all mtime,
/// groups the same either way and does not need to be told about it).
pub fn offset_note(offset: i64, agreed: usize) -> String {
  if agreed == 0 || offset == 0 {
    return String::new();
  }
  let sign = if offset < 0 { '-' } else { '+' };
  let abs = offset.abs();
  format!(
    " · exif offset {sign}{:02}:{:02} from {agreed} photos",
    abs / 3600,
    abs % 3600 / 60
  )
}

/// `gap_hours` as it should be printed: `4h`, not `4h`'s floating-point
/// trailing zero, and not `1.5h` rounded away to 1.
pub fn fmt_gap(hours: f64) -> String {
  if hours.fract() == 0.0 {
    format!("{}h", hours as i64)
  } else {
    format!("{hours}h")
  }
}

/// Turn a `--since` value into the prefix that compares against a session id.
///
/// Ids are `YYYYMMDD-HHMMSS`, so a prefix filter does the right thing on its
/// own: `2024` takes the year, `2024-06-15` takes from that day on. Accepted
/// with the punctuation a human types and compared with none.
///
/// Cut to the day, and that is not a limitation papered over: a longer prefix
/// would be silently wrong rather than merely ignored, because an id has a `-`
/// in the ninth place and `-` sorts before every digit — `20240615-180000 >=
/// 202406151430` is false for every photo ever taken, so a time of day would
/// drop the whole day it names. A session is a day-scale thing; ask it for a
/// Tuesday and it answers about that Tuesday.
pub fn since_filter(raw: &str) -> Result<String> {
  let stripped: String = raw
    .chars()
    .filter(|c| {
      !matches!(c, '-' | ':' | '_' | ' ' | '.' | '/' | 'T' | 't')
    })
    .collect();
  if stripped.len() < 4
    || !stripped.chars().all(|c| c.is_ascii_digit())
  {
    bail!(
      "--since wants a date like 2024, 202406 or 2024-06-15, got {raw}"
    );
  }
  // Slicing by byte index is safe here: everything above is ASCII digits.
  Ok(stripped[..stripped.len().min(8)].to_string())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::manifest::{
    Manifest, Record, STATUS_EXCLUDED, STATUS_PLACED,
  };
  use std::path::Path;

  const HOUR: i64 = 3600;

  /// 2024-06-15 13:00 UTC.
  fn base() -> i64 {
    naming::epoch_from_taken_at("20240615-130000").unwrap()
  }

  /// A photo whose only clock is its mtime: `taken_at` is exactly what the
  /// fallback writes, which is how a row admits it has no EXIF.
  fn shot(src: &str, utc: i64) -> (String, String, i64) {
    (
      src.into(),
      naming::taken_at(&naming::stamp_from_epoch(utc)),
      utc * 1_000_000_000,
    )
  }

  /// The same instant off a camera that stamps local time. `drift` is the few
  /// seconds between a shutter and a file write.
  fn exif_shot(
    src: &str,
    utc: i64,
    tz: i64,
    drift: i64,
  ) -> (String, String, i64) {
    (
      src.into(),
      naming::taken_at(&naming::stamp_from_epoch(utc + tz)),
      (utc + drift) * 1_000_000_000,
    )
  }

  fn to_points(rows: &[(String, String, i64)]) -> Vec<Point<'_>> {
    rows.iter().map(|(s, t, m)| Point::new(s, t, *m)).collect()
  }

  fn place(
    m: &Manifest,
    src: &str,
    taken_at: &str,
    mtime_ns: i64,
    answers: Option<&str>,
  ) {
    m.upsert(&Record {
      src_path: src.into(),
      status: STATUS_PLACED.into(),
      taken_at: Some(taken_at.into()),
      mtime_ns,
      out_path: Some(format!("/out/final/{taken_at}.jpg")),
      answers: answers.map(str::to_string),
      ..Default::default()
    })
    .unwrap();
  }

  fn id_of(m: &Manifest, src: &str) -> Option<String> {
    m.occasion_rows()
      .unwrap()
      .into_iter()
      .find(|r| r.src_path == src)
      .and_then(|r| r.occasion_id)
  }

  #[test]
  fn a_gap_ends_a_run_and_a_short_run_gets_no_id() {
    let cfg = Occasions::default();
    let b = base();
    // Thirteen to thirteen-forty, then five more starting at exactly the
    // four-hour mark.
    let mut rows: Vec<(String, String, i64)> = (0..5)
      .map(|i| shot(&format!("/p/{i:02}.jpg"), b + i * 600))
      .collect();
    rows.extend((5..10).map(|i| {
      shot(&format!("/p/{i:02}.jpg"), b + 4 * HOUR + (i - 5) * 600)
    }));

    let pts = to_points(&rows);
    let grouped = group(&pts, 0, &cfg);
    assert_eq!(
      grouped.len(),
      1,
      "13:40 to 17:00 is four hours, not over four"
    );
    assert_eq!(grouped[0].1.len(), 10);
    assert_eq!(grouped[0].0, "20240615-130000");
    assert!(
      grouped[0].1.iter().any(|s| *s == "/p/09.jpg"),
      "the far end of the afternoon is the same session"
    );

    // One second past the limit and the afternoon is over.
    let last_a = b + 4 * HOUR + 2400; // 17:40
    rows.push(shot("/p/late.jpg", last_a + 4 * HOUR + 1));
    let pts = to_points(&rows);
    assert_eq!(
      group(&pts, 0, &cfg).len(),
      1,
      "a lone shot after the gap is nobody's occasion"
    );
    // Four more with it and it is.
    for i in 1..5 {
      rows.push(shot(
        &format!("/p/m{i}.jpg"),
        last_a + 4 * HOUR + 1 + i * 600,
      ));
    }
    let pts = to_points(&rows);
    let grouped = group(&pts, 0, &cfg);
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[1].0, "20240615-214001");
    assert_eq!(grouped[1].1.len(), 5);

    // The other lever: raise the minimum past this run's length and there is
    // nothing left to list — and nothing to undo, either.
    assert!(group(
      &pts,
      0,
      &Occasions {
        gap_hours: 4.0,
        min_photos: 11
      }
    )
    .is_empty());
  }

  /// The case that splits a day today: a camera writing local stamps and files
  /// with nothing but an mtime, from the same afternoon.
  #[test]
  fn a_day_photographed_on_two_clocks_is_one_afternoon() {
    let b = base();
    let tz = 5 * HOUR;
    let mut rows = Vec::new();
    // Five from the camera: 18:00–18:40 local, which is 13:00–13:40 UTC. The
    // drift varies so no two differences are identical to the second.
    for i in 0..5 {
      rows.push(exif_shot(
        &format!("/p/camera{i}.jpg"),
        b + i * 600,
        tz,
        i % 3,
      ));
    }
    // Two scanned prints: no EXIF, so their clock is the mtime — UTC, and
    // 13:45 and 13:52 of the same afternoon. Read with no offset they sit four
    // hours and change away from the camera's own stamps, which is the split
    // this derivation exists to prevent.
    rows.push(shot("/p/print1.jpg", b + 2700));
    rows.push(shot("/p/print2.jpg", b + 3120));

    let pts = to_points(&rows);
    let (offset, agreed) = exif_offset(&pts);
    assert_eq!(
      (offset, agreed),
      (tz, 5),
      "the five rows that have a difference to compare agree on +5h, and the \
       seconds of drift did not move them"
    );

    let grouped = group(&pts, offset, &Occasions::default());
    assert_eq!(grouped.len(), 1);
    assert_eq!(
      grouped[0].1.len(),
      7,
      "the prints join the afternoon rather than becoming a pair of their own"
    );
    // The id is the earliest member's own stamp — the camera's, not UTC — so it
    // matches the filenames the same photos were written under.
    assert_eq!(grouped[0].0, "20240615-180000");

    // And the failure this exists to prevent: read with no offset, the same
    // seven photos are an afternoon of five and two photos that are nothing.
    let split = group(&pts, 0, &Occasions::default());
    assert_eq!(split.len(), 1);
    assert_eq!(split[0].1.len(), 5);
    assert!(
      !split[0].1.iter().any(|s| s.starts_with("/p/print")),
      "the prints are four hours off on this axis"
    );
  }

  /// Two things a copy does to a timestamp, and why the answer differs. An EXIF
  /// photo shrugs it off: its place comes from its own stamp and the library's
  /// offset, so the one bogus difference loses the vote rather than moving the
  /// library. A photo with *no* EXIF is positioned by that mtime and nothing
  /// else, so it lands on the day it was copied and drops out as the singleton it
  /// now looks like — the honest answer to a photo that no longer knows when it
  /// was taken.
  #[test]
  fn a_rewritten_mtime_costs_only_the_photo_that_has_nothing_else() {
    let b = base();
    let tz = 5 * HOUR;
    let copied = 5 * 365 * 86_400;
    let mut rows = Vec::new();
    for i in 0..5 {
      rows.push(exif_shot(
        &format!("/p/camera{i}.jpg"),
        b + i * 600,
        tz,
        1,
      ));
    }
    // Same real moment, but a 2019 copy rewrote the mtime of one of them, and of
    // one photo that has no EXIF either.
    rows.push(exif_shot("/p/copied-exif.jpg", b, tz, copied));
    rows.push(shot("/p/copied-plain.jpg", b + copied));

    let pts = to_points(&rows);
    let (offset, agreed) = exif_offset(&pts);
    assert_eq!(
      (offset, agreed),
      (tz, 5),
      "one rewritten mtime is one vote, not a new answer"
    );

    let grouped = group(&pts, offset, &Occasions::default());
    assert_eq!(grouped.len(), 1);
    assert_eq!(
      grouped[0].1.len(),
      6,
      "the EXIF photo keeps its afternoon"
    );
    assert!(!grouped[0]
      .1
      .iter()
      .any(|s| *s == "/p/copied-plain.jpg"));
  }

  /// A library split exactly evenly between two offsets has no majority to find,
  /// and still has to settle the same way twice: `HashMap` iteration order is not
  /// an answer, and a flip-flopping offset regroups the whole library each run.
  #[test]
  fn an_evenly_split_library_still_picks_one_offset() {
    let b = base();
    let rows = vec![
      exif_shot("/p/plus.jpg", b, 5 * HOUR, 1),
      exif_shot("/p/minus.jpg", b, -5 * HOUR, 1),
    ];
    let pts = to_points(&rows);
    assert_eq!(
      exif_offset(&pts),
      (-5 * HOUR, 1),
      "same skew either way, so the tie goes to the lower offset"
    );
  }

  /// `upsert` clears `occasion_id` — it just rewrote the `taken_at` the session is
  /// derived from — so a reprocessed photo loses its id and gets it back from the
  /// refresh at the end of the same run. Losing it is the point: the one thing
  /// that must never happen is a row keeping the session of a timestamp it no
  /// longer has. A caption, which nothing can recompute, survives the same
  /// rewrite; see `upsert`.
  #[test]
  fn a_reprocessed_photo_loses_its_session_and_wins_it_back() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions::default();
    let b = base();
    for i in 0..5 {
      let (s, t, ns) = shot(&format!("/p/{i}.jpg"), b + i * 600);
      place(&m, &s, &t, ns, None);
    }
    let shared = {
      refresh(&m, &cfg).unwrap();
      id_of(&m, "/p/2.jpg").expect("grouped")
    };

    // `--re-ask` style rewrite: the whole row is written fresh.
    let (s, t, ns) = shot("/p/2.jpg", b + 1200);
    m.upsert(&Record {
      src_path: s,
      status: STATUS_PLACED.into(),
      taken_at: Some(t),
      mtime_ns: ns,
      ..Default::default()
    })
    .unwrap();
    assert_eq!(
      id_of(&m, "/p/2.jpg"),
      None,
      "a fresh row cannot claim a session it was never grouped into"
    );
    assert_eq!(refresh(&m, &cfg).unwrap().changed, 1);
    assert_eq!(
      id_of(&m, "/p/2.jpg").as_deref(),
      Some(shared.as_str())
    );
  }

  #[test]
  fn a_second_refresh_writes_nothing_it_does_not_have_to() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions::default();
    let b = base();
    for i in 0..5 {
      let (s, t, ns) =
        exif_shot(&format!("/p/{i}.jpg"), b + i * 600, 5 * HOUR, 2);
      place(&m, &s, &t, ns, None);
    }
    let first = refresh(&m, &cfg).unwrap();
    assert_eq!(
      (first.sessions, first.photos, first.changed),
      (1, 5, 5)
    );
    assert_eq!(first.offset, 5 * HOUR);
    assert_eq!(
      id_of(&m, "/p/3.jpg").as_deref(),
      Some("20240615-180000")
    );

    // Derived state that lands in the same place must not rewrite the table:
    // this runs at the end of every ingest.
    let second = refresh(&m, &cfg).unwrap();
    assert_eq!(
      (second.sessions, second.photos, second.changed),
      (1, 5, 0)
    );
  }

  /// Moving a JPEG into `exclude/` is a human saying it was not part of the
  /// party, so the next refresh takes it out — and it stops counting toward
  /// `min_photos` on the way, because a run only earns the threshold with the
  /// photos that are still in the library.
  #[test]
  fn a_photo_dragged_out_of_the_library_leaves_its_session() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
    };
    let b = base();
    for i in 0..6 {
      let (s, t, ns) = shot(&format!("/p/{i}.jpg"), b + i * 600);
      place(&m, &s, &t, ns, None);
    }
    let first = refresh(&m, &cfg).unwrap();
    assert_eq!((first.sessions, first.photos), (1, 6));
    let shared = id_of(&m, "/p/0.jpg");
    assert!(shared.is_some());

    m.set_state(
      "/p/2.jpg",
      STATUS_EXCLUDED,
      Some("exclude"),
      "/out/exclude/20240615-132000.jpg",
    )
    .unwrap();
    let after = refresh(&m, &cfg).unwrap();
    assert_eq!((after.sessions, after.photos), (1, 5));
    assert_eq!(
      id_of(&m, "/p/2.jpg"),
      None,
      "a vetoed photo is not in anybody's session"
    );
    assert_eq!(id_of(&m, "/p/4.jpg"), shared);

    // The threshold is the other half of the rule: take three more and what is
    // left is two photos, which is not an occasion whatever the gaps look like.
    for src in ["/p/3.jpg", "/p/4.jpg", "/p/5.jpg"] {
      m.set_state(
        src,
        STATUS_EXCLUDED,
        Some("exclude"),
        "/out/exclude/x.jpg",
      )
      .unwrap();
    }
    let after = refresh(&m, &cfg).unwrap();
    assert_eq!((after.sessions, after.photos), (0, 0));
    assert_eq!(id_of(&m, "/p/0.jpg"), None);
  }

  /// Rows with nothing to derive from — no `taken_at`, or a `taken_at` that is
  /// not a timestamp — get no id rather than one invented for them.
  #[test]
  fn a_row_that_cannot_be_placed_on_the_axis_gets_no_id() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 2,
    };
    m.upsert(&Record {
      src_path: "/p/undated.jpg".into(),
      status: STATUS_PLACED.into(),
      taken_at: None,
      ..Default::default()
    })
    .unwrap();
    m.upsert(&Record {
      src_path: "/p/junk.jpg".into(),
      status: STATUS_PLACED.into(),
      taken_at: Some("sometime in june".into()),
      ..Default::default()
    })
    .unwrap();
    let r = refresh(&m, &cfg).unwrap();
    assert_eq!((r.sessions, r.photos, r.changed), (0, 0, 0));
    // The undated row is never read at all; the one whose `taken_at` is not a
    // timestamp is read and then set aside, id still NULL.
    let rows = m.occasion_rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].src_path, "/p/junk.jpg");
    assert_eq!(rows[0].occasion_id, None);
  }

  #[test]
  fn a_listed_session_shows_its_span_categories_and_files() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions::default();
    // A party that ran past midnight: 23:00 to 00:40.
    let b = naming::epoch_from_taken_at("20240615-230000").unwrap();
    for i in 0..5 {
      let (s, t, ns) =
        shot(&format!("/p/p{i}.jpg"), b + i as i64 * 1200);
      let answers = if i < 3 {
        Some(r#"{"portrait":0.9,"occasion":0.7,"food":0.2}"#)
      } else {
        Some(r#"{"portrait":0.4,"nature":0.8}"#)
      };
      place(&m, &s, &t, ns, answers);
    }
    refresh(&m, &cfg).unwrap();

    let list = m.sessions(None, 30, 0.5).unwrap();
    assert_eq!(list.sessions.len(), 1);
    let s = &list.sessions[0];
    assert_eq!((s.id.as_str(), s.photos), ("20240615-230000", 5));
    assert_eq!(
      s.last.as_deref(),
      Some("20240616-002000"),
      "the span crosses midnight and says so, against an id on the day before"
    );
    // The tally `stats` reads out of the answers, over this session's rows:
    // strongest first, ties broken by name so the line is stable, and `food` —
    // asked, and under the floor — absent.
    assert_eq!(
      s.categories,
      vec![
        ("occasion".to_string(), 3),
        ("portrait".to_string(), 3),
        ("nature".to_string(), 2),
      ]
    );
    assert_eq!(
      s.names.first().map(String::as_str),
      Some("20240615-230000.jpg")
    );
    assert_eq!(
      s.names.last().map(String::as_str),
      Some("20240616-002000.jpg")
    );
    assert_eq!(
      (list.placed, list.grouped, list.sessions_total),
      (5, 5, 1)
    );

    // `--since` filters sessions by the date their id names, and only the
    // listing: the footer still describes the whole library, so a page that
    // filters everything out does not look like an empty library.
    assert_eq!(
      m.sessions(Some("2024"), 30, 0.5).unwrap().sessions.len(),
      1
    );
    assert_eq!(
      m.sessions(Some("20240615"), 30, 0.5)
        .unwrap()
        .sessions
        .len(),
      1
    );
    let next_day = m.sessions(Some("20240616"), 30, 0.5).unwrap();
    assert!(next_day.sessions.is_empty());
    assert_eq!(
      (next_day.placed, next_day.grouped, next_day.sessions_total),
      (5, 5, 1)
    );
  }

  /// The span is measured on the clock the id is spelled on. `taken_at` mixes
  /// two clocks, and with the library's offset to the west the mtime family sits
  /// *ahead* of the camera's, so a maximum taken across the whole session printed
  /// a forty-minute evening as a five-hour one.
  #[test]
  fn a_mixed_clock_session_prints_the_span_of_its_own_clock() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    // 18:00–18:40 UTC off a camera five hours behind UTC, so the faces read
    // 13:00 to 13:40, plus one scanned print at 18:05 UTC whose only clock is
    // its mtime — and whose name therefore sorts after every camera frame.
    let b = naming::epoch_from_taken_at("20240615-180000").unwrap();
    for i in 0..5 {
      let (s, t, ns) =
        exif_shot(&format!("/p/c{i}.jpg"), b + i * 600, -5 * HOUR, i);
      place(&m, &s, &t, ns, None);
    }
    let (s, t, ns) = shot("/p/print.jpg", b + 300);
    place(&m, &s, &t, ns, None);

    let refresh = refresh(&m, &Occasions::default()).unwrap();
    assert_eq!(refresh.offset, -5 * HOUR);

    let list = m.sessions(None, 30, 0.5).unwrap();
    let s = &list.sessions[0];
    assert_eq!((s.id.as_str(), s.photos), ("20240615-130000", 6));
    assert_eq!(
      s.last.as_deref(),
      Some("20240615-134000"),
      "the evening ends where the camera's own stamps say it ended, not at the \
       print's UTC name: {:?}",
      s.last
    );
    // The print is still in the session and still named. It is only the span
    // that refuses to be measured across two clocks, never who belongs.
    assert!(s.names.iter().any(|n| n == "20240615-180500.jpg"));
  }

  /// `since_filter` and `sessions` have to agree about the spelling of a date:
  /// the filter strips the punctuation a human types, the comparison runs against
  /// an id that keeps its `-`, and a value longer than the day used to sort after
  /// every session on the day it named — matching nothing while looking like a
  /// perfectly reasonable `--since`.
  #[test]
  fn a_since_reaches_the_sessions_it_names() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let b = base();
    for i in 0..5 {
      let (s, t, ns) = shot(&format!("/p/{i}.jpg"), b + i * 600);
      place(&m, &s, &t, ns, None);
    }
    refresh(&m, &Occasions::default()).unwrap();

    for raw in [
      "2024",
      "202406",
      "2024-06-15",
      "2024-06-15 14:30",
      "2024-06-15T18:00:00",
      "20240615.1430",
    ] {
      let filter = since_filter(raw).unwrap();
      assert_eq!(
        m.sessions(Some(&filter), 30, 0.5).unwrap().sessions.len(),
        1,
        "{raw} names the afternoon of the 15th"
      );
    }
    // The other side of the same comparison: the next day really is later.
    let filter = since_filter("2024-06-16").unwrap();
    assert!(m
      .sessions(Some(&filter), 30, 0.5)
      .unwrap()
      .sessions
      .is_empty());
  }

  #[test]
  fn since_accepts_the_punctuation_a_human_types() {
    for (raw, want) in [
      ("2024", "2024"),
      ("202406", "202406"),
      ("2024-06-15", "20240615"),
      // A time of day is dropped rather than turned into a prefix no session id
      // can match: an id has a `-` in the ninth place, and `-` sorts before every
      // digit, so `20240615-180000 >= 202406151430` is false for every photo
      // ever taken.
      ("2024-06-15 14:30", "20240615"),
      ("2024-06-15T14:30:22", "20240615"),
      ("20240615143022", "20240615"),
      ("2024:06", "202406"),
      ("2024/06/15", "20240615"),
    ] {
      assert_eq!(since_filter(raw).unwrap(), want, "{raw}");
    }
    for bad in ["", "jun", "20", "june 2024", "week 12"] {
      assert!(
        since_filter(bad).is_err(),
        "{bad} is not a date and must not silently list everything"
      );
    }
  }

  #[test]
  fn notes_read_like_a_person_wrote_them() {
    assert_eq!(fmt_gap(4.0), "4h");
    assert_eq!(fmt_gap(1.5), "1.5h");
    assert_eq!(fmt_gap(0.25), "0.25h");
    assert_eq!(offset_note(0, 0), "");
    assert_eq!(
      offset_note(0, 900),
      "",
      "a library already on UTC has nothing to report"
    );
    assert_eq!(
      offset_note(5 * HOUR, 30_112),
      " · exif offset +05:00 from 30112 photos"
    );
    assert_eq!(
      offset_note(-(3 * HOUR + 30 * 60), 4),
      " · exif offset -03:30 from 4 photos"
    );
  }
}
