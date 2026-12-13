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
//!
//! Naming a session is the other half of this file, and it is the one thing here
//! that cannot be derived. A label is worth having because `Sample wedding` beats a
//! timestamp, and it is worth *deriving a guess of* because the categories and the
//! captions are already in the database — but a guess is all it ever is until a
//! human says otherwise, which is why `suggested` and `name` are two columns rather
//! than one, and why nothing but `occasions --name` writes the second.

use crate::config::Occasions;
use crate::describe;
use crate::manifest::{Manifest, Session, SessionText};
use crate::model::{Prompt, Writer};
use crate::naming;
use anyhow::{anyhow, bail, Result};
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

/// Turn a `--session` value into a session id.
///
/// Tolerant of the punctuation a human types from memory in the one case where
/// it cannot be wrong: a session is an exact id, not a range, so `2024-06-15
/// 18:00`, `20240615_180000` and `20240615-180000` are all safe to spell alike.
/// `--since` has to *cut* its punctuation because a longer prefix sorts wrong;
/// nothing here can sort wrong, so nothing here discards a minute.
///
/// Anything that is not fourteen digits comes back trimmed and unchanged, so the
/// "no session" error still quotes what was typed rather than a mangling of it.
pub fn session_filter(raw: &str) -> String {
  let stripped: String = raw
    .chars()
    .filter(|c| {
      !matches!(c, '-' | ':' | '_' | ' ' | '.' | '/' | 'T' | 't')
    })
    .collect();
  if stripped.len() == 14
    && stripped.chars().all(|c| c.is_ascii_digit())
  {
    // `YYYYMMDD-HHMMSS`: the only spelling this tool ever writes.
    return format!("{}-{}", &stripped[..8], &stripped[8..]);
  }
  raw.trim().to_string()
}

/// The prompt that proposes a session's label.
///
/// A `const` for the same reason [`crate::describe::PROMPT`] is one: two runs over
/// the same library have to say the same thing, and a change of wording belongs in
/// a diff rather than in somebody's config file.
///
/// It asks for a note in a calendar rather than a title, and it refuses proper
/// nouns on purpose. The model is told what the photos are of and never who was
/// there — nothing in this tool knows that, by design — and a label that invents a
/// name is worse than one that says `birthday, backyard`: a human adds "Anna's"
/// from memory, but not once the field already claims to know.
pub const NAME_PROMPT: &str = concat!(
  "These photos were all taken in one stretch of time. Give that stretch one \
   short label, the way someone would jot it in a calendar.\n",
  "At most 6 words and no full stop: what was happening, plus whatever narrows \
   it down - who was there, indoors or outdoors, roughly how many people.\n",
  "Never invent a person's name, a place, or an event the notes do not show. A \
   vague label is useful and a wrong specific one is not.\n",
  "Reply with exactly one line and no other text:\n",
  "NAME: <the label>",
);

/// How many of a session's captions go into one prompt.
///
/// Twelve is a few hundred words, which is a comfortable share of a small model's
/// context — and twelve is plenty in the only way that matters: a label needs a
/// sense of the afternoon, not the four hundredth description of the same cake.
const CAPTIONS_PER_LABEL: usize = 12;

/// Ceiling on the landmark claims quoted beside them. Lower than the caption count
/// because those are the least reliable words in the database, and a prompt that
/// recites four of them has started to read like evidence.
const LANDMARKS_PER_LABEL: usize = 4;

/// Ceiling on the categories. Sixteen questions is the most a session can have,
/// all of them at once is a photo of everything and nothing, and the top few by
/// count is the shape of the afternoon anyway.
const CATEGORIES_PER_LABEL: usize = 8;

/// A label is a handful of words. What happens to a reply longer than this is in
/// `parse_label`.
const MAX_LABEL_CHARS: usize = 60;

/// Which sessions a `--suggest` pass covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sweep {
  /// Every session on the page with neither a human's name nor an earlier
  /// suggestion. `suggested` is the resume marker, in the same shape as
  /// `photos.alt`: kill the run and the next one picks up where it stopped, and a
  /// session somebody already labelled is never asked about again.
  Untitled,
  /// Exactly the sessions handed in — `--session`, where re-asking is the point,
  /// because a label you did not like is worth replacing rather than keeping.
  /// Even here a session with a human's name is skipped: that one is answered.
  Selected,
}

/// What a `--suggest` pass did.
#[derive(Debug, Default)]
pub struct Suggestions {
  pub written: usize,
  /// Sessions asked about that produced nothing usable. Their rows are untouched,
  /// so the next `--suggest` asks again — the same reason a failed caption is a
  /// retry rather than a dead end.
  pub failed: usize,
  /// Suggestions made for a session with no captions at all, so the label is a
  /// guess off two category names and nothing else. Counted because it predicts
  /// which labels to distrust.
  pub blind: usize,
  /// The pass stopped early because nothing was working (`describe::give_up`).
  pub stopped: bool,
}

impl Suggestions {
  /// The line a suggestion pass prints. `blind` is in it because a vague label is
  /// not the model's fault on those sessions, and `stopped` because a pass that
  /// bailed after eight failures wrote one label and did not cover the page.
  pub fn line(&self) -> String {
    let mut parts =
      vec![format!("names: {} suggested", self.written)];
    if self.blind > 0 {
      parts.push(format!(
        "{} guessed from categories alone (no alt text)",
        self.blind
      ));
    }
    if self.failed > 0 {
      parts.push(format!(
        "{} failed, asked again next run",
        self.failed
      ));
    }
    if self.stopped {
      parts.push(
        "stopped: nothing succeeded, check [describe].url".into(),
      );
    }
    parts.join(" · ")
  }
}

/// Which of these sessions a suggestion pass should ask about.
///
/// Pulled out of `ask_each` because it is a rule, not a loop: a session with a
/// human's name is answered, and in a sweep so is one with an earlier guess.
/// Getting it wrong is silent — the pass reports success either way — and the
/// difference between the two sweeps is one `&&`.
fn wanted(sessions: &[Session], sweep: Sweep) -> Vec<&Session> {
  sessions
    .iter()
    .filter(|s| match sweep {
      // Re-asking one session by id means the last guess was not good enough,
      // so `suggested` is not a reason to skip it. A name still is.
      Sweep::Selected => s.name.is_none(),
      // `suggested` is the resume marker: kill the run and the next one picks
      // up at the session that has neither answer nor guess yet.
      Sweep::Untitled => s.name.is_none() && s.suggested.is_none(),
    })
    .collect()
}

/// Walk the queue, asking `writer` for each label and storing whatever comes
/// back.
///
/// Split from the transport for the reason `describe::drain` is: the interesting
/// part here is which rows a success writes, what a failure leaves, and when the
/// whole thing gives up — and none of that should need a server, a port, or a
/// sandbox that allows `bind`. The brief is assembled on this side of the seam
/// too, so what a test reads is the words the model was shown.
///
/// Sequential on purpose. `[describe].workers` exists because a caption backfill
/// is tens of thousands of requests sharing one inference box; a library's
/// sessions number in the hundreds, and one by one keeps the requests arriving in
/// the order the queue is in and makes the giving-up rule a loop counter rather
/// than two atomics.
fn ask_each(
  manifest: &Manifest,
  queue: &[&Session],
  writer: &dyn Writer,
) -> Result<Suggestions> {
  let mut out = Suggestions::default();
  let total = queue.len();
  for (n, s) in queue.iter().enumerate() {
    let n = n + 1;
    let text = manifest.session_text(&s.id)?;
    // A session with no captions is a label guessed off two category names,
    // which is the one to distrust — but only once there is a label to distrust,
    // so this is remembered here and counted where the write happens.
    let blind = text.captions.is_empty();
    match named(writer, &brief(s, &text)) {
      Ok(label) => {
        manifest.set_suggestion(&s.id, &label)?;
        out.written += 1;
        if blind {
          out.blind += 1;
        }
      }
      // Nothing is written, so the session still has neither name nor guess and
      // the next `--suggest` asks it again: a failure is provisional here in the
      // same way a failed caption is.
      Err(e) => {
        eprintln!("could not name {}: {e:#}", s.id);
        out.failed += 1;
        if describe::give_up(out.written, out.failed) {
          out.stopped = true;
          break;
        }
      }
    }
    if total > 10 && (n.is_multiple_of(10) || n == total) {
      println!(
        "[{n}/{total}] suggested={} failed={}",
        out.written, out.failed
      );
    }
  }
  Ok(out)
}

/// One ask, one label: the brief in, six usable words out.
///
/// A reply that says nothing is a failure rather than an empty suggestion, and it
/// is one here rather than in the transport because *this* is where six words are
/// what was asked for. A stored nothing would retire the session from every future
/// sweep, since `suggested` is the resume marker.
fn named(writer: &dyn Writer, brief: &str) -> Result<String> {
  let reply = writer.say(&Prompt::text(brief))?;
  parse_label(&reply).ok_or_else(|| {
    anyhow!(
      "the model returned no label: {}",
      describe::brief_text(&reply)
    )
  })
}

/// Ask the description model to label these sessions, and store what it says as a
/// *suggestion* — never as a name.
///
/// Nothing here decides anything, and nothing here *names* anything either. The
/// label lands in `suggested`, where the listing shows it as a guess and where a
/// human's `--name` outranks it for good.
pub fn suggest(
  manifest: &Manifest,
  writer: &dyn Writer,
  sessions: &[Session],
  sweep: Sweep,
) -> Result<Suggestions> {
  let queue = wanted(sessions, sweep);
  if queue.is_empty() {
    return Ok(Suggestions::default());
  }
  // Said up front because this is the pass that costs a generation each time,
  // and because `--suggest` covers the page you were just shown: 30 sessions is
  // the default, `--limit` moves it, and the number here is the number of
  // requests about to happen.
  if queue.len() > 1 {
    println!(
      "names: {} sessions queued · one request each",
      queue.len()
    );
  }
  ask_each(manifest, &queue, writer)
}

/// The text a suggestion is made of: the prompt, and what the library already
/// knows about one session.
///
/// The order is the order of trustworthiness. Categories first, because they are
/// always there and they say what kind of afternoon it was. Captions next, because
/// they are what separates `people, food` from `birthday party, backyard, ~20
/// people`. Landmarks last and named as guesses, because they are claims off the
/// same model that wrote the captions and a brief that presents them as facts gets
/// them back as answers.
///
/// A session nobody has described still gets a suggestion — a vague one, counted
/// in `Suggestions::blind` rather than skipped, because "portrait, child" is still
/// more than a timestamp and the operator can see why it is thin.
fn brief(s: &Session, text: &SessionText) -> String {
  let mut out = String::from(NAME_PROMPT);
  out.push_str("\n\n");
  out.push_str(&format!(
    "When: {}\nPhotos: {}\n",
    spoken(&s.id, s.last.as_deref()),
    s.photos
  ));
  if s.categories.is_empty() {
    out.push_str("What the photos were called: nothing yet.\n");
  } else {
    let called: Vec<String> = s
      .categories
      .iter()
      .take(CATEGORIES_PER_LABEL)
      .map(|(id, n)| format!("{id} {n}"))
      .collect();
    out.push_str(&format!(
      "What the photos were called (category and how many photos): {}\n",
      called.join(", ")
    ));
  }
  let captions = spread(&text.captions, CAPTIONS_PER_LABEL);
  if captions.is_empty() {
    out.push_str(
      "Notes written on the photos: none — nobody has described \
       these yet.\n",
    );
  } else {
    out.push_str("Notes written on some of the photos:\n");
    for caption in captions {
      out.push_str("- ");
      out.push_str(caption);
      out.push('\n');
    }
  }
  let landmarks: Vec<&str> = text
    .landmarks
    .iter()
    .take(LANDMARKS_PER_LABEL)
    .map(String::as_str)
    .collect();
  if !landmarks.is_empty() {
    out.push_str(&format!(
      "Places a captioner guessed at (a guess, not a fact): {}\n",
      landmarks.join(", ")
    ));
  }
  out
}

/// An even spread across a session, capped at `max`, first and last included.
///
/// The captions of a wedding, in capture order, are the cake, the cake, and the
/// cake: "the first twelve" describes the first ten minutes of the day. Taking
/// every n-th is what says what the whole afternoon looked like.
///
/// `i * (n - 1) / (max - 1)` rather than `i * n / max`, and that is not pedantry:
/// the second one stops at 91 out of 100, so the sample never contains the last
/// photo — which is exactly the end of the afternoon a span-sensitive label needs.
/// The first form is strictly increasing whenever `n > max` (the step is larger
/// than one, so the floors differ), which means exactly `max` items, no
/// repetitions, and both ends present.
fn spread(items: &[String], max: usize) -> Vec<&str> {
  let n = items.len();
  if max == 0 {
    return Vec::new();
  }
  if n <= max {
    return items.iter().map(String::as_str).collect();
  }
  // One is not a spread, it is a pick: the first photo stands for the session.
  if max == 1 {
    return vec![items[0].as_str()];
  }
  (0..max)
    .map(|i| items[i * (n - 1) / (max - 1)].as_str())
    .collect()
}

/// Which word a line is labelling, and the text after it.
///
/// Tolerant of the markdown a chat model dresses a label in — `**Name:**`, a
/// leading `- `, a stray backtick — for the same reason `describe::field` is:
/// losing a good label over formatting is a bad trade. A line that merely contains
/// a colon is not a label, so the word before it has to be one the prompt asked
/// for, and short.
fn name_field(line: &str) -> Option<&str> {
  let head = line.trim_start_matches([
    ' ', '\t', '*', '#', '>', '`', '"', '\'', '-', '\u{2022}',
  ]);
  let at = head.find(':')?;
  let word = head[..at].trim().to_ascii_lowercase();
  // `eq_ignore_ascii_case` rather than a lowercased `match`, so the offset that
  // follows stays a valid byte index into the original line.
  if ["name", "label", "suggestion"].iter().any(|w| word == *w) {
    Some(&head[at + 1..])
  } else {
    None
  }
}

/// The label out of whatever the model replied.
///
/// The `NAME:` line wins, and only because that is what the prompt asked for.
/// Preferring it over "the first line" is what survives a chatty reply from either
/// end: a model that prefaces itself puts the label second, one that tacks on an
/// explanation puts it first, and a preamble is not a label in either case. With
/// no labelled line anywhere the first non-empty one is taken, so a model that
/// ignores the format still gets a usable label rather than a failure — same
/// direction `describe::parse` reads captions in.
///
/// **A labelled line is the answer, or there is no answer.** The fallback above is
/// for a model that ignored the format, and it must not fire for a model that
/// followed the format and wrote nothing: `Sure!\nNAME:` would otherwise save
/// `Sure!` as the afternoon's name. That is worse than the failure it avoids,
/// because `suggested` is the resume marker — a saved `Sure!` retires the session
/// from every future sweep and prints as a real label. So once a labelled line is
/// seen, the unlabelled lines stop being candidates.
///
/// A decline is not a label either. `describe::no_claim` is the caption step's list
/// of the ways a small model says no (`none`, `N/A`, `none visible.`) and the naming
/// model declines in the same ones; storing one would spend the same resume marker
/// on nothing. Failing instead counts it and asks again next run.
///
/// A reply longer than `MAX_LABEL_CHARS` is cut at the last word boundary that
/// fits rather than kept whole or thrown away: the label is at the front of a
/// runaway reply, an over-long one is edited by a human either way, and refusing it
/// would leave the session holding nothing but a failure count.
fn parse_label(reply: &str) -> Option<String> {
  let mut labelled = None;
  let mut first = None;
  for line in reply.lines() {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    match name_field(line) {
      Some(rest) => {
        labelled = Some(rest);
        break;
      }
      None => {
        if first.is_none() {
          first = Some(line);
        }
      }
    }
  }
  let bare = match labelled {
    Some(rest) => describe::clean(rest),
    None => describe::clean(first?),
  }?
  .trim_end_matches(['.', '!', ':', '。'])
  .trim()
  .to_string();
  let mut label = bare;
  if label.chars().count() > MAX_LABEL_CHARS {
    let head: String = label.chars().take(MAX_LABEL_CHARS).collect();
    // A comma is the better cut when there is one — `birthday party, backyard,
    // twenty` reads as a list rather than as a sentence broken in half — and
    // `rfind` returns a byte offset, so the slice lands on a boundary.
    let cut = head
      .rfind(',')
      .or_else(|| head.rfind(' '))
      .unwrap_or(head.len());
    label = format!(
      "{}…",
      head[..cut]
        .trim_end()
        .trim_end_matches([',', '.', ':'])
        .trim_end()
    );
  }
  (!label.is_empty() && !describe::no_claim(&label)).then_some(label)
}

/// A session's time spelled the way a person reads it: `2024-06-15, 18:00 to
/// 21:10`.
///
/// Not the compact id: the model needs the season as well as the hour, and
/// `20240615-180000` is a filename to it. A session that ran past midnight prints
/// its end with that end's own date, because "18:00 to 02:10" reads as three hours
/// rather than eight.
fn spoken(id: &str, last: Option<&str>) -> String {
  let Some((date, start)) = date_and_clock(id) else {
    // A stamp the grouper produced but this cannot read is still worth quoting
    // verbatim rather than replacing with a hole.
    return id.to_string();
  };
  let end =
    last.and_then(date_and_clock).map(|(end_date, end_clock)| {
      if end_date == date {
        end_clock
      } else {
        format!("{} {}", &end_date[5..], end_clock)
      }
    });
  match end {
    Some(end) if end != start => {
      format!("{date}, {start} to {end}")
    }
    _ => format!("{date}, {start}"),
  }
}

/// `20240615-180000` to `("2024-06-15", "18:00")`. `None` for anything that does
/// not look like a stamp, which `spoken` handles by saying so verbatim.
fn date_and_clock(stamp: &str) -> Option<(String, String)> {
  let (date, time) = stamp.split_once('-')?;
  Some((
    format!(
      "{}-{}-{}",
      date.get(0..4)?,
      date.get(4..6)?,
      date.get(6..8)?
    ),
    format!("{}:{}", time.get(0..2)?, time.get(2..4)?),
  ))
}

// The listing `photo-collect occasions` prints. The rows come out of the manifest
// already formatted; what lives here is the only spelling a human ever sees of a
// session, which is also the spelling `--name` writes against.

/// One session as a line: id, how many, when it ran, what anyone has called it,
/// what the photos in it are of, and the filenames inside the folder.
///
/// The span starts at the id because the id *is* the start — the session's first
/// photo, spelled as its file was named. `MIN(taken_at)` would be the other
/// choice, and in a session that mixes EXIF stamps with mtime stamps it names a
/// time on the wrong clock, sometimes before the session began.
pub fn session_line(
  s: &Session,
  label: &str,
  label_width: usize,
  categories: &str,
  cat_width: usize,
) -> String {
  let files = match (s.names.first(), s.names.last()) {
    (Some(first), Some(last)) if s.names.len() > 4 => {
      format!("{first} .. {last}")
    }
    _ => s.names.join(" "),
  };
  let id = s.id.as_str();
  format!(
    "{:<16} {:>5} photos  {:<14}  {:<label_width$}  {:<cat_width$}  {}",
    s.id,
    s.photos,
    format!("{}→{}", when(id, Some(id)), when(id, s.last.as_deref())),
    label,
    categories,
    if files.is_empty() {
      "-".to_string()
    } else {
      files
    },
  )
}

/// The session a write applies to.
///
/// It is the listing, and only when the listing is one session. That is the whole
/// safety rule for the one field in this tool that no pass can recompute: an id is
/// written when the grouper produced it and the operator is looking at it, so a
/// typo cannot put `Sample wedding` on somebody else's afternoon — the id either
/// appears on your screen or the command refuses and says what would narrow it.
pub fn target(sessions: &[Session]) -> Result<String> {
  match sessions {
    [only] => Ok(only.id.clone()),
    [] => bail!("nothing to name: the listing is empty"),
    many => bail!(
      "{} sessions listed: name one of them with --session <ID>, or a \
       --since that leaves a single session",
      many.len()
    ),
  }
}

/// A session's label as the listing prints it: a human's name plain, and a
/// model's suggestion with a `?` on the front.
///
/// The marker is not decoration. The difference between the two is that somebody
/// agreed to one and nobody agreed to the other, and a listing that printed them
/// identically would have the tool present its own guess as the library's history —
/// which is exactly what a screen reader, or a screenshot, cannot tell apart.
pub fn label(s: &Session) -> String {
  match (&s.name, &s.suggested) {
    (Some(name), _) => name.clone(),
    (None, Some(guess)) => format!("? {guess}"),
    (None, None) => String::new(),
  }
}

/// `14:30` for a photo on the day its session id names, `06-16 02:10` for one
/// after midnight: a session that ran into the next day should say so rather
/// than look like it happened twice.
pub fn when(id: &str, taken_at: Option<&str>) -> String {
  let Some((date, time)) = taken_at.and_then(|t| t.split_once('-'))
  else {
    return "?".to_string();
  };
  let clock = match (time.get(0..2), time.get(2..4)) {
    (Some(h), Some(m)) => format!("{h}:{m}"),
    _ => "--:--".to_string(),
  };
  match (id.split('-').next(), date.get(4..6), date.get(6..8)) {
    (Some(id_date), Some(mo), Some(d)) if id_date != date => {
      format!("{mo}-{d} {clock}")
    }
    _ => clock,
  }
}

/// The session's categories, strongest first, cut where the line stops being
/// readable and the remainder counted rather than dropped.
pub fn dominant(categories: &[(String, i64)], max: usize) -> String {
  let head: Vec<&str> = categories
    .iter()
    .take(max)
    .map(|(id, _)| id.as_str())
    .collect();
  if head.is_empty() {
    return "no categories yet".to_string();
  }
  let rest = categories.len() - head.len();
  format!(
    "{}{}",
    head.join(","),
    if rest > 0 {
      format!(" +{rest}")
    } else {
      String::new()
    }
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::manifest::{Listing, Manifest, Record, Status};
  use crate::model::FakeWriter;
  use std::path::Path;
  use std::sync::Mutex;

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
      status: Status::Placed,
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

  /// The newest 30 sessions: what `occasions` prints when nothing narrows it.
  fn page() -> Listing {
    Listing {
      limit: 30,
      ..Default::default()
    }
  }

  /// The same page from one date on, given the cut prefix `since_filter`
  /// produces rather than the date an operator typed.
  fn since(prefix: &str) -> Listing {
    Listing {
      since: Some(prefix.to_string()),
      limit: 30,
      ..Default::default()
    }
  }

  /// One session by id, which is also what a write is aimed at.
  fn one(id: &str) -> Listing {
    Listing {
      session: Some(id.to_string()),
      limit: 30,
      ..Default::default()
    }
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

  #[test]
  fn a_session_that_ran_past_midnight_says_so() {
    assert_eq!(
      when("20240615-230000", Some("20240615-234000")),
      "23:40"
    );
    assert_eq!(
      when("20240615-230000", Some("20240616-002000")),
      "06-16 00:20"
    );
    // A row that never got a timestamp is a hole in the span, not a crash and
    // not a silent `00:00`; a half-written one shows the gap rather than a time
    // that was never in the file.
    assert_eq!(when("20240615-230000", None), "?");
    assert_eq!(when("20240615-230000", Some("20240615")), "?");
    assert_eq!(when("20240615-230000", Some("20240615-1")), "--:--");
    // The id reads as the start of its own span, which is what the line uses it
    // for: it is the session's first photo, not a value aggregated over rows.
    assert_eq!(
      when("20240615-230000", Some("20240615-230000")),
      "23:00"
    );
  }

  /// The span starts at the id, and the filenames start in the same column
  /// whatever a session's categories or label happen to be.
  #[test]
  fn a_line_starts_at_its_id_and_lines_up_with_the_next() {
    let session = |categories: &[&str]| Session {
      id: "20240615-180000".into(),
      photos: 5,
      last: Some("20240615-184000".into()),
      categories: categories
        .iter()
        .map(|c| (c.to_string(), 3))
        .collect(),
      names: vec![
        "20240615-134500.jpg".into(),
        "20240615-180000.jpg".into(),
        "20240615-182000.jpg".into(),
        "20240615-183000.jpg".into(),
        "20240615-184000.jpg".into(),
      ],
      name: None,
      suggested: None,
    };
    let short = session(&["portrait"]);
    let long = session(&[
      "portrait",
      "occasion",
      "food",
      "architecture",
      "urban",
    ]);
    let (a, b) = (
      dominant(&short.categories, 4),
      dominant(&long.categories, 4),
    );
    let width = a.chars().count().max(b.chars().count());
    let line_a = session_line(&short, "", 0, &a, width);
    let line_b = session_line(&long, "", 0, &b, width);
    // 18:00, the id's own clock — not 13:45, which is where the scanned print in
    // the same session sits and which would read as a session starting before it
    // began.
    assert!(line_a.contains("18:00→18:40"), "{line_a}");
    assert_eq!(
      line_a.find("20240615-134500"),
      line_b.find("20240615-134500"),
      "the filenames line up: {line_a}\n{line_b}"
    );
    assert!(
      line_b.contains(" +1"),
      "the fifth category is counted, not dropped: {line_b}"
    );
  }

  /// A confirmed name and a model's guess have to be told apart by the line
  /// itself: a listing that printed both plain would present the tool's own guess
  /// as the library's history, and nobody reading a pasted line could tell which
  /// one they were looking at.
  #[test]
  fn a_suggestion_is_marked_and_a_name_is_not() {
    let named = Session {
      id: "20240615-180000".into(),
      photos: 312,
      last: Some("20240615-211000".into()),
      categories: vec![("occasion".into(), 288)],
      names: vec!["20240615-180000_a1b2c3d4.jpg".into()],
      name: Some("Sample wedding".into()),
      // A session can hold both: the guess is what the model said, the name is
      // what the human chose, and the name is the one that prints.
      suggested: Some("party, backyard".into()),
    };
    assert_eq!(label(&named), "Sample wedding");
    let guessed = Session {
      name: None,
      ..named.clone()
    };
    assert_eq!(label(&guessed), "? party, backyard");
    let untitled = Session {
      name: None,
      suggested: None,
      ..named.clone()
    };
    assert_eq!(label(&untitled), "");

    // The label column is padded to the widest on the page, so a named session
    // and its unnamed neighbour still print their filenames in one column.
    let wide = "Sample wedding, 2024";
    let named_line = session_line(&named, wide, 22, "occasion", 12);
    let plain_line = session_line(&untitled, "", 22, "occasion", 12);
    assert_eq!(
      named_line.find("20240615-180000_a1b2c3d4"),
      plain_line.find("20240615-180000_a1b2c3d4"),
      "{named_line}\n{plain_line}"
    );
    assert!(named_line.contains("Sample wedding"), "{named_line}");
  }

  /// A label can only be written to the session you are looking at, which is
  /// what makes a typo incapable of filing one afternoon under another
  /// afternoon's name.
  #[test]
  fn a_write_needs_the_listing_to_be_one_session() {
    let at = |id: &str| Session {
      id: id.into(),
      photos: 5,
      last: None,
      categories: vec![],
      names: vec![],
      name: None,
      suggested: None,
    };
    assert_eq!(
      target(&[at("20240615-180000")]).unwrap(),
      "20240615-180000"
    );
    let none: Vec<Session> = Vec::new();
    assert!(target(&none).unwrap_err().to_string().contains("empty"));
    let many = vec![at("20240615-180000"), at("20240609-120233")];
    let err = target(&many).unwrap_err().to_string();
    assert!(err.contains("2 sessions listed"), "{err}");
    assert!(err.contains("--session"), "{err}");
  }

  #[test]
  fn categories_are_cut_where_the_line_stops_being_readable() {
    let cats = |ids: &[&str]| -> Vec<(String, i64)> {
      ids.iter().map(|id| (id.to_string(), 1)).collect()
    };
    assert_eq!(dominant(&[], 4), "no categories yet");
    assert_eq!(
      dominant(&cats(&["portrait", "food"]), 4),
      "portrait,food"
    );
    assert_eq!(
      dominant(&cats(&["a", "b", "c", "d", "e", "f"]), 4),
      "a,b,c,d +2"
    );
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
      status: Status::Placed,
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
      Status::Excluded,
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
        Status::Excluded,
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
      status: Status::Placed,
      taken_at: None,
      ..Default::default()
    })
    .unwrap();
    m.upsert(&Record {
      src_path: "/p/junk.jpg".into(),
      status: Status::Placed,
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

    let list = m.sessions(&page(), 0.5).unwrap();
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
      m.sessions(&since("2024"), 0.5).unwrap().sessions.len(),
      1
    );
    assert_eq!(
      m.sessions(&since("20240615"), 0.5).unwrap().sessions.len(),
      1
    );
    let next_day = m.sessions(&since("20240616"), 0.5).unwrap();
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

    let list = m.sessions(&page(), 0.5).unwrap();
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
        m.sessions(&since(&filter), 0.5).unwrap().sessions.len(),
        1,
        "{raw} names the afternoon of the 15th"
      );
    }
    // The other side of the same comparison: the next day really is later.
    let filter = since_filter("2024-06-16").unwrap();
    assert!(m
      .sessions(&since(&filter), 0.5)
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

  // --- naming ----------------------------------------------------------

  /// A session of `photos` placed photos, named by its first, with `described`
  /// of its captions written. Returns the session id.
  fn session(
    m: &Manifest,
    cfg: &Occasions,
    start: i64,
    photos: usize,
    described: usize,
  ) -> String {
    for i in 0..photos {
      let src = format!("/p/{start}-{i}.jpg");
      let (s, t, ns) = shot(&src, start + i as i64 * 600);
      m.upsert(&Record {
        src_path: s,
        status: Status::Placed,
        taken_at: Some(t.clone()),
        mtime_ns: ns,
        out_path: Some(format!("/out/final/{t}.jpg")),
        answers: Some(r#"{"occasion":0.9,"portrait":0.6}"#.into()),
        ..Default::default()
      })
      .unwrap();
      if i < described {
        m.set_caption(
          &src,
          &format!("Caption number {i} of this session."),
          (i == 0).then_some("the old lighthouse"),
        )
        .unwrap();
      }
    }
    refresh(m, cfg).unwrap();
    m.occasion_rows()
      .unwrap()
      .iter()
      .find(|r| r.src_path == format!("/p/{start}-0.jpg"))
      .and_then(|r| r.occasion_id.clone())
      .expect("the run is long enough to be a session")
  }

  /// The three columns the pass writes are also the three states a session can
  /// be in, and the listing is what shows them: a name, a guess, and nothing.
  #[test]
  fn the_listing_carries_a_name_a_guess_and_neither() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
    };
    let b = base();
    let named = session(&m, &cfg, b, 3, 3);
    let guessed = session(&m, &cfg, b + 10 * HOUR, 3, 3);
    let bare = session(&m, &cfg, b + 20 * HOUR, 3, 0);

    m.set_name(&named, "Sample wedding").unwrap();
    m.set_suggestion(&guessed, "party in the yard").unwrap();

    let list = m.sessions(&page(), 0.5).unwrap();
    assert_eq!(list.sessions.len(), 3);
    let row = |id: &str| {
      list
        .sessions
        .iter()
        .find(|s| s.id == id)
        .expect("on the page")
    };
    let named_row = row(&named);
    assert_eq!(named_row.name.as_deref(), Some("Sample wedding"));
    assert_eq!(named_row.suggested, None);
    let guess_row = row(&guessed);
    assert_eq!(guess_row.name, None);
    assert_eq!(
      guess_row.suggested.as_deref(),
      Some("party in the yard")
    );
    let bare_row = row(&bare);
    assert_eq!(
      (bare_row.name.as_ref(), bare_row.suggested.as_ref()),
      (None, None)
    );

    // `--session` narrows the listing to one id, which is how `--name` knows
    // which session it is being asked about. An id nothing has is simply no
    // rows, and the footer still describes the library.
    let only = m.sessions(&one(&guessed), 0.5).unwrap();
    assert_eq!(only.sessions.len(), 1);
    assert_eq!(only.sessions[0].id, guessed);
    assert_eq!(only.sessions_total, 3);
    assert!(m
      .sessions(&one("20010101-000000"), 0.5)
      .unwrap()
      .sessions
      .is_empty());
  }

  /// The count in the footer has to keep the two apart: 40 guesses and no
  /// answers is a library that has been guessed at, not one that has been
  /// organised, and one number covering both would read as finished work.
  #[test]
  fn counts_keep_a_guess_apart_from_an_answer() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
    };
    let b = base();
    let a = session(&m, &cfg, b, 3, 0);
    let c = session(&m, &cfg, b + 10 * HOUR, 3, 0);
    let d = session(&m, &cfg, b + 20 * HOUR, 3, 0);
    assert_eq!(
      (
        m.name_counts().unwrap().named,
        m.name_counts().unwrap().suggested
      ),
      (0, 0),
      "a library nobody has labelled yet"
    );

    m.set_suggestion(&a, "birthday, indoors").unwrap();
    m.set_suggestion(&c, "beach day").unwrap();
    m.set_name(&d, "Sample family!").unwrap();
    assert_eq!(
      (
        m.name_counts().unwrap().named,
        m.name_counts().unwrap().suggested
      ),
      (1, 2)
    );

    // A label on a session that no longer exists — the photos regrouped under a
    // new id — is kept but not claimed: it is on no listing either, so counting
    // it would report work nobody can see.
    m.set_name("20010101-000000", "a session that is gone")
      .unwrap();
    assert_eq!(
      (
        m.name_counts().unwrap().named,
        m.name_counts().unwrap().suggested
      ),
      (1, 2),
      "the orphan row is left alone, and not counted"
    );
  }

  /// A suggestion pass is allowed to overwrite a suggestion. It is never allowed
  /// to overwrite a name, and the SQL says so by leaving the column out rather
  /// than by remembering to.
  #[test]
  fn a_suggestion_never_writes_over_a_name() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
    };
    let id = session(&m, &cfg, base(), 3, 0);
    let row = || {
      m.sessions(&one(&id), 0.5)
        .unwrap()
        .sessions
        .first()
        .expect("the session is listed")
        .clone()
    };

    m.set_suggestion(&id, "party, backyard").unwrap();
    assert_eq!(
      (row().name, row().suggested),
      (None, Some("party, backyard".into()))
    );

    m.set_name(&id, "Sample wedding").unwrap();
    assert_eq!(
      (row().name, row().suggested),
      (
        Some("Sample wedding".into()),
        Some("party, backyard".into())
      ),
      "the guess is kept beside the answer, and the answer is what prints"
    );

    // And the pass, run again over a library whose one session is now named,
    // writes nothing at all.
    let list = m.sessions(&page(), 0.5).unwrap();
    let queue = wanted(&list.sessions, Sweep::Untitled);
    assert!(queue.is_empty());
    let pass = ask_each(
      &m,
      &queue,
      &FakeWriter::new(|_, _| {
        unreachable!("an answered session is never asked")
      }),
    )
    .unwrap();
    assert_eq!(
      (pass.written, pass.failed, pass.stopped),
      (0, 0, false)
    );
    assert_eq!(row().name.as_deref(), Some("Sample wedding"));

    // Naming twice is a human editing their own mind.
    m.set_name(&id, "Sample couple's wedding").unwrap();
    assert_eq!(
      row().name.as_deref(),
      Some("Sample couple's wedding")
    );
  }

  /// Which sessions get asked is a rule, and the two sweeps differ by one `&&`.
  #[test]
  fn a_sweep_skips_what_is_already_answered() {
    let at =
      |id: &str, name: Option<&str>, guessed: Option<&str>| Session {
        id: id.into(),
        photos: 5,
        last: None,
        categories: vec![],
        names: vec![],
        name: name.map(str::to_string),
        suggested: guessed.map(str::to_string),
      };
    let sessions = vec![
      at("a", None, None),
      at("b", None, Some("a guess")),
      at("c", Some("an answer"), None),
      at("d", Some("an answer"), Some("a guess")),
    ];
    let ids = |sweep| {
      wanted(&sessions, sweep)
        .iter()
        .map(|s| s.id.as_str())
        .collect::<Vec<_>>()
    };
    assert_eq!(
      ids(Sweep::Untitled),
      vec!["a"],
      "a sweep is a resume: an existing guess is an answer nobody has read yet, \
       not a reason to pay for another one"
    );
    assert_eq!(
      ids(Sweep::Selected),
      vec!["a", "b"],
      "re-asking by id means the last guess was not good enough; a name still ends it"
    );
  }

  /// The whole pass, driven without a server: what a success writes, what a
  /// failure leaves, and when the pass decides the endpoint is useless.
  #[test]
  fn a_suggestion_pass_writes_guesses_and_leaves_names_alone() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
    };
    let b = base();
    let a = session(&m, &cfg, b, 3, 3);
    let c = session(&m, &cfg, b + 10 * HOUR, 3, 0);
    m.set_name(&c, "Sample family!").unwrap();

    let list = m.sessions(&page(), 0.5).unwrap();
    let queue = wanted(&list.sessions, Sweep::Untitled);
    assert_eq!(queue.len(), 1, "only the unnamed, unguessed session");
    let pass = ask_each(
      &m,
      &queue,
      &FakeWriter::new(|_, prompt| {
        let brief = prompt.instruction();
        // The brief is the interesting input, so assert on it from in here: the
        // categories, and the captions the session actually has.
        assert!(brief.contains("occasion 3"), "{brief}");
        assert!(brief.contains("Caption number 0"), "{brief}");
        assert!(brief.contains("the old lighthouse"), "{brief}");
        Ok("birthday party, backyard".to_string())
      }),
    )
    .unwrap();
    assert_eq!(
      (pass.written, pass.failed, pass.blind, pass.stopped),
      (1, 0, 0, false)
    );

    let after = m.sessions(&page(), 0.5).unwrap();
    let row =
      |id: &str| after.sessions.iter().find(|s| s.id == id).unwrap();
    assert_eq!(
      row(&a).suggested.as_deref(),
      Some("birthday party, backyard")
    );
    assert_eq!(
      row(&c).name.as_deref(),
      Some("Sample family!"),
      "the session the pass skipped is exactly as the human left it"
    );
  }

  /// A session nobody has described is still worth a guess, and the pass has to
  /// say that it made one out of nothing but categories.
  #[test]
  fn a_session_with_no_captions_is_counted_as_a_blind_guess() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
    };
    let bare = session(&m, &cfg, base(), 3, 0);
    let list = m.sessions(&page(), 0.5).unwrap();
    let queue = wanted(&list.sessions, Sweep::Untitled);
    assert_eq!(queue[0].id, bare);

    let said = Mutex::new(Vec::<String>::new());
    let pass = ask_each(
      &m,
      &queue,
      &FakeWriter::new(|_, prompt| {
        said.lock().unwrap().push(prompt.instruction().into());
        Ok("family, indoors".to_string())
      }),
    )
    .unwrap();
    assert_eq!((pass.written, pass.blind), (1, 1));
    let brief =
      said.lock().unwrap().first().expect("one brief").clone();
    assert!(
      brief.contains("nobody has described"),
      "the model is told it is working without captions: {brief}"
    );
    assert!(
      !brief.contains("Notes written on some of the photos:\n-"),
      "no invented quotes: {brief}"
    );
    assert!(
      !brief.contains("Places a captioner guessed"),
      "no landmarks either: {brief}"
    );
  }

  /// Eight failures and no successes is a dead endpoint, not eight bad photos —
  /// and the naming pass inherits that guard rather than grinding through a
  /// library's worth of sessions one request at a time.
  #[test]
  fn a_suggestion_pass_gives_up_when_nothing_works() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
    };
    for day in 0..20 {
      session(&m, &cfg, base() + day * 30 * HOUR, 3, 0);
    }
    let list = m.sessions(&page(), 0.5).unwrap();
    let queue = wanted(&list.sessions, Sweep::Untitled);
    assert_eq!(queue.len(), 20);

    let dead =
      FakeWriter::new(|_, _| Err(anyhow!("connection refused")));
    let pass = ask_each(&m, &queue, &dead).unwrap();
    assert!(
      pass.stopped,
      "nothing worked, so the pass said so and quit"
    );
    assert_eq!(
      (pass.written, pass.failed),
      (0, 8),
      "eight requests is the bill for discovering the server is not there"
    );
    assert_eq!(
      dead.asked(),
      8,
      "and it stopped asking rather than trying the other twelve"
    );
    assert_eq!(
      m.name_counts().unwrap().suggested,
      0,
      "a failed pass leaves the library exactly as it was"
    );
    assert_eq!(
      pass.blind, 0,
      "a pass that wrote no labels guessed from categories nothing"
    );

    // The conjunction is what makes the guard safe: one failure among many
    // successes is a session the model could not label, and the rest still get
    // their guesses.
    let pass = ask_each(
      &m,
      &queue,
      &FakeWriter::new(|n, _| {
        if n == 0 {
          Err(anyhow!("one unreadable row"))
        } else {
          Ok("afternoon, outdoors".to_string())
        }
      }),
    )
    .unwrap();
    assert!(
      !pass.stopped,
      "one failure is a library, not a dead endpoint"
    );
    assert_eq!((pass.written, pass.failed), (19, 1));
  }

  /// What the model says is not a label yet: the wrapping comes off, the first
  /// line wins, and an answer that ran on is cut at a word rather than kept or
  /// thrown away.
  #[test]
  fn a_label_is_one_line_with_the_wrapping_taken_off() {
    assert_eq!(
      parse_label("birthday party, backyard").as_deref(),
      Some("birthday party, backyard")
    );
    // The markdown and the label a chat model dresses the answer in.
    assert_eq!(
      parse_label("**Name:** Birthday party, backyard.").as_deref(),
      Some("Birthday party, backyard")
    );
    assert_eq!(
      parse_label("\"a graduation, indoors\"").as_deref(),
      Some("a graduation, indoors")
    );
    // A model that prefaces itself puts the answer second; the first non-empty
    // line is what both kinds of reply have in common.
    assert_eq!(
      parse_label("Sure!\nSuggestion: a beach day, ~10 people")
        .as_deref(),
      Some("a beach day, ~10 people")
    );
    // Over the ceiling: cut at the last comma that fits, so a list still reads
    // as a list rather than as a sentence broken in half.
    let long =
      "a birthday party in the backyard with about twenty people, \
                including several children and a dog, at sunset";
    let cut = parse_label(long).unwrap();
    assert!(cut.chars().count() <= MAX_LABEL_CHARS + 1, "{cut}");
    assert_eq!(
      cut,
      "a birthday party in the backyard with about twenty people…",
      "cut at the comma, not mid-word, and marked as cut: {cut}"
    );
    // Nothing usable, so the session keeps its NULL and the next run asks again.
    assert_eq!(parse_label(""), None);
    assert_eq!(parse_label("   \n\n  "), None);
  }

  /// A labelled line is the answer, or there is no answer. The fallback to "the
  /// first line" exists for a model that ignored the format, and letting it also
  /// fire when the format was followed and answered nothing would save a preamble
  /// as an afternoon's name — which, because `suggested` is the resume marker,
  /// would retire the session from every later sweep on top of mislabelling it.
  #[test]
  fn an_empty_label_is_a_failure_rather_than_a_preamble() {
    assert_eq!(parse_label("Sure!\nNAME:"), None);
    assert_eq!(parse_label("Sure!\nNAME:   \n"), None);
    assert_eq!(parse_label("**Name:**"), None);
    // A model that follows up with the label on its own line is not answered by
    // the preamble rule either: the labelled line came first, so the lines after
    // it stopped being candidates. Better a counted failure the next run retries
    // than a bullet saved as a name.
    assert_eq!(parse_label("NAME:\n- birthday party"), None);
    // A decline is not a label. The caption step already knows the ways a small
    // model says no, and the naming model says the same ones.
    assert_eq!(parse_label("NAME: none"), None);
    assert_eq!(parse_label("NAME: N/A"), None);
    assert_eq!(parse_label("none visible."), None);
    // Narrow on purpose: this begins with the letters of a decline and is the
    // answer worth keeping.
    assert_eq!(
      parse_label("NAME: Notre Dame, outdoors").as_deref(),
      Some("Notre Dame, outdoors")
    );
    // The cost of sharing that rule, stated rather than discovered: a label that
    // *begins* with the word reads as a decline too. It is counted as a failure,
    // so nothing wrong is stored and the next run asks again, and `--name` writes
    // it directly — which is the direction this whole step errs in.
    assert_eq!(parse_label("NAME: no party, just dinner"), None);
  }

  /// A session id typed from memory arrives with the punctuation of a date, and
  /// an exact match has to be tolerant of it — `--since` accepts `2024-06-15`, so
  /// `--session 2024-06-15 18:00` is the next thing anyone types.
  #[test]
  fn a_session_id_is_spelled_the_way_the_grouper_spells_it() {
    for typed in [
      "20240615-180000",
      "2024-06-15-180000",
      "2024-06-15 18:00:00",
      "20240615T180000",
      "  20240615_180000  ",
    ] {
      assert_eq!(session_filter(typed), "20240615-180000", "{typed}");
    }
    // Not a stamp at all: quoted back as typed, so a "no session" error shows
    // the operator their own typo rather than a mangling of it.
    assert_eq!(session_filter("last tuesday"), "last tuesday");
    // A day with no time is not a session id either — it matches nothing, and
    // the error should say so about the string that was typed.
    assert_eq!(session_filter("2024-06-15"), "2024-06-15");
  }

  /// The brief is the whole of what the model gets to work with, so it is worth
  /// pinning: the prompt up front, the time spelled out, the categories counted,
  /// an even sweep of the captions, and the landmark claims labelled as guesses.
  #[test]
  fn the_brief_says_when_how_many_and_what_was_seen() {
    let text = SessionText {
      captions: (0..40).map(|i| format!("caption {i}")).collect(),
      landmarks: vec!["the old lighthouse".into(), "a pier".into()],
    };
    let s = Session {
      id: "20240615-180000".into(),
      photos: 312,
      last: Some("20240615-211000".into()),
      categories: vec![
        ("occasion".into(), 288),
        ("portrait".into(), 201),
        ("food".into(), 74),
      ],
      names: vec![],
      name: None,
      suggested: None,
    };
    let brief = brief(&s, &text);
    assert!(brief.starts_with(NAME_PROMPT), "the ask comes first");
    assert!(
      brief.contains("When: 2024-06-15, 18:00 to 21:10"),
      "{brief}"
    );
    assert!(brief.contains("Photos: 312"), "{brief}");
    assert!(
      brief.contains("occasion 288, portrait 201, food 74"),
      "the counts are what tell a party from a photo of cake: {brief}"
    );
    assert!(brief.contains("- caption 0\n"), "{brief}");
    assert!(
      brief.contains("- caption 39\n"),
      "the last photo is in the sample"
    );
    assert!(
      !brief.contains("- caption 1\n"),
      "an even sweep, not the first twelve: {brief}"
    );
    assert_eq!(
      brief.lines().filter(|l| l.starts_with("- caption")).count(),
      CAPTIONS_PER_LABEL
    );
    assert!(
      brief.contains("Places a captioner guessed at (a guess, not a fact): the old lighthouse, a pier"),
      "distinct, and labelled as guesses: {brief}"
    );
  }

  /// A session that ran past midnight, spelled the way a person reads a time
  /// rather than the way a filename does.
  #[test]
  fn a_time_a_model_can_read_includes_the_day_it_ended_on() {
    assert_eq!(
      spoken("20240615-180000", Some("20240615-211000")),
      "2024-06-15, 18:00 to 21:10"
    );
    assert_eq!(
      spoken("20240615-230000", Some("20240616-004000")),
      "2024-06-15, 23:00 to 06-16 00:40",
      "18:00 to 02:10 would read as three hours, not eight"
    );
    assert_eq!(
      spoken("20240615-180000", Some("20240615-180000")),
      "2024-06-15, 18:00",
      "one moment on the clock is a moment, not a zero-length span"
    );
    assert_eq!(spoken("20240615-180000", None), "2024-06-15, 18:00");
    assert_eq!(spoken("junk", Some("junk")), "junk");
  }

  /// Two spellings of the same place are one claim. Deduped on the read, where
  /// the rows are: a brief that lists `Sydney Opera House` and `sydney opera
  /// house` has two lines saying one thing, and reads like two sightings.
  #[test]
  fn a_landmark_claim_is_counted_once_however_it_is_spelled() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
    };
    let b = base();
    for i in 0..3 {
      let src = format!("/l/{i}.jpg");
      let (s, t, ns) = shot(&src, b + i as i64 * 600);
      m.upsert(&Record {
        src_path: s,
        status: Status::Placed,
        taken_at: Some(t.clone()),
        mtime_ns: ns,
        out_path: Some(format!("/out/final/{t}.jpg")),
        ..Default::default()
      })
      .unwrap();
    }
    m.set_caption("/l/0.jpg", "note 0", Some("the old lighthouse"))
      .unwrap();
    m.set_caption("/l/1.jpg", "note 1", Some("THE OLD LIGHTHOUSE"))
      .unwrap();
    m.set_caption("/l/2.jpg", "note 2", Some("a pier")).unwrap();
    refresh(&m, &cfg).unwrap();
    let id = id_of(&m, "/l/0.jpg").expect("a session");

    let text = m.session_text(&id).unwrap();
    assert_eq!(text.captions.len(), 3);
    assert_eq!(
      text.landmarks,
      vec!["the old lighthouse", "a pier"],
      "first spelling wins, in the order they appear"
    );
  }

  /// The sample has to cover the afternoon rather than its first ten minutes.
  #[test]
  fn a_spread_covers_the_whole_session_and_never_repeats() {
    let items: Vec<String> =
      (0..100).map(|i| i.to_string()).collect();
    let got = spread(&items, 12);
    assert_eq!(got.len(), 12);
    assert_eq!(got[0], "0");
    assert_eq!(*got.last().unwrap(), "99");
    let mut sorted = got.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 12, "{got:?}");
    // Fewer photos than the cap, and the cap of one, and nothing at all.
    assert_eq!(spread(&items[..3], 12).len(), 3);
    assert_eq!(spread(&items, 1), vec!["0"]);
    assert!(spread(&items, 0).is_empty());
    assert!(spread(&[], 12).is_empty());
  }
}
