//! Occasions: the runs of photos that came off one camera in one afternoon.
//!
//! Derived from `taken_at`, never asked: the pass rewrites `occasion_id` from
//! scratch every run, so nothing goes stale. An occasion is metadata on a row that
//! is already placed — no photo changes folder or decision because of what it
//! landed next to.
//!
//! Its label is derived too, out of the categories and captions the occasion's own
//! photos already carry, which is what lets a lost database lose the names with it:
//! [`name`] fills in whatever is missing at the end of a run and asks about nothing
//! that already has a label.
//!
//! Why the `occasion` question cannot answer any of this:
//! [docs/internals.md](../docs/internals.md#occasion).

use crate::config::Occasions;
use crate::describe;
use crate::manifest::{Manifest, Occasion, OccasionText};
use crate::model::{ask, Prompt, Writer};
use crate::naming;
use crate::progress::clock;
use anyhow::{bail, Result};
use std::collections::HashMap;
use std::time::Instant;

/// One placed photo as the grouper sees it. Everything is read off the row —
/// including which clock the timestamp came from, so no column has to record it.
///
/// Borrows rather than owns: a refresh touches every placed row, and a path
/// copied into the points, again into its occasion, and a third time into the
/// change list is what turns a few tens of megabytes into a few hundred.
struct Point<'a> {
  src_path: &'a str,
  /// As the manifest stores it, and as the JPEG in `final/` was named from it.
  taken_at: &'a str,
  /// `taken_at` read as if it were UTC. `None` when it will not parse.
  raw: Option<i64>,
  /// The source file's mtime, UTC by construction: the other half of what
  /// [`naming::offset`] measures and the whole position of a photo with no EXIF.
  mtime_ns: i64,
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
    Self {
      src_path,
      taken_at,
      raw: naming::epoch_from_taken_at(taken_at),
      mtime_ns,
      from_mtime: naming::from_fallback(taken_at, mtime_ns),
    }
  }

  /// Where the photo sits on the one axis grouping happens on: EXIF stamps
  /// pulled back to UTC by the library's offset, everything else already there.
  fn at(&self, offset: i64) -> Option<i64> {
    if self.from_mtime {
      Some(self.mtime_ns.div_euclid(naming::NANOS))
    } else {
      self.raw.map(|raw| raw - offset)
    }
  }
}

/// Split into occasions: photos no further apart than `gap_hours`, in runs of at
/// least `min_photos`.
///
/// Returns `(id, src_paths)` sorted by id. The id is the earliest member's
/// `taken_at`, spelled exactly as the JPEGs were named, so an occasion id and the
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
  // places between runs and change an occasion id.
  moments.sort_unstable_by(|a, b| {
    a.0.cmp(&b.0).then_with(|| a.1.src_path.cmp(b.1.src_path))
  });

  let mut occasions: HashMap<&str, Vec<&str>> = HashMap::new();
  let mut run: Vec<(i64, &Point)> = Vec::new();
  for entry in moments {
    // A gap of exactly `gap_hours` still belongs to the run; only a longer one
    // says the afternoon ended.
    if !run.is_empty() && entry.0 - run[run.len() - 1].0 > gap {
      close(&run, cfg, &mut occasions);
      run.clear();
    }
    run.push(entry);
  }
  close(&run, cfg, &mut occasions);

  let mut out: Vec<(&str, Vec<&str>)> =
    occasions.into_iter().collect();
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
  occasions: &mut HashMap<&'a str, Vec<&'a str>>,
) {
  let Some((_, first)) = run.first() else {
    return;
  };
  if run.len() < cfg.min_photos {
    return;
  }
  // Two runs that start in the same second are the same moment however they got
  // separated, so they share an id and merge on the way out rather than
  // producing two occasions a `GROUP BY` cannot tell apart.
  occasions
    .entry(first.taken_at)
    .or_default()
    .extend(run.iter().map(|(_, p)| p.src_path));
}

/// What a refresh did.
#[derive(Debug)]
pub struct Refresh {
  pub occasions: usize,
  pub photos: usize,
  /// Rows whose `occasion_id` actually changed. Zero means the library already
  /// looked like this, which is worth knowing before a run claims to have done
  /// something.
  pub changed: usize,
  /// Labels that went because the id they were stored at stopped existing: an
  /// occasion that gains an earlier photo is the same afternoon under a new key, and
  /// one that drops under `min_photos` is no afternoon at all.
  ///
  /// This is the one number on the line that can report a *loss* rather than a
  /// change, and with `[occasions].name` off it is the only place in the tool where
  /// a person's own typing can be destroyed — by `occasions --refresh`, which is a
  /// listing, and which an operator reaches for to see what a new `gap_hours` would
  /// do. So `refresh` carries it and both printers say it ([`label_note`]) rather
  /// than leaving the rule to three paragraphs of prose.
  pub dropped_labels: usize,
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
  // timestamp, and a timestamp is not a reason to stay in the occasion.
  let points: Vec<Point<'_>> = rows
    .iter()
    .filter(|r| r.placed)
    .map(|r| Point::new(&r.src_path, &r.taken_at, r.mtime_ns))
    .collect();
  let (offset, agreed) =
    naming::offset(points.iter().map(|p| (p.taken_at, p.mtime_ns)));
  let occasions = group(&points, offset, cfg);

  let mut owner: HashMap<&str, &str> = HashMap::new();
  for (id, srcs) in &occasions {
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
  let dropped_labels = manifest.set_occasions(&changes)?;
  Ok(Refresh {
    occasions: occasions.len(),
    photos: owner.len(),
    changed: changes.len(),
    dropped_labels,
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

/// How the labels a refresh dropped read next to the row count: nothing when
/// nothing went, which is every ordinary run, and the number when something did.
///
/// A count on its own would be half a sentence, because whether a lost label comes
/// back is a config key's business: `naming` is `[occasions].name`, and the two
/// answers are different enough that printing the same clause either way would be
/// saying *nothing happened* to someone who just lost a name for good, or *you are
/// covered* to someone whose listing is not going to re-name anything. Note that the
/// `true` branch does not promise this command does it — `occasions --refresh` names
/// nothing, and only a run does.
pub fn label_note(dropped: usize, naming: bool) -> String {
  if dropped == 0 {
    return String::new();
  }
  let plural = dropped != 1;
  format!(
    " · {} occasion{} lost {} label{} — {}",
    dropped,
    if plural { "s" } else { "" },
    if plural { "their" } else { "its" },
    if plural { "s" } else { "" },
    if naming {
      "a run with [occasions].name on re-derives them"
    } else {
      "[occasions].name is off, so nothing re-derives them"
    }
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

/// Turn a `--since` value into the prefix that compares against an occasion id.
///
/// Ids are `YYYYMMDD-HHMMSS`, so a prefix filter does the right thing on its
/// own: `2024` takes the year, `2024-06-15` takes from that day on. Accepted
/// with the punctuation a human types and compared with none.
///
/// Cut to the day, and that is not a limitation papered over: a longer prefix
/// would be silently wrong rather than merely ignored, because an id has a `-`
/// in the ninth place and `-` sorts before every digit — `20240615-180000 >=
/// 202406151430` is false for every photo ever taken, so a time of day would
/// drop the whole day it names. An occasion is a day-scale thing; ask it for a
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

/// Turn a `--occasion` value into an occasion id.
///
/// Tolerant of the punctuation a human types from memory in the one case where
/// it cannot be wrong: an occasion is an exact id, not a range, so `2024-06-15
/// 18:00`, `20240615_180000` and `20240615-180000` are all safe to spell alike.
/// `--since` has to *cut* its punctuation because a longer prefix sorts wrong;
/// nothing here can sort wrong, so nothing here discards a minute.
///
/// Anything that is not fourteen digits comes back trimmed and unchanged, so the
/// "no occasion" error still quotes what was typed rather than a mangling of it.
pub fn occasion_filter(raw: &str) -> String {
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

/// The prompt an occasion's label is asked for with.
///
/// A `const` for the same reason [`crate::describe::PROMPT`] is one: two runs over
/// the same library have to say the same thing, and a change of wording belongs in
/// a diff rather than in somebody's config file.
///
/// It asks for a note in a calendar rather than a title, and it refuses proper
/// nouns on purpose. The model is told what the photos are of and never who was
/// there — nothing in this tool knows that, by design — and a label that invents a
/// name is worse than one that says `birthday, backyard`: an operator adds
/// "Anna's" from memory, but not once the field already claims to know.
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

/// The line restated, because both refusals end the same way: a model shown only
/// a complaint fixes the complaint and leaves the format broken.
const SHAPE: &str = concat!(
  "Reply with exactly one line and no other text:\n",
  "NAME: <at most 6 words, no full stop>",
);

/// The rule that broke, with the line restated under it. A refusal that only
/// complains gets the complaint fixed and the format left broken.
fn refused(why: &str) -> String {
  format!("{why}\n{SHAPE}")
}

/// Sent back to a model whose label ran on — checked in `read_label`, because a
/// request ceiling is a fuse on a runaway generation and cannot tell one from a
/// model that thought at length before answering six words.
fn too_long() -> String {
  refused("Your label is too long.")
}

/// Sent back to a model that wrote prose, or a decline, or nothing.
fn not_a_label() -> String {
  refused("That is not a label.")
}

/// How many of an occasion's captions go into one prompt.
///
/// Twelve is a few hundred words, which is a comfortable share of a small model's
/// context — and twelve is plenty in the only way that matters: a label needs a
/// sense of the afternoon, not the four hundredth description of the same cake.
const CAPTIONS_PER_LABEL: usize = 12;

/// Ceiling on the landmark claims quoted beside them. Lower than the caption count
/// because those are the least reliable words in the database, and a prompt that
/// recites four of them has started to read like evidence.
const LANDMARKS_PER_LABEL: usize = 4;

/// Ceiling on the categories. The whole question set is small enough to name, all
/// of them at once is a photo of everything and nothing, and the top few by
/// count is the shape of the afternoon anyway.
const CATEGORIES_PER_LABEL: usize = 8;

/// A label is a handful of words. The reply over this is refused and sent back to
/// the model — see `read_label` and the note in `parse_label`.
const MAX_LABEL_CHARS: usize = 60;

/// What a naming pass did.
#[derive(Debug, Default)]
pub struct Names {
  pub named: usize,
  /// Occasions asked about that produced nothing usable. Their rows are untouched,
  /// so the next run asks again — the same reason a failed caption is a retry
  /// rather than a dead end.
  pub failed: usize,
  /// Labels made for an occasion with no captions at all, so the name is a guess off
  /// two category names and nothing else. Counted because it predicts which labels
  /// to distrust, and said out loud because on those occasions a thin label is the
  /// most the library had to offer rather than the model's doing.
  pub bare: usize,
  /// The pass stopped early because nothing was working (`describe::give_up`).
  pub stopped: bool,
}

impl Names {
  /// Whether the pass is worth a line under a run's summary.
  ///
  /// Naming nothing is the ordinary state of a library that has been named once,
  /// and a line printed on every run is a line that stops being read. What is not
  /// quiet is a pass that *failed*: a run that spent eight requests and wrote no
  /// labels has to say so, because the alternative reading of a silent naming pass
  /// is "there was nothing to name", which is the one thing that was not true.
  pub fn is_quiet(&self) -> bool {
    self.named == 0 && self.failed == 0 && !self.stopped
  }

  /// The line a naming pass prints. `bare` is in it because a thin label is not
  /// the model's fault on those occasions, and `stopped` because a pass that bailed
  /// after eight failures wrote one name and did not cover the library.
  pub fn line(&self) -> String {
    let mut parts = vec![format!("names: {} derived", self.named)];
    if self.bare > 0 {
      parts.push(format!(
        "{} from categories alone (no alt text)",
        self.bare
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
/// occasions number in the hundreds, and one by one keeps the requests arriving in
/// the order the queue is in and makes the giving-up rule a loop counter rather
/// than two atomics.
fn ask_each(
  manifest: &Manifest,
  queue: &[Occasion],
  writer: &dyn Writer,
) -> Result<Names> {
  let mut out = Names::default();
  let total = queue.len();
  // The line below counts two things, which is why it is not a `Beat` — but the
  // clock it adds is spelled the way every other pass spells one.
  let started = Instant::now();
  for (n, s) in queue.iter().enumerate() {
    let n = n + 1;
    let text = manifest.occasion_text(&s.id)?;
    // An occasion with no captions is a label guessed off two category names, which
    // is the one to distrust — but only once there is a label to distrust, so this
    // is remembered here and counted where the write happens.
    let bare = text.captions.is_empty();
    match label_of(writer, &brief(s, &text)) {
      Ok(label) => {
        manifest.set_name(&s.id, &label)?;
        out.named += 1;
        if bare {
          out.bare += 1;
        }
      }
      // Nothing is written, so the occasion still has no row in `occasion_names`
      // and the next run asks it again: a failure is provisional here in the same
      // way a failed caption is, and never a verdict about the afternoon.
      Err(e) => {
        eprintln!("could not name {}: {e:#}", s.id);
        out.failed += 1;
        if describe::give_up(out.named, out.failed) {
          out.stopped = true;
          break;
        }
      }
    }
    if total > 10 && (n.is_multiple_of(10) || n == total) {
      println!(
        "[{n}/{total}] named={} failed={} {}",
        out.named,
        out.failed,
        clock(started.elapsed(), n, total)
      );
    }
  }
  Ok(out)
}

/// One ask, one label: the brief in, six usable words out — or a second ask that
/// shows the model its own answer and says which rule it broke.
///
/// A reply that says nothing is a failure rather than an empty label, and it is
/// one here rather than in the transport because *this* is where six words are
/// what was asked for. A stored nothing would retire the occasion from every later
/// pass, since having a name is what the queue asks about.
fn label_of(writer: &dyn Writer, brief: &str) -> Result<String> {
  ask(writer, "label", &Prompt::text(brief), read_label)
}

/// Read one reply as a label, or say which rule it broke — and that sentence is
/// what goes back to the model with its own answer attached.
fn read_label(reply: &str) -> Result<String, String> {
  let label = parse_label(reply).ok_or_else(not_a_label)?;
  if label.chars().count() > MAX_LABEL_CHARS {
    return Err(too_long());
  }
  Ok(label)
}

/// Name the occasions the library has no label for, and leave the ones it has.
///
/// This is `[occasions].name`, run at the end of every `ingest` and every
/// `rebuild` that writes. It is a cache-miss handler, not a ceremony: the queue is
/// [`Manifest::unnamed`], so an afternoon already labelled is not asked about twice,
/// a pass interrupted by a kill resumes by itself, and a library that has been
/// named costs one query and no requests.
///
/// And the same rule is the hand's protection. Nothing here overwrites a label that
/// stands, so the one way to change an afternoon's name — a word you like better, or
/// a regroup that produced a label nothing agrees with — is to delete the row and
/// let the next pass answer again, or to write the word yourself and have every later
/// pass walk past it. `upsert` leaving `alt` alone is the same shape.
///
/// `category_min` is the model's, not the occasions' — the same floor that decides
/// whether a photo *has* a category is the one that decides whether an occasion's
/// brief mentions it, so a brief and `stats` cannot disagree about what a photo was
/// called.
pub fn name(
  manifest: &Manifest,
  writer: &dyn Writer,
  category_min: f64,
) -> Result<Names> {
  let queue = manifest.unnamed(category_min)?;
  if queue.is_empty() {
    return Ok(Names::default());
  }
  // Said up front because this is the pass that costs a generation each time, and
  // because nobody asked for it by name this run: `[occasions].name` was already on.
  // One occasion is not worth a line of its own — the pass prints what it did when it
  // is done — but a library meeting itself for the first time is about to make four
  // hundred requests, and that number wants to be on the screen before they happen.
  if queue.len() > 1 {
    println!(
      "names: {} occasions queued · one request each",
      queue.len()
    );
  }
  ask_each(manifest, &queue, writer)
}

/// The text a label is made of: the prompt, and what the library already
/// knows about one occasion.
///
/// The order is the order of trustworthiness. Categories first, because they are
/// always there and they say what kind of afternoon it was. Captions next, because
/// they are what separates `people, food` from `birthday party, backyard, ~20
/// people`. Landmarks last and named as guesses, because they are claims off the
/// same model that wrote the captions and a brief that presents them as facts gets
/// them back as answers.
///
/// An occasion nobody has described still gets a label — a thin one, counted in
/// [`Names::bare`] rather than skipped, because "portrait, child" is still more
/// than a timestamp and the operator can see why it is thin.
fn brief(s: &Occasion, text: &OccasionText) -> String {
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

/// An even spread across an occasion, capped at `max`, first and last included.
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
  // One is not a spread, it is a pick: the first photo stands for the occasion.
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
/// a colon is not a label, so the word before it has to be one a model plausibly
/// heads the answer with: `NAME:` is what the prompt spells, `label` is the word in
/// the prompt's own last line.
///
/// `suggestion` is a word this tool no longer has a meaning for, and it stays
/// because of what dropping it would do rather than out of sentiment: an
/// unrecognised heading is not a field, so `Sure!\nSuggestion: a beach day` would
/// fall through to the first line and store `Sure` — the preamble-as-name
/// [`parse_label`] goes out of its way to avoid, and the worse of the two here
/// because a stored label retires the afternoon from every later pass. The word is
/// cheap; a name nobody chose, kept for good, is not.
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
/// because a name is what the queue filters on — a saved `Sure!` retires the
/// occasion from every later pass and prints as the library's own word for the day.
/// So once a labelled line is seen, the unlabelled lines stop being candidates.
///
/// A decline is not a label either. `describe::no_claim` is the caption step's list
/// of the ways a small model says no (`none`, `N/A`, `none visible.`) and the naming
/// model declines in the same ones; storing one would spend the same retirement on
/// nothing. Failing instead counts it and asks again next run.
///
/// Length is checked one level up, in `read_label`, and a reply over it is refused
/// rather than trimmed.
///
/// This used to cut at the last word boundary that fit and keep `a birthday party
/// in the…`, on the theory that an over-long label is edited by hand either way.
/// That underestimated what a stored label *is*: having one is what takes an
/// occasion off the naming queue, so the truncation was the one outcome no later
/// run would revisit, while a refusal is precisely what a later run fixes — and a
/// refusal now costs the model one more ask with its own reply in front of it
/// (`crate::model::ask`) before it costs the occasion anything.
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
  let label = bare;
  (!label.is_empty() && !describe::no_claim(&label)).then_some(label)
}

/// An occasion's time spelled the way a person reads it: `2024-06-15, 18:00 to
/// 21:10`.
///
/// Not the compact id: the model needs the season as well as the hour, and
/// `20240615-180000` is a filename to it. An occasion that ran past midnight prints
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
// already formatted; what lives here is the only spelling a human ever sees of an
// occasion — which is also the id a label is stored against, so a person correcting
// one with `sqlite3` is typing the string on their screen.

/// One occasion as a line: id, how many, when it ran, what anyone has called it,
/// what the photos in it are of, and the filenames inside the folder.
///
/// The span starts at the id because the id *is* the start — the occasion's first
/// photo, spelled as its file was named. `MIN(taken_at)` would be the other
/// choice, and in an occasion that mixes EXIF stamps with mtime stamps it names a
/// time on the wrong clock, sometimes before the occasion began.
pub fn occasion_line(
  s: &Occasion,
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

/// The occasion's label as the listing prints it: the derived label, or nothing
/// where there is none.
///
/// There is no marker in front of it, and that is the point of step 5. A `?` used to
/// be the difference between a label somebody agreed to and a guess nobody had read,
/// and it was the only place in the listing that claim was made; with one source for
/// both there is nothing left to distinguish, and a marker would have to mean
/// "guessed" about every row on the page — which is true of all of them and therefore
/// worth saying once, in the docs, rather than repeating down a column.
pub fn label(s: &Occasion) -> String {
  s.name.clone().unwrap_or_default()
}

/// `14:30` for a photo on the day its occasion id names, `06-16 02:10` for one
/// after midnight: an occasion that ran into the next day should say so rather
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

/// The occasion's categories, strongest first, cut where the line stops being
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
  use anyhow::anyhow;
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
      utc * naming::NANOS,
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
      (utc + drift) * naming::NANOS,
    )
  }

  fn to_points(rows: &[(String, String, i64)]) -> Vec<Point<'_>> {
    rows.iter().map(|(s, t, m)| Point::new(s, t, *m)).collect()
  }

  /// The clock vote over the rows a test built — the same call `refresh` makes,
  /// on the two stamps a row carries rather than on anything this module adds.
  fn offset_of(rows: &[(String, String, i64)]) -> (i64, usize) {
    naming::offset(
      rows.iter().map(|(_, taken, ns)| (taken.as_str(), *ns)),
    )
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

  /// The newest 30 occasions: what `occasions` prints when nothing narrows it.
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

  /// One occasion by id, which is also what a write is aimed at.
  fn one(id: &str) -> Listing {
    Listing {
      occasion: Some(id.to_string()),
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
      "the far end of the afternoon is the same occasion"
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
        min_photos: 11,
        ..Default::default()
      }
    )
    .is_empty());
  }

  #[test]
  fn a_occasion_that_ran_past_midnight_says_so() {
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
    // for: it is the occasion's first photo, not a value aggregated over rows.
    assert_eq!(
      when("20240615-230000", Some("20240615-230000")),
      "23:00"
    );
  }

  /// The span starts at the id, and the filenames start in the same column
  /// whatever an occasion's categories or label happen to be.
  #[test]
  fn a_line_starts_at_its_id_and_lines_up_with_the_next() {
    let occasion = |categories: &[&str]| Occasion {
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
    };
    let short = occasion(&["portrait"]);
    // `golden_hour` is in here on purpose: it is the longest id in the set now that
    // `architecture` is gone, and the width this test is about is the width the
    // longest category forces.
    let long = occasion(&[
      "portrait",
      "occasion",
      "food",
      "golden_hour",
      "buildings",
    ]);
    let (a, b) = (
      dominant(&short.categories, 4),
      dominant(&long.categories, 4),
    );
    let width = a.chars().count().max(b.chars().count());
    let line_a = occasion_line(&short, "", 0, &a, width);
    let line_b = occasion_line(&long, "", 0, &b, width);
    // 18:00, the id's own clock — not 13:45, which is where the scanned print in
    // the same occasion sits and which would read as an occasion starting before it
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

  /// A derived label prints plain, and an occasion nobody has named prints the
  /// same number of columns with the label column empty: the filenames are what
  /// a reader lines up, and they have to land in one column whether or not the
  /// model had anything to say about the afternoon.
  #[test]
  fn a_label_prints_plain_and_pads_like_any_other() {
    let named = Occasion {
      id: "20240615-180000".into(),
      photos: 312,
      last: Some("20240615-211000".into()),
      categories: vec![("occasion".into(), 288)],
      names: vec!["20240615-180000_a1b2c3d4.jpg".into()],
      name: Some("Sample wedding".into()),
    };
    assert_eq!(label(&named), "Sample wedding");
    let untitled = Occasion {
      name: None,
      ..named.clone()
    };
    assert_eq!(label(&untitled), "");

    // The label column is padded to the widest on the page. Nothing marks a
    // label as derived, because every label in the library is derived and a
    // column of markers would say nothing — see [`label`].
    let wide = "Sample wedding, 2024";
    let named_line = occasion_line(&named, wide, 22, "occasion", 12);
    let plain_line = occasion_line(&untitled, "", 22, "occasion", 12);
    assert_eq!(
      named_line.find("20240615-180000_a1b2c3d4"),
      plain_line.find("20240615-180000_a1b2c3d4"),
      "{named_line}\n{plain_line}"
    );
    assert!(named_line.contains("Sample wedding"), "{named_line}");
    assert!(
      !named_line.contains('?'),
      "no marker: nothing is left to tell apart"
    );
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

    let (offset, agreed) = offset_of(&rows);
    let pts = to_points(&rows);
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

    let (offset, agreed) = offset_of(&rows);
    let pts = to_points(&rows);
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

  /// `upsert` clears `occasion_id` — it just rewrote the `taken_at` the occasion is
  /// derived from — so a reprocessed photo loses its id and gets it back from the
  /// refresh at the end of the same run. Losing it is the point: the one thing
  /// that must never happen is a row keeping the occasion of a timestamp it no
  /// longer has. A caption, which nothing can recompute, survives the same
  /// rewrite; see `upsert`.
  #[test]
  fn a_reprocessed_photo_loses_its_occasion_and_wins_it_back() {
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

    // What a re-ask does: the whole row is written fresh, so the occasion id is
    // not on it.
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
      "a fresh row cannot claim an occasion it was never grouped into"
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
      (first.occasions, first.photos, first.changed),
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
      (second.occasions, second.photos, second.changed),
      (1, 5, 0)
    );
  }

  /// Moving a JPEG into `exclude/` is a human saying it was not part of the
  /// party, so the next refresh takes it out — and it stops counting toward
  /// `min_photos` on the way, because a run only earns the threshold with the
  /// photos that are still in the library.
  #[test]
  fn a_photo_dragged_out_of_the_library_leaves_its_occasion() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
      ..Default::default()
    };
    let b = base();
    for i in 0..6 {
      let (s, t, ns) = shot(&format!("/p/{i}.jpg"), b + i * 600);
      place(&m, &s, &t, ns, None);
    }
    let first = refresh(&m, &cfg).unwrap();
    assert_eq!((first.occasions, first.photos), (1, 6));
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
    assert_eq!((after.occasions, after.photos), (1, 5));
    assert_eq!(
      id_of(&m, "/p/2.jpg"),
      None,
      "a vetoed photo is not in anybody's occasion"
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
    assert_eq!((after.occasions, after.photos), (0, 0));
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
      ..Default::default()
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
    assert_eq!((r.occasions, r.photos, r.changed), (0, 0, 0));
    // The undated row is never read at all; the one whose `taken_at` is not a
    // timestamp is read and then set aside, id still NULL.
    let rows = m.occasion_rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].src_path, "/p/junk.jpg");
    assert_eq!(rows[0].occasion_id, None);
  }

  #[test]
  fn a_listed_occasion_shows_its_span_categories_and_files() {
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

    let list = m.occasions(&page(), 0.5).unwrap();
    assert_eq!(list.occasions.len(), 1);
    let s = &list.occasions[0];
    assert_eq!((s.id.as_str(), s.photos), ("20240615-230000", 5));
    assert_eq!(
      s.last.as_deref(),
      Some("20240616-002000"),
      "the span crosses midnight and says so, against an id on the day before"
    );
    // The tally `stats` reads out of the answers, over this occasion's rows:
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
      (list.placed, list.grouped, list.occasions_total),
      (5, 5, 1)
    );

    // `--since` filters occasions by the date their id names, and only the
    // listing: the footer still describes the whole library, so a page that
    // filters everything out does not look like an empty library.
    assert_eq!(
      m.occasions(&since("2024"), 0.5).unwrap().occasions.len(),
      1
    );
    assert_eq!(
      m.occasions(&since("20240615"), 0.5)
        .unwrap()
        .occasions
        .len(),
      1
    );
    let next_day = m.occasions(&since("20240616"), 0.5).unwrap();
    assert!(next_day.occasions.is_empty());
    assert_eq!(
      (next_day.placed, next_day.grouped, next_day.occasions_total),
      (5, 5, 1)
    );
  }

  /// The span is measured on the clock the id is spelled on. `taken_at` mixes
  /// two clocks, and with the library's offset to the west the mtime family sits
  /// *ahead* of the camera's, so a maximum taken across the whole occasion printed
  /// a forty-minute evening as a five-hour one.
  #[test]
  fn a_mixed_clock_occasion_prints_the_span_of_its_own_clock() {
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

    let list = m.occasions(&page(), 0.5).unwrap();
    let s = &list.occasions[0];
    assert_eq!((s.id.as_str(), s.photos), ("20240615-130000", 6));
    assert_eq!(
      s.last.as_deref(),
      Some("20240615-134000"),
      "the evening ends where the camera's own stamps say it ended, not at the \
       print's UTC name: {:?}",
      s.last
    );
    // The print is still in the occasion and still named. It is only the span
    // that refuses to be measured across two clocks, never who belongs.
    assert!(s.names.iter().any(|n| n == "20240615-180500.jpg"));
  }

  /// `since_filter` and `occasions` have to agree about the spelling of a date:
  /// the filter strips the punctuation a human types, the comparison runs against
  /// an id that keeps its `-`, and a value longer than the day used to sort after
  /// every occasion on the day it named — matching nothing while looking like a
  /// perfectly reasonable `--since`.
  #[test]
  fn a_since_reaches_the_occasions_it_names() {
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
        m.occasions(&since(&filter), 0.5).unwrap().occasions.len(),
        1,
        "{raw} names the afternoon of the 15th"
      );
    }
    // The other side of the same comparison: the next day really is later.
    let filter = since_filter("2024-06-16").unwrap();
    assert!(m
      .occasions(&since(&filter), 0.5)
      .unwrap()
      .occasions
      .is_empty());
  }

  #[test]
  fn since_accepts_the_punctuation_a_human_types() {
    for (raw, want) in [
      ("2024", "2024"),
      ("202406", "202406"),
      ("2024-06-15", "20240615"),
      // A time of day is dropped rather than turned into a prefix no occasion id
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

  /// An occasion of `photos` placed photos, named by its first, with `described`
  /// of its captions written. Returns the occasion id.
  fn occasion(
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
          &format!("Caption number {i} of this occasion."),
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
      .expect("the run is long enough to be an occasion")
  }

  /// An occasion is in one of two states — it has a label, or it has not been named
  /// yet — and the listing shows the first while the naming queue *is* the second.
  /// They have to be read together: an occasion the listing prints with no label and
  /// that the queue also leaves out is an occasion that stays nameless forever, and
  /// nothing else in the library would notice.
  #[test]
  fn a_occasion_is_either_labelled_or_on_the_queue() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
      ..Default::default()
    };
    let b = base();
    let named = occasion(&m, &cfg, b, 3, 3);
    let middle = occasion(&m, &cfg, b + 10 * HOUR, 3, 3);
    let bare = occasion(&m, &cfg, b + 20 * HOUR, 3, 0);

    m.set_name(&named, "Sample wedding").unwrap();

    let list = m.occasions(&page(), 0.5).unwrap();
    assert_eq!(list.occasions.len(), 3);
    let row = |id: &str| {
      list
        .occasions
        .iter()
        .find(|s| s.id == id)
        .expect("on the page")
    };
    assert_eq!(row(&named).name.as_deref(), Some("Sample wedding"));
    assert_eq!(row(&middle).name, None);
    assert_eq!(row(&bare).name, None);

    // The other side of the same line, oldest first: a run killed half-way leaves
    // your history labelled rather than last weekend's photos labelled.
    let queue = m.unnamed(0.5).unwrap();
    assert_eq!(
      queue.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
      vec![middle.as_str(), bare.as_str()],
      "the afternoon that has a label is not on it"
    );
    // And what a queued occasion already knows about itself, so the brief needs no
    // second read: the tally comes off the rows' answers and the count off the
    // rows themselves, exactly as the listing prints them.
    let first = queue.first().expect("the queue is not empty");
    assert_eq!(first.photos, 3);
    assert_eq!(first.name, None);
    assert!(
      !first.categories.is_empty(),
      "the categories ride along with the queue"
    );

    // `--occasion` narrows the listing to one id. An id nothing has is simply no
    // rows, and the totals still describe the library.
    let only = m.occasions(&one(&middle), 0.5).unwrap();
    assert_eq!(only.occasions.len(), 1);
    assert_eq!(only.occasions[0].id, middle);
    assert_eq!(only.occasions_total, 3);
    assert!(m
      .occasions(&one("20010101-000000"), 0.5)
      .unwrap()
      .occasions
      .is_empty());
  }

  /// The count is a fraction, because a bare numerator reads as finished work over
  /// whatever the library happens to hold. 400 of 412 is a library that has been
  /// named; 400 of 4900 is a year of imports nobody has asked about yet, which is
  /// the difference an operator can act on.
  #[test]
  fn counts_count_named_occasions_over_occasions() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
      ..Default::default()
    };
    let b = base();
    let a = occasion(&m, &cfg, b, 3, 0);
    let c = occasion(&m, &cfg, b + 10 * HOUR, 3, 0);
    occasion(&m, &cfg, b + 20 * HOUR, 3, 0);
    assert_eq!(
      (
        m.name_counts().unwrap().named,
        m.name_counts().unwrap().occasions
      ),
      (0, 3),
      "a library nobody has named still has three occasions to name"
    );

    m.set_name(&a, "birthday, indoors").unwrap();
    m.set_name(&c, "beach day").unwrap();
    assert_eq!(
      (
        m.name_counts().unwrap().named,
        m.name_counts().unwrap().occasions
      ),
      (2, 3)
    );
  }

  /// A label is a cache entry keyed by a derived value, so when the grouping stops
  /// making an id the label goes with it — and the afternoon, under whatever id it
  /// has now, goes back on the queue to be named again.
  ///
  /// This is the case the old design kept an orphan row for: an occasion that gains an
  /// earlier photo has a new id, and its label was the one value in this database
  /// nothing could recompute. That is what changed, so the answer flips — and what
  /// this test has to be right about is the *renaming* rather than the deleting. An
  /// afternoon that comes back unnamed is the design working; an afternoon that
  /// comes back missing, or that keeps a name it can no longer be listed under, is
  /// not.
  #[test]
  fn a_occasion_that_moves_its_id_moves_its_label_out_with_it() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
      ..Default::default()
    };
    let b = base();
    let id = occasion(&m, &cfg, b, 3, 0);
    m.set_name(&id, "coffee, before the walk").unwrap();
    assert_eq!(m.name_counts().unwrap().named, 1);

    // An earlier photo turns up an hour ahead of the first one — well inside
    // `gap_hours`, so it is the same stretch of day with a new start, and an occasion
    // id *is* its first photo.
    let (s, t, ns) = shot("/p/earlier.jpg", b - HOUR);
    place(&m, &s, &t, ns, None);
    let r = refresh(&m, &cfg).unwrap();
    assert_eq!(
      r.dropped_labels, 1,
      "the regroup retired one label and counted it, which is the only way the \
       command that ran it can say so on the line it prints"
    );

    let list = m.occasions(&page(), 0.5).unwrap();
    assert_eq!(list.occasions.len(), 1, "one afternoon, not two");
    let now = &list.occasions[0];
    assert_eq!(now.id, t, "the id is the photo that starts it now");
    assert_eq!(now.photos, 4);
    assert_eq!(now.name, None);
    assert_eq!(
      m.name_counts().unwrap().named,
      0,
      "the label at the old id went with it, so nothing counts an occasion no \
       listing can show"
    );
    // Which is exactly what puts the afternoon back in front of the pass: renamed
    // is not the same as lost, and the next run says what it thinks today.
    assert_eq!(
      m.unnamed(0.5)
        .unwrap()
        .iter()
        .map(|s| s.id.as_str())
        .collect::<Vec<_>>(),
      vec![t.as_str()]
    );

    // Regrouping a library that already looks like this retires nothing, so the
    // clause stays off the line on every ordinary run rather than printing a zero
    // that reads like a measurement.
    let again = refresh(&m, &cfg).unwrap();
    assert_eq!(
      (again.changed, again.dropped_labels),
      (0, 0),
      "an idempotent refresh loses nothing"
    );
  }

  /// A refresh can cost a label, and whether it comes back is one config key's
  /// doing, so the sentence the two printers share has to say which of the two
  /// states the library is in. Printing the same clause either way would tell
  /// somebody who just lost a name for good that nothing happened.
  #[test]
  fn a_lost_label_says_so_and_says_who_can_put_it_back() {
    assert_eq!(label_note(0, true), "");
    assert_eq!(label_note(0, false), "");
    assert_eq!(
      label_note(1, true),
      " · 1 occasion lost its label — a run with [occasions].name on re-derives them"
    );
    assert_eq!(
      label_note(3, false),
      " · 3 occasions lost their labels — [occasions].name is off, so nothing re-derives them"
    );
  }

  /// The pass fills gaps and nothing else. Two things can put a label on an occasion
  /// — this pass, and a person with the `UPDATE` the design doc points at — and the
  /// one rule that makes both safe is that an occasion with a label is not on the
  /// queue. So an interrupted sweep resumes by itself, an ordinary run asks about
  /// nothing, and a word you typed outlasts every pass that follows.
  #[test]
  fn naming_a_library_twice_asks_nothing_the_second_time() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
      ..Default::default()
    };
    let b = base();
    let a = occasion(&m, &cfg, b, 3, 3);
    let c = occasion(&m, &cfg, b + 10 * HOUR, 3, 3);

    let first = name(
      &m,
      &FakeWriter::new(|n, _| Ok(format!("afternoon {n}"))),
      0.5,
    )
    .unwrap();
    assert_eq!(
      (first.named, first.failed, first.bare, first.stopped),
      (2, 0, 0, false)
    );
    // Oldest first, so the name a test expects is the one the position earns.
    let row = |id: &str| {
      m.occasions(&one(id), 0.5)
        .unwrap()
        .occasions
        .first()
        .expect("the occasion is listed")
        .name
        .clone()
    };
    assert_eq!(row(&a).as_deref(), Some("afternoon 0"));
    assert_eq!(row(&c).as_deref(), Some("afternoon 1"));
    assert!(
      first.line().contains("names: 2 derived"),
      "{}",
      first.line()
    );
    assert!(!first.is_quiet());

    // A hand prefers other words for the first afternoon.
    m.set_name(&a, "Sample wedding").unwrap();

    // And the next pass has nothing to say to anybody. The writer fails the test
    // from the inside if it is reached: a run that re-derived every name it already
    // had is a run that pays for the same library twice, and one that overwrote a
    // label a person changed has thrown away the only edit the library has.
    let again = name(
      &m,
      &FakeWriter::new(|_, _| {
        unreachable!(
          "an occasion with a label is not asked about again"
        )
      }),
      0.5,
    )
    .unwrap();
    assert!(again.is_quiet());
    assert_eq!(
      (m.name_counts().unwrap().named, m.name_counts().unwrap().occasions),
      (2, 2),
      "two occasions, two labels, nothing added by the pass that asked nothing"
    );
    assert_eq!(row(&a).as_deref(), Some("Sample wedding"));
    assert_eq!(row(&c).as_deref(), Some("afternoon 1"));
  }

  /// The whole pass, driven without a server: which occasion reaches the model, what
  /// its brief is made of, and what an occasion that already has a label is left with.
  #[test]
  fn a_label_is_built_from_the_photos_under_it() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
      ..Default::default()
    };
    let b = base();
    let a = occasion(&m, &cfg, b, 3, 3);
    let c = occasion(&m, &cfg, b + 10 * HOUR, 3, 0);
    m.set_name(&c, "Sample family!").unwrap();

    let writer = FakeWriter::new(|_, prompt| {
      // The brief is the interesting input, so assert on it from in here: the
      // categories, and the captions the occasion actually has.
      let brief = prompt.instruction();
      assert!(brief.contains("occasion 3"), "{brief}");
      assert!(brief.contains("Caption number 0"), "{brief}");
      assert!(brief.contains("the old lighthouse"), "{brief}");
      Ok("birthday party, backyard".to_string())
    });
    let pass = name(&m, &writer, 0.5).unwrap();
    assert_eq!(
      (pass.named, pass.failed, pass.bare, pass.stopped),
      (1, 0, 0, false)
    );
    assert_eq!(
      writer.asked(),
      1,
      "the occasion with a label never reached the model"
    );

    let after = m.occasions(&page(), 0.5).unwrap();
    let row =
      |id: &str| after.occasions.iter().find(|s| s.id == id).unwrap();
    assert_eq!(
      row(&a).name.as_deref(),
      Some("birthday party, backyard")
    );
    assert_eq!(
      row(&c).name.as_deref(),
      Some("Sample family!"),
      "the occasion the pass skipped is exactly as it was left"
    );
  }

  /// An occasion nobody has described is still worth a guess, and the pass has to
  /// say that it made one out of nothing but categories.
  #[test]
  fn a_occasion_with_no_captions_is_counted_as_a_thin_label() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
      ..Default::default()
    };
    let bare = occasion(&m, &cfg, base(), 3, 0);

    let said = Mutex::new(Vec::<String>::new());
    let pass = name(
      &m,
      &FakeWriter::new(|_, prompt| {
        said.lock().unwrap().push(prompt.instruction().into());
        Ok("family, indoors".to_string())
      }),
      0.5,
    )
    .unwrap();
    assert_eq!((pass.named, pass.bare), (1, 1));
    assert_eq!(
      m.occasions(&one(&bare), 0.5)
        .unwrap()
        .occasions
        .first()
        .expect("the occasion is listed")
        .name
        .as_deref(),
      Some("family, indoors"),
      "a thin label is still a label, and still worth having over a timestamp"
    );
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

  /// Eight failures and no successes is a dead endpoint, not eight bad afternoons
  /// — and the naming pass inherits that guard rather than grinding through a
  /// library's worth of occasions one request at a time.
  #[test]
  fn a_naming_pass_gives_up_when_nothing_works() {
    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let cfg = Occasions {
      gap_hours: 4.0,
      min_photos: 3,
      ..Default::default()
    };
    for day in 0..20 {
      occasion(&m, &cfg, base() + day * 30 * HOUR, 3, 0);
    }
    assert_eq!(
      m.unnamed(0.5).unwrap().len(),
      20,
      "a library nobody has named is twenty occasions of work"
    );

    let dead =
      FakeWriter::new(|_, _| Err(anyhow!("connection refused")));
    let pass = name(&m, &dead, 0.5).unwrap();
    assert!(
      pass.stopped,
      "nothing worked, so the pass said so and quit"
    );
    assert_eq!(
      (pass.named, pass.failed),
      (0, 8),
      "eight requests is the bill for discovering the server is not there"
    );
    assert_eq!(
      dead.asked(),
      8,
      "and it stopped asking rather than trying the other twelve"
    );
    assert_eq!(
      m.name_counts().unwrap().named,
      0,
      "a failed pass leaves the library exactly as it was"
    );
    assert_eq!(
      pass.bare, 0,
      "a pass that wrote no labels guessed from categories nothing"
    );

    // The conjunction is what makes the guard safe: one failure among many
    // successes is an occasion the model could not label, and the rest still get
    // their names. And the queue is the same twenty, because a pass that wrote
    // nothing retired nothing.
    let pass = name(
      &m,
      &FakeWriter::new(|n, _| {
        if n == 0 {
          Err(anyhow!("one unreadable row"))
        } else {
          Ok("afternoon, outdoors".to_string())
        }
      }),
      0.5,
    )
    .unwrap();
    assert!(
      !pass.stopped,
      "one failure is a library, not a dead endpoint"
    );
    assert_eq!((pass.named, pass.failed), (19, 1));
    assert_eq!(
      m.name_counts().unwrap().named,
      19,
      "and the next run has one occasion left, not twenty"
    );
  }

  /// What the model says is not a label yet: the wrapping comes off and the first
  /// line wins. An answer that ran on is refused outright — see the note in
  /// `parse_label` about why trimming one was the worse of the two mistakes.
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
    // Over the ceiling: refused, not trimmed. A stored label is kept — having one
    // is what takes an occasion off the naming queue — so a cut like `a birthday
    // party in the…` is a label no later run would ever revisit, while a refusal
    // is exactly what a later run fixes. `read_label` sends it back to the model
    // first, and `label_of` asks twice before it gets here.
    let long =
      "a birthday party in the backyard with about twenty people, \
                including several children and a dog, at sunset";
    let why = read_label(long).unwrap_err();
    assert!(why.contains("too long"), "{why}");
    assert!(
      why.contains("NAME:"),
      "the refusal restates the line being asked for: {why}"
    );
    assert!(
      read_label(
        "NAME: a birthday party in the backyard with twenty people, \
         several children, and a dog"
      )
      .is_err(),
      "the labelled line is not a free pass on length either"
    );
    // One inside the leash, and it stands.
    assert_eq!(
      read_label("a birthday party, backyard, ~20 people").as_deref(),
      Ok("a birthday party, backyard, ~20 people")
    );
    // Nothing usable, so the occasion keeps its NULL and the next run asks again.
    assert_eq!(parse_label(""), None);
    assert_eq!(parse_label("   \n\n  "), None);
    let why = read_label("Sure!\nNAME:").unwrap_err();
    assert!(why.contains("not a label"), "{why}");
    assert!(!why.contains("too long"), "{why}");
  }

  /// A labelled line is the answer, or there is no answer. The fallback to "the
  /// first line" exists for a model that ignored the format, and letting it also
  /// fire when the format was followed and answered nothing would save a preamble
  /// as an afternoon's name — which, because a label is what the queue filters on,
  /// would retire the occasion from every later pass on top of mislabelling it.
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
    // so nothing wrong is stored and the next run asks again — and if that keeps
    // happening to an afternoon you want named after all, the `UPDATE` writes it in
    // one go. Failing is the direction this step errs in.
    assert_eq!(parse_label("NAME: no party, just dinner"), None);
  }

  /// An occasion id typed from memory arrives with the punctuation of a date, and
  /// an exact match has to be tolerant of it — `--since` accepts `2024-06-15`, so
  /// `--occasion 2024-06-15 18:00` is the next thing anyone types.
  #[test]
  fn a_occasion_id_is_spelled_the_way_the_grouper_spells_it() {
    for typed in [
      "20240615-180000",
      "2024-06-15-180000",
      "2024-06-15 18:00:00",
      "20240615T180000",
      "  20240615_180000  ",
    ] {
      assert_eq!(
        occasion_filter(typed),
        "20240615-180000",
        "{typed}"
      );
    }
    // Not a stamp at all: quoted back as typed, so a "no occasion" error shows
    // the operator their own typo rather than a mangling of it.
    assert_eq!(occasion_filter("last tuesday"), "last tuesday");
    // A day with no time is not an occasion id either — it matches nothing, and
    // the error should say so about the string that was typed.
    assert_eq!(occasion_filter("2024-06-15"), "2024-06-15");
  }

  /// The brief is the whole of what the model gets to work with, so it is worth
  /// pinning: the prompt up front, the time spelled out, the categories counted,
  /// an even sweep of the captions, and the landmark claims labelled as guesses.
  #[test]
  fn the_brief_says_when_how_many_and_what_was_seen() {
    let text = OccasionText {
      captions: (0..40).map(|i| format!("caption {i}")).collect(),
      landmarks: vec!["the old lighthouse".into(), "a pier".into()],
    };
    let s = Occasion {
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

  /// An occasion that ran past midnight, spelled the way a person reads a time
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
      ..Default::default()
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
    let id = id_of(&m, "/l/0.jpg").expect("an occasion");

    let text = m.occasion_text(&id).unwrap();
    assert_eq!(text.captions.len(), 3);
    assert_eq!(
      text.landmarks,
      vec!["the old lighthouse", "a pier"],
      "first spelling wins, in the order they appear"
    );
  }

  /// The sample has to cover the afternoon rather than its first ten minutes.
  #[test]
  fn a_spread_covers_the_whole_occasion_and_never_repeats() {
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
