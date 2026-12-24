//! Generate alt text and landmark hints for keepers.
//!
//! See [the caption notes](../docs/internals.md#describe).

use crate::config::Describe;
use crate::manifest::{CaptionCounts, Manifest};
use crate::model::{ask, Prompt, Writer};
use crate::progress::clock;
use crate::provenance;
use anyhow::{bail, Context, Result};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Caption prompt, kept in code so runs use the same wording.
pub const PROMPT: &str = concat!(
  "Describe this photo for someone who cannot see it, in one or two sentences \
   and 15 to 25 words: what is in the frame, not what it means.\n",
  "Name people as \"a woman\", \"a boy\", \"two people\". Never guess a name, a \
   brand, or how anyone is related to anyone else, because you have no way of \
   knowing any of it.\n",
  "Reply with exactly two lines and no other text:\n",
  "ALT: <the description>\n",
  "LANDMARK: <one recognisable landmark in the frame, or none>",
);

/// Format reminder used when a reply is rejected.
const SHAPE: &str = concat!(
  "Reply with exactly two lines and no other text:\n",
  "ALT: <one or two sentences, 15 to 25 words>\n",
  "LANDMARK: <one recognisable landmark in the frame, or none>",
);

/// Explain an overlong caption and request the expected shape.
fn too_long() -> String {
  refused("Your caption is too long.")
}

/// Sent back to a model that answered in prose, or not at all.
fn not_a_caption() -> String {
  refused("That is not a caption.")
}

/// Add the expected response shape to a refusal.
fn refused(why: &str) -> String {
  format!("{why}\n{SHAPE}")
}

/// Maximum alt-text length; overlong replies are retried.
const MAX_ALT_WORDS: usize = 40;

/// Maximum landmark claim length; longer claims are discarded.
const MAX_LANDMARK_WORDS: usize = 6;

/// One generated caption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caption {
  pub alt: String,
  /// Recognisable place, if the model supplied one.
  pub landmark: Option<String>,
}

/// Parse a caption, rejecting invalid shape or excessive alt-text length.
fn read(reply: &str) -> Result<Caption, String> {
  let shot = parse(reply).ok_or_else(not_a_caption)?;
  if shot.alt.split_whitespace().count() > MAX_ALT_WORDS {
    return Err(too_long());
  }
  Ok(shot)
}

/// Generate a caption for one JPEG.
pub fn caption(writer: &dyn Writer, jpeg: &[u8]) -> Result<Caption> {
  ask(writer, "description", &Prompt::image(PROMPT, jpeg)?, read)
}

/// Parse a prompt label, tolerating common Markdown formatting.
fn field(line: &str) -> Option<(Field, &str)> {
  let head = line.trim_start_matches([
    ' ', '\t', '*', '#', '>', '`', '"', '\'', '-', '\u{2022}',
  ]);
  let at = head.find(':')?;
  // A long label is prose, not a field.
  if at > 16 {
    return None;
  }
  match head[..at].trim().to_ascii_lowercase().as_str() {
    "alt" | "alt text" | "description" => {
      Some((Field::Alt, &head[at + 1..]))
    }
    "landmark" | "landmarks" | "place" => {
      Some((Field::Landmark, &head[at + 1..]))
    }
    _ => None,
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
  Alt,
  Landmark,
}

/// Extract alt text and an optional landmark from a reply.
fn parse(reply: &str) -> Option<Caption> {
  let mut alt: Vec<&str> = Vec::new();
  let mut landmark: Option<&str> = None;
  let mut unlabelled: Vec<&str> = Vec::new();
  let mut saw_alt = false;
  for line in reply.lines() {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    match field(line) {
      Some((Field::Alt, rest)) => {
        saw_alt = true;
        alt.push(rest);
      }
      // Keep the first landmark claim.
      Some((Field::Landmark, rest)) if landmark.is_none() => {
        landmark = Some(rest)
      }
      Some(_) => {}
      None => {
        // Continue alt text within its section; otherwise collect prose.
        if saw_alt && landmark.is_none() {
          alt.push(line);
        } else {
          unlabelled.push(line);
        }
      }
    }
  }
  if alt.is_empty() {
    alt = unlabelled;
  }
  let alt = clean(&alt.join(" "))?;
  let landmark = landmark
    .and_then(clean)
    // Discard sentence-length place claims.
    .filter(|claim| {
      claim.split_whitespace().count() <= MAX_LANDMARK_WORDS
    })
    // Treat all decline spellings as no landmark.
    .filter(|claim| !no_claim(claim));
  Caption { alt, landmark }.separated()
}

impl Caption {
  /// Separate a landmark embedded in the alt text.
  fn separated(self) -> Option<Self> {
    if self.landmark.is_some() {
      return Some(self);
    }
    // The ASCII label offset is valid in the original string.
    let lower = self.alt.to_ascii_lowercase();
    let Some(at) = lower.find("landmark:") else {
      return Some(self);
    };
    // A label without description is not a caption.
    let head = clean(&self.alt[..at])?;
    let claim = clean(&self.alt[at + "landmark:".len()..])
      .filter(|claim| !no_claim(claim));
    Some(Caption {
      alt: head,
      landmark: claim,
    })
  }
}

/// Normalize whitespace and remove common chat formatting.
pub(crate) fn clean(text: &str) -> Option<String> {
  let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
  // Remove bold markers so screen readers do not announce them.
  let one = one.replace("**", "");
  // Trim nested wrapping in one pass.
  let bare = one.trim_matches(|c: char| {
    c.is_whitespace()
      || matches!(
        c,
        '*'
          | '`'
          | '"'
          | '\''
          | '\u{201c}'
          | '\u{201d}'
          | '\u{2018}'
          | '\u{2019}'
      )
  });
  (!bare.is_empty()).then(|| bare.to_string())
}

/// Whether text is a decline rather than a place name.
pub(crate) fn no_claim(text: &str) -> bool {
  let lower = text.to_ascii_lowercase();
  let bare = lower
    .trim_matches(|c: char| {
      !(c.is_alphanumeric() || c == ' ' || c == '/')
    })
    .trim();
  let first = bare.split([' ', '/']).next().unwrap_or("");
  matches!(
    first,
    "" | "n"
      | "na"
      | "nil"
      | "no"
      | "none"
      | "not"
      | "nothing"
      | "unknown"
  )
}

/// Results of one caption pass.
#[derive(Debug)]
pub struct Pass {
  /// Captions written this run.
  pub described: usize,
  /// Files whose contents already matched.
  pub unchanged: usize,
  /// Failed generations; their rows remain retryable.
  pub failed: usize,
  /// Photos that left the library during generation.
  pub abandoned: usize,
  /// Current library counts.
  pub counts: CaptionCounts,
}

impl Pass {
  /// Format caption progress and failure counts.
  pub fn line(&self) -> String {
    let mut parts = vec![
      format!("captions: {} written", self.described),
      format!(
        "{} of {} keepers have alt text",
        self.counts.described, self.counts.keepers
      ),
    ];
    if self.unchanged > 0 {
      parts.push(format!("{} files already said it", self.unchanged));
    }
    if self.counts.landmarks > 0 {
      parts
        .push(format!("{} claim a landmark", self.counts.landmarks));
    }
    if self.failed > 0 {
      parts.push(format!("{} failed, retried next run", self.failed));
    }
    if self.abandoned > 0 {
      parts.push(format!(
        "{} left the library mid-pass",
        self.abandoned
      ));
    }
    parts.join(" · ")
  }
}

/// Stop a caption pass after eight failures with no successes.
pub(crate) const ABORT_AFTER: usize = 8;

/// Whether the writing endpoint has failed without a success.
pub(crate) fn give_up(succeeded: usize, failed: usize) -> bool {
  succeeded == 0 && failed >= ABORT_AFTER
}

/// Outcome for one caption target.
enum Outcome {
  /// A caption reached a row.
  Described,
  /// The photo left the library during generation.
  Abandoned,
  /// No caption; the next run can retry.
  Failed,
}

/// Results from a drained caption pool.
#[derive(Debug)]
struct Drained {
  described: usize,
  failed: usize,
  abandoned: usize,
}

/// Format one pool progress line.
fn progress_line(
  n: usize,
  total: usize,
  described: usize,
  failed: usize,
  spent: Duration,
) -> String {
  format!(
    "[{n}/{total}] described={described} failed={failed} {}",
    clock(spent, n, total)
  )
}

/// Run caption work across a worker pool.
fn drain<T, Work>(
  targets: Vec<T>,
  workers: usize,
  work: Work,
) -> Result<Drained>
where
  T: Send,
  Work: Fn(&T) -> Outcome + Sync,
{
  let total = targets.len();
  // Track progress for this pool's own progress lines.
  let started = Instant::now();
  let described = AtomicUsize::new(0);
  let failed = AtomicUsize::new(0);
  let abandoned = AtomicUsize::new(0);
  let done = AtomicUsize::new(0);
  // Stop taking new work after repeated endpoint failures.
  let stop = AtomicBool::new(false);
  // Scoped workers share the queue and counters; take targets oldest first.
  let queue = Mutex::new(VecDeque::from(targets));
  std::thread::scope(|scope| {
    let mut handles = Vec::new();
    for _ in 0..workers {
      handles.push(scope.spawn(|| loop {
        if stop.load(Ordering::Relaxed) {
          break;
        }
        let next =
          queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(item) = next else { break };
        match work(&item) {
          Outcome::Described => {
            described.fetch_add(1, Ordering::Relaxed);
          }
          Outcome::Abandoned => {
            abandoned.fetch_add(1, Ordering::Relaxed);
          }
          Outcome::Failed => {
            failed.fetch_add(1, Ordering::Relaxed);
          }
        }
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        let stopping = give_up(
          described.load(Ordering::Relaxed),
          failed.load(Ordering::Relaxed),
        );
        // Report a stop immediately.
        if stopping || n.is_multiple_of(25) || n == total {
          println!(
            "{}",
            progress_line(
              n,
              total,
              described.load(Ordering::Relaxed),
              failed.load(Ordering::Relaxed),
              started.elapsed(),
            )
          );
        }
        if stopping {
          stop.store(true, Ordering::Relaxed);
          break;
        }
      }));
    }
    for h in handles {
      if h.join().is_err() {
        bail!("a caption worker thread panicked");
      }
    }
    Ok(Drained {
      described: described.load(Ordering::Relaxed),
      failed: failed.load(Ordering::Relaxed),
      abandoned: abandoned.load(Ordering::Relaxed),
    })
  })
}

/// Describe keepers that need captions.
pub fn run(
  manifest: &Manifest,
  writer: &dyn Writer,
  cfg: &Describe,
  all: bool,
) -> Result<Pass> {
  let targets = manifest.caption_targets(all)?;
  let counts = manifest.caption_counts()?;
  if targets.is_empty() {
    return Ok(Pass {
      described: 0,
      unchanged: 0,
      failed: 0,
      abandoned: 0,
      counts,
    });
  }

  // Keep per-photo failures local to the pass.
  let workers = cfg.workers.min(targets.len());
  // Count unchanged files separately from queue outcomes.
  let unchanged = AtomicUsize::new(0);
  let drained = drain(targets, workers, |target| {
    match describe_one(writer, &target.out_path) {
      Ok(out) => {
        let rewrote = out.bytes.is_some();
        note_packet(&target.out_path, &out.rest);
        // Keep the recorded output size in sync.
        if let Some(bytes) = out.bytes {
          if let Err(error) =
            manifest.set_out_bytes(&target.src_path, bytes)
          {
            eprintln!(
              "could not record the new size of {}: {error:#}",
              target.out_path
            );
          }
        }
        match manifest.set_caption(
          &target.src_path,
          &out.shot.alt,
          out.shot.landmark.as_deref(),
        ) {
          Ok(true) => {
            if !rewrote {
              unchanged.fetch_add(1, Ordering::Relaxed);
            }
            Outcome::Described
          }
          // The photo left during generation.
          Ok(false) => Outcome::Abandoned,
          Err(e) => {
            eprintln!(
              "could not store the caption for {}: {e:#}",
              target.src_path
            );
            Outcome::Failed
          }
        }
      }
      Err(error) => {
        eprintln!(
          "could not describe {}: {error:#}",
          target.out_path
        );
        Outcome::Failed
      }
    }
  })?;

  // Recheck after in-flight requests finish.
  if give_up(drained.described, drained.failed) {
    // Name the model settings to check.
    let url = cfg.url.as_deref().unwrap_or("(unset)");
    bail!(
      "nothing could be described: {} keepers failed and none \
       succeeded. Check [describe].url ({url}) — it has to be a \
       vision-language model that can write, not the [model].url that only \
       decides — and [describe].name, which has to be a name that server \
       will answer to. Each reason is printed above; the library is \
       unchanged and the pass resumes from here.",
      drained.failed
    );
  }

  let counts = manifest.caption_counts()?;
  Ok(Pass {
    described: drained.described,
    unchanged: unchanged.load(Ordering::Relaxed),
    failed: drained.failed,
    abandoned: drained.abandoned,
    counts,
  })
}

/// Generate a caption and merge it into an existing JPEG packet.
fn describe_one(
  writer: &dyn Writer,
  out_path: &str,
) -> Result<Described> {
  let path = Path::new(out_path);
  let jpeg = std::fs::read(path)
    .with_context(|| format!("reading {}", path.display()))?;
  let shot = caption(writer, &jpeg)?;
  let alt = shot.alt.clone();
  let (stamped, rest) =
    provenance::restamp(&jpeg, |prov| prov.alt = Some(alt))
      .context("merging the caption into the packet already there")?;
  let bytes = if stamped != jpeg {
    provenance::write_stamped(path, &stamped)?;
    Some(stamped.len() as i64)
  } else {
    None
  };
  Ok(Described { shot, bytes, rest })
}

/// Result of describing one keeper.
struct Described {
  shot: Caption,
  /// New file size, or `None` when the JPEG was unchanged.
  bytes: Option<i64>,
  rest: provenance::Restamped,
}

/// Report packet merge problems for one keeper.
fn note_packet(out_path: &str, rest: &provenance::Restamped) {
  if !rest.merged {
    eprintln!(
      "no provenance in {out_path}: wrote a packet holding only the \
       caption, which a re-encode from the source fills in"
    );
  }
  if !rest.dropped.is_empty() {
    eprintln!(
      "the caption for {out_path} left out {}",
      provenance::omitted(&rest.dropped)
    );
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::decide::Decision;
  use crate::manifest::{Record, Status};
  use crate::model::Http;
  use exif::{In, Reader, Tag, Value as ExifValue};
  use std::io::{Cursor, ErrorKind};
  use std::net::{TcpListener, TcpStream};
  use std::time::Duration;

  /// Check the prompt's safety and response-format requirements.
  #[test]
  fn the_prompt_refuses_guessing_and_asks_for_two_lines() {
    for want in [
      "15 to 25 words",
      "Never guess a name",
      "brand",
      "related",
      "ALT:",
      "LANDMARK:",
      "none",
    ] {
      assert!(
        PROMPT.contains(want),
        "the prompt has to say {want:?}: {PROMPT}"
      );
    }
    // Require visible content rather than interpretation.
    assert!(PROMPT.contains("what is in the frame"));
  }

  /// Parse the expected two-line response.
  #[test]
  fn two_labelled_lines_are_the_easy_case() {
    let shot = parse(
      "ALT: Two people lean on a railing with grey water behind them.\n\
       LANDMARK: Golden Gate Bridge",
    )
    .unwrap();
    assert_eq!(
      shot.alt,
      "Two people lean on a railing with grey water behind them."
    );
    assert_eq!(shot.landmark.as_deref(), Some("Golden Gate Bridge"));
  }

  /// Accept Markdown around response labels.
  #[test]
  fn markdown_around_the_labels_is_not_part_of_the_answer() {
    let shot = parse(
      "**ALT:** \"**A woman** holds a cake with three candles.\"\n\
       - landmark: `Eiffel Tower`",
    )
    .unwrap();
    assert_eq!(
      shot.alt, "A woman holds a cake with three candles.",
      "no quotes, no bold"
    );
    assert_eq!(shot.landmark.as_deref(), Some("Eiffel Tower"));
  }

  /// Treat decline spellings as no landmark.
  #[test]
  fn every_way_of_declining_a_landmark_is_no_landmark() {
    for declined in [
      "none",
      "None.",
      "none visible",
      "No landmark visible.",
      "not recognisable",
      "N/A",
      "-",
      "",
    ] {
      let shot = parse(&format!(
        "ALT: A table with two plates on it.\nLANDMARK: {declined}"
      ))
      .unwrap_or_else(|| panic!("no caption for {declined:?}"));
      assert_eq!(shot.alt, "A table with two plates on it.");
      assert_eq!(
        shot.landmark, None,
        "{declined:?} claims nothing, so nothing is stored"
      );
    }
  }

  /// Do not infer a landmark from unlabelled prose.
  #[test]
  fn an_unlabelled_reply_is_a_caption_and_never_a_claim() {
    let shot = parse(
      "A woman and a child build a sandcastle at dusk. \
       The sky is orange and the tide is out.",
    )
    .unwrap();
    assert_eq!(
      shot.alt,
      "A woman and a child build a sandcastle at dusk. \
       The sky is orange and the tide is out."
    );
    assert_eq!(
      shot.landmark, None,
      "one line of prose cannot be read as a place name"
    );
  }

  /// Keep unlabelled lines in the caption, not as a landmark.
  #[test]
  fn an_unlabelled_second_line_stays_part_of_the_prose() {
    let shot = parse(
      "Two people stand on a boardwalk.\n\
       Their shadows run long across the planks.",
    )
    .unwrap();
    assert_eq!(shot.landmark, None);
    assert_eq!(
      shot.alt,
      "Two people stand on a boardwalk. Their shadows run long across the planks."
    );
  }

  /// Join wrapped caption lines.
  #[test]
  fn a_caption_that_wraps_is_still_one_caption() {
    let shot = parse(
      "ALT: A kitchen table covered in flour and dough,\n\
       with a rolling pin resting on a floured cloth.\n\
       LANDMARK: none",
    )
    .unwrap();
    assert_eq!(
      shot.alt,
      "A kitchen table covered in flour and dough, with a rolling pin \
       resting on a floured cloth."
    );
    assert_eq!(shot.landmark, None);
  }

  /// A paragraph is not alt text: a screen reader reads it aloud, and the prompt
  /// asked for one or two sentences. The request's own ceiling cannot enforce
  /// that — it is a fuse for a runaway, not a budget for an answer
  /// ([`crate::config::Describe::max_tokens`]), and a 60-word reply sits well
  /// inside it — so the parser is what enforces it, and it refuses rather than
  /// truncates, which sends the answer back to the model instead of storing half
  /// of one.
  #[test]
  fn a_caption_that_runs_on_is_refused_rather_than_stored() {
    let rambling =
      format!("ALT: {}\nLANDMARK: none", "a woman ".repeat(60));
    let why = read(&rambling).unwrap_err();
    assert!(why.contains("too long"), "{why}");
    assert!(
      why.contains("ALT:"),
      "a refusal that only complains leaves the format broken: {why}"
    );
    // Twice the ask and still inside the leash: 40 words is where "the model
    // went on" stops being a quibble, and a 26-word caption is nobody's problem.
    let long_but_usable = format!(
      "ALT: {}\nLANDMARK: none",
      "word ".repeat(MAX_ALT_WORDS)
    );
    assert!(read(&long_but_usable).is_ok());
    // And a reply with nothing in it is refused with a different sentence, so
    // the model is told which of its two mistakes it made.
    let why = read("").unwrap_err();
    assert!(why.contains("not a caption"), "{why}");
    assert!(!why.contains("too long"), "{why}");
  }

  /// A landmark that runs to a sentence is the model talking *about* a place
  /// rather than naming one. The caption beside it is still worth having, so this
  /// drops the claim rather than refusing the reply.
  #[test]
  fn a_landmark_claim_that_runs_on_is_dropped_and_the_caption_kept() {
    let shot = parse(
      "ALT: Two people lean on a railing at dusk.\n\
       LANDMARK: this appears to be the Golden Gate Bridge, which is in \
       San Francisco and is very famous",
    )
    .unwrap();
    assert_eq!(shot.landmark, None);
    assert_eq!(shot.alt, "Two people lean on a railing at dusk.");
  }

  /// A colon in a sentence is not a label, or every caption would be truncated
  /// at its first colon.
  #[test]
  fn a_colon_inside_a_sentence_is_not_a_label() {
    let shot = parse(
      "A view from the pier: two gulls, a harbour, and low evening light.",
    )
    .unwrap();
    assert_eq!(
      shot.alt,
      "A view from the pier: two gulls, a harbour, and low evening light."
    );
    assert_eq!(shot.landmark, None);
  }

  /// `Notre Dame` begins with the letters of a decline. Dropping it would be a
  /// worse error than storing a `none` nobody meant: the landmark is a hint a
  /// human reads, and this one is right.
  #[test]
  fn a_place_whose_name_starts_like_a_decline_is_still_a_place() {
    for claimed in ["Notre Dame Cathedral", "Nonsuch Palace gardens"]
    {
      let shot = parse(&format!(
        "ALT: A crowd photographs a stone facade.\nLANDMARK: {claimed}"
      ))
      .unwrap();
      assert_eq!(shot.landmark.as_deref(), Some(claimed));
    }
  }

  /// A model that answers the same field twice keeps its first answer rather
  /// than blending two attempts into a sentence neither of them said.
  #[test]
  fn a_repeated_label_keeps_the_first_answer() {
    let shot = parse(
      "ALT: A boy rides a bicycle down a gravel drive.\n\
       LANDMARK: none\n\
       LANDMARK: the church tower",
    )
    .unwrap();
    assert_eq!(
      shot.alt,
      "A boy rides a bicycle down a gravel drive."
    );
    assert_eq!(shot.landmark, None);
  }

  /// A reply with nothing in it is a failure, and a failure leaves the photo's
  /// NULL alone so the next run tries again.
  #[test]
  fn nothing_at_all_is_no_caption() {
    assert_eq!(parse(""), None);
    assert_eq!(parse("   \n  \n"), None);
    assert_eq!(parse("\"\""), None);
    // `ALT:` with nothing after it is not a description of anything.
    assert_eq!(parse("ALT:\nLANDMARK: none"), None);
  }

  /// A model that ignored the two-line instruction still separated the two
  /// answers with the label, and the label cannot be left in a sentence a screen
  /// reader reads out.
  #[test]
  fn a_claim_left_on_the_same_line_as_the_caption_is_split_out() {
    let shot = parse(
      "ALT: A stone tower leans over a square. \
       LANDMARK: Leaning Tower of Pisa",
    )
    .unwrap();
    assert_eq!(shot.alt, "A stone tower leans over a square.");
    assert_eq!(
      shot.landmark.as_deref(),
      Some("Leaning Tower of Pisa")
    );
    // `none` on the same line is still no claim, and still no words left behind
    // in the alt text.
    let shot =
      parse("ALT: A stone tower leans over a square. landmark: none")
        .unwrap();
    assert_eq!(shot.alt, "A stone tower leans over a square.");
    assert_eq!(shot.landmark, None);
    // A reply that is only a label is a claim with no description: a failure, so
    // the photo keeps its NULL rather than storing half an answer.
    assert_eq!(parse("ALT: LANDMARK: none"), None);
    // An ordinary reply never reaches the split.
    let shot =
      parse("ALT: A stone tower leans over a square.").unwrap();
    assert_eq!(shot.alt, "A stone tower leans over a square.");
    assert_eq!(shot.landmark, None);
  }

  /// The line the operator reads to decide whether to let the pass run
  /// overnight, so the denominator is part of the contract.
  #[test]
  fn the_pass_reports_where_the_library_stands() {
    let pass =
      |described, unchanged, failed, abandoned, counts| Pass {
        described,
        unchanged,
        failed,
        abandoned,
        counts,
      };
    let line = pass(
      1204,
      0,
      0,
      0,
      CaptionCounts {
        keepers: 33480,
        described: 4120,
        landmarks: 61,
      },
    )
    .line();
    assert!(line.contains("1204 written"), "{line}");
    assert!(line.contains("4120 of 33480"), "{line}");
    assert!(line.contains("61 claim a landmark"), "{line}");
    assert!(
      !line.contains("failed"),
      "a quiet run does not grow a zero: {line}"
    );
    assert!(
      !line.contains("already said it"),
      "nor of the files it did not touch: {line}"
    );
    // A failure is provisional — the photo is retried — but never invisible.
    let line = pass(
      0,
      0,
      3,
      2,
      CaptionCounts {
        keepers: 12,
        described: 9,
        landmarks: 0,
      },
    )
    .line();
    assert!(line.contains("3 failed"), "{line}");
    assert!(line.contains("2 left the library"), "{line}");
    assert!(
      !line.contains("claim a landmark"),
      "no claim, no clause: {line}"
    );
  }

  /// A pass that queued every keeper — the prompt moved — and got the same
  /// sentence back: every generation paid for, not one JPEG rewritten, and the
  /// line says so rather than printing a number of writes that never happened.
  #[test]
  fn a_pass_that_changed_its_own_mind_says_so() {
    let line = Pass {
      described: 3402,
      unchanged: 3402,
      failed: 0,
      abandoned: 0,
      counts: CaptionCounts {
        keepers: 3402,
        described: 3402,
        landmarks: 0,
      },
    }
    .line();
    assert!(line.contains("3402 files already said it"), "{line}");
  }

  /// The pool's counts, and the clock and forecast every other pass uses. The last
  /// line of a queue has no rest to forecast, and that is the one shape change it
  /// makes.
  #[test]
  fn a_progress_line_counts_and_clocks() {
    assert_eq!(
      progress_line(25, 33274, 25, 0, Duration::from_secs(64)),
      "[25/33274] described=25 failed=0 (1m04s · 2.6s each · ~23h38m left)"
    );
    assert_eq!(
      progress_line(
        33274,
        33274,
        33000,
        274,
        Duration::from_secs(64)
      ),
      "[33274/33274] described=33000 failed=274 (1m04s)"
    );
  }

  /// The stop is keyed on *nothing having succeeded* on purpose: eight bad
  /// photos out of a thousand is a library with a few unreadable JPEGs, not a
  /// dead endpoint, and bailing there would cost the other nine hundred.
  #[test]
  fn the_pass_gives_up_only_when_nothing_has_worked() {
    assert!(
      !give_up(0, ABORT_AFTER - 1),
      "one short of the threshold"
    );
    assert!(give_up(0, ABORT_AFTER));
    assert!(
      !give_up(1, ABORT_AFTER),
      "one success means it is working"
    );
  }

  /// Drive the pool with a task that never succeeds: it has to stop after about
  /// `ABORT_AFTER` items rather than after the whole queue.
  ///
  /// This is the assertion the fake-HTTP test below was written to make and
  /// cannot make on a host that refuses `bind` — and a skipped test reports
  /// green, which is the worst kind. The stopping rule is a state machine, so it
  /// is driven here as one, and the skip below then costs nothing at all.
  #[test]
  fn a_queue_of_failures_stops_itself() {
    let taken = AtomicUsize::new(0);
    let workers = 4;
    let drained =
      drain((0..1000).collect::<Vec<usize>>(), workers, |_| {
        taken.fetch_add(1, Ordering::Relaxed);
        Outcome::Failed
      })
      .unwrap();
    assert_eq!(drained.described, 0);
    assert_eq!(drained.abandoned, 0);
    assert!(
      drained.failed >= ABORT_AFTER,
      "stopped before the rule could even apply: {}",
      drained.failed
    );
    // The stop is checked before the next item is taken, so the only overshoot
    // is the one request per worker already in flight when it went up. Anything
    // looser means the flag is not reaching the other workers.
    assert!(
      drained.failed <= ABORT_AFTER + workers,
      "stopped late: {} of 1000 worked through",
      drained.failed
    );
    assert_eq!(taken.load(Ordering::Relaxed), drained.failed);
  }

  /// The other half, and the half that would quietly cost someone their library:
  /// once something is working, the queue gets finished. Eight bad photos out of
  /// two hundred are not a dead endpoint.
  #[test]
  fn a_run_that_works_finishes_the_queue() {
    let drained = drain((0..200).collect::<Vec<usize>>(), 1, |i| {
      if i % 4 == 0 {
        Outcome::Failed
      } else {
        Outcome::Described
      }
    })
    .unwrap();
    assert_eq!(drained.described, 150);
    assert_eq!(
      drained.failed, 50,
      "a quarter of them fail and not one stops the run"
    );
  }

  /// The direction, at the end that matters. `caption_targets` can promise oldest
  /// first and the pool can still take them in reverse — that is the bug this
  /// pins, because `alt` is the resume marker, so the order decides which half of
  /// a library has alt text when a run is stopped. `Vec::pop` would have reversed
  /// it while the comment above it said otherwise.
  #[test]
  fn the_pool_works_through_the_queue_in_order() {
    let seen = Mutex::new(Vec::new());
    drain((0..64).collect::<Vec<usize>>(), 1, |i| {
      seen.lock().unwrap().push(*i);
      Outcome::Described
    })
    .unwrap();
    assert_eq!(*seen.lock().unwrap(), (0..64).collect::<Vec<_>>());
  }

  /// Three outcomes, three counters, added in exactly one place: a caption
  /// written to a row that has gone away is neither a success nor a failure, and
  /// calling it either would make the line the operator reads wrong.
  #[test]
  fn each_outcome_is_counted_as_itself() {
    let drained =
      drain((0..9).collect::<Vec<usize>>(), 1, |i| match i % 3 {
        0 => Outcome::Described,
        1 => Outcome::Abandoned,
        _ => Outcome::Failed,
      })
      .unwrap();
    assert_eq!(
      (drained.described, drained.abandoned, drained.failed),
      (3, 3, 3)
    );
  }

  /// The declared body size, from the headers, or 0 if there is none to read.
  fn content_length(head: &str) -> usize {
    head
      .lines()
      .find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name
          .trim()
          .eq_ignore_ascii_case("content-length")
          .then(|| value.trim().parse::<usize>().ok())?
      })
      .unwrap_or(0)
  }

  /// Read the request, then answer 400 with the sentence a server gives when it
  /// does not recognise the `model` in it.
  fn refuse(stream: TcpStream) {
    read_request(stream.try_clone().unwrap());
    reply(
      stream,
      "400 Bad Request",
      r#"{"error":{"message":"model not found"}}"#,
    );
  }

  /// Answer 200 with one caption. Nothing else about the reply matters to `parse`,
  /// which is why it is a bare sentence with no `alt:` label on it.
  fn answer_caption(stream: TcpStream, caption: &str) {
    read_request(stream.try_clone().unwrap());
    let body = format!(
      r#"{{"choices":[{{"message":{{"content":"{caption}"}}}}]}}"#
    );
    reply(stream, "200 OK", &body);
  }

  /// Send one JSON reply and hang up, which is what makes the client see a status
  /// the server chose rather than a transport error.
  fn reply(mut stream: TcpStream, status: &str, body: &str) {
    use std::io::Write;
    let _ = stream.write_all(
      format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      )
      .as_bytes(),
    );
    let _ = stream.flush();
  }

  /// Read a request to the end before anything is answered: closing early turns a
  /// considered reply into a transport error, and the point of these tests is the
  /// pass reacting to a status the server chose. Chunked bodies are handled too
  /// rather than assumed away, because the shape of what ureq sends is not this
  /// file's business.
  fn read_request(mut stream: TcpStream) {
    use std::io::Read;
    // The listener is non-blocking so its poll loop can exit; an accepted
    // socket inheriting that would make the reads below fail early instead of
    // waiting for the rest of the request.
    let _ = stream.set_nonblocking(false);
    // A read that never completes would wedge the suite behind the scoped join,
    // and a socket across a test boundary has no business being trusted to
    // finish. A timeout just answers the request anyway.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut got = vec![0u8; 128 * 1024];
    let mut len = 0;
    loop {
      match stream.read(&mut got[len..]) {
        Ok(0) => break,
        Ok(n) => {
          len += n;
          let text = String::from_utf8_lossy(&got[..len]);
          let Some(at) = text.find("\r\n\r\n") else {
            continue;
          };
          let complete = if text[..at]
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
          {
            text.ends_with("0\r\n\r\n")
          } else {
            len >= at + 4 + content_length(&text[..at])
          };
          if complete {
            break;
          }
        }
        Err(_) => break,
      }
    }
  }

  /// The expensive failure this step can have is every keeper failing: a
  /// `[describe].url` that points at the deciding model, or a `model` name a
  /// server routing on the field answers 404 to. At 30000 keepers that is days
  /// of inference for nothing, and each failure leaves `alt` NULL so the next
  /// run queues the lot again.
  ///
  /// This is the end to end version of guarding against it, for a host that lets
  /// a test listen: the real `run`, with a real agent, a real request and a real
  /// socket, against a server that answers 400 to everything.
  ///
  /// Everything it proves about *stopping* is also proven by
  /// `a_queue_of_failures_stops_itself`, which needs no port and so runs
  /// everywhere. What this adds is the wiring around it: that the request leaves
  /// the process, that a status is read as a status, and that a stopped pass
  /// leaves every `alt` NULL. It skips where `bind` is refused, and prints that
  /// it did.
  #[test]
  fn a_server_that_refuses_everything_stops_the_pass() {
    // Bound before anything is written, so a host that will not let a test listen
    // leaves nothing behind. A sandbox that forbids `bind` answers EACCES here,
    // and a unix socket would want the same syscall, so there is no flavour of
    // this test that gets to stand up a server on such a host. The skip is
    // printed rather than silent, because a green no-op is how a test starts
    // lying about the thing it was written for.
    let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
      eprintln!(
        "skipped: this host will not let a test bind a local port, so the \
         pool cannot be driven against a server"
      );
      return;
    };
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    let m = Manifest::open(Path::new(":memory:")).unwrap();
    let dir = std::env::temp_dir().join(format!(
      "pc-describe-abort-{}-{}",
      std::process::id(),
      crate::naming::now_secs()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    const TARGETS: usize = 24;
    for i in 0..TARGETS {
      // Real files: `describe_one` reads the JPEG before it asks the server, so
      // a missing one would fail for a reason this test is not about.
      std::fs::write(
        dir.join(format!("{i}.jpg")),
        b"\xff\xd8\xff\xd9",
      )
      .unwrap();
      m.upsert(&Record {
        src_path: format!("/s/{i}.jpg"),
        status: Status::Placed,
        decision: Some(Decision::Keep.as_str().into()),
        out_path: Some(
          dir.join(format!("{i}.jpg")).to_string_lossy().into_owned(),
        ),
        ..Default::default()
      })
      .unwrap();
    }

    let served = AtomicUsize::new(0);
    let finish = AtomicBool::new(false);

    let err = std::thread::scope(|scope| {
      scope.spawn(|| loop {
        match listener.accept() {
          Ok((stream, _)) => {
            served.fetch_add(1, Ordering::Relaxed);
            refuse(stream);
          }
          Err(e) if e.kind() == ErrorKind::WouldBlock => {
            std::thread::sleep(Duration::from_millis(1));
          }
          Err(_) => break,
        }
        if finish.load(Ordering::Relaxed) {
          break;
        }
      });
      let cfg = Describe {
        url: Some(url),
        workers: 2,
        ..Default::default()
      };
      let err = run(
        &m,
        // Built the way a run builds one, so the fixture is testing the client
        // that ships rather than a constructor nothing calls.
        &Http::wanted(&cfg, &["[describe].enabled"])
          .unwrap()
          .expect("the fixture sets [describe].url"),
        &cfg,
        false,
      )
      .unwrap_err()
      .to_string();
      finish.store(true, Ordering::Relaxed);
      err
    });

    assert!(err.contains("[describe].url"), "{err}");
    assert!(err.contains("none succeeded"), "{err}");
    let asked = served.load(Ordering::Relaxed);
    assert!(
      asked < TARGETS,
      "the pool stopped rather than working through the queue: {asked} of \
       {TARGETS} keepers were sent"
    );
    // Nothing was written, so the next run starts from here rather than having
    // to be told to try again.
    assert_eq!(m.caption_counts().unwrap().described, 0);
    assert_eq!(m.caption_targets(false).unwrap().len(), TARGETS);
    std::fs::remove_dir_all(&dir).unwrap();
  }

  /// The reason the captioner reads `out_path` in the first place: the caption is
  /// meant to end up *in* the JPEG, merged with whatever the file already claimed,
  /// and written there *before* the column that says the photo was described — so a
  /// run killed in between costs one re-paid generation rather than a caption nobody
  /// knows was lost.
  ///
  /// The real `run`, on a real socket, because what is under test is the order of
  /// two writes through a worker and not a codec. It skips where `bind` is refused,
  /// and prints that it did.
  #[test]
  fn a_caption_lands_in_the_jpeg_and_keeps_what_it_already_said() {
    let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
      eprintln!(
        "skipped: this host will not let a test bind a local port, so the \
         caption pass cannot be driven against a server"
      );
      return;
    };
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    const CAPTION: &str = "Two people lean on a railing.";
    let dir = std::env::temp_dir().join(format!(
      "pc-describe-stamp-{}-{}",
      std::process::id(),
      crate::naming::now_secs()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("0.jpg");

    // A keeper stamped the way ingest stamps one, so the merge has something to
    // merge into — and the two facts a caption pass must never lose are right there
    // in it.
    let before = provenance::Provenance {
      sha256: Some("c".repeat(64)),
      phash: Some("a1b2c3d4e5f60718".into()),
      taken: Some("20240714-143022".into()),
      ..Default::default()
    };
    let pixels = provenance::fake_jpeg();
    let stamped = provenance::splice_app1(
      &pixels,
      &before.to_exif().unwrap().tiff,
    )
    .unwrap();
    std::fs::write(&out, &stamped).unwrap();

    let m = Manifest::open(Path::new(":memory:")).unwrap();
    m.upsert(&Record {
      src_path: "/s/0.jpg".into(),
      status: Status::Placed,
      decision: Some(Decision::Keep.as_str().into()),
      out_path: Some(out.to_string_lossy().into_owned()),
      ..Default::default()
    })
    .unwrap();

    let finish = AtomicBool::new(false);
    let pass = std::thread::scope(|scope| {
      scope.spawn(|| loop {
        match listener.accept() {
          Ok((stream, _)) => answer_caption(stream, CAPTION),
          Err(e) if e.kind() == ErrorKind::WouldBlock => {
            std::thread::sleep(Duration::from_millis(1));
          }
          Err(_) => break,
        }
        if finish.load(Ordering::Relaxed) {
          break;
        }
      });
      let cfg = Describe {
        url: Some(url),
        workers: 1,
        ..Default::default()
      };
      let pass = run(
        &m,
        &Http::wanted(&cfg, &["[describe].enabled"])
          .unwrap()
          .expect("the fixture sets [describe].url"),
        &cfg,
        false,
      );
      finish.store(true, Ordering::Relaxed);
      pass
    })
    .unwrap();
    assert_eq!(pass.described, 1);

    // The caption is in the file, and it arrived without evicting anything.
    let on_disk = std::fs::read(&out).unwrap();
    let after = provenance::from_exif(&on_disk)
      .unwrap()
      .expect("still stamped, after the caption pass");
    assert_eq!(after.alt.as_deref(), Some(CAPTION));
    assert_eq!(
      after.sha256, before.sha256,
      "the source's sha survived"
    );
    assert_eq!(after.phash, before.phash);
    assert_eq!(after.taken, before.taken);

    // And in the tag a screen reader actually looks at, not just in our own blob.
    let parsed = Reader::new()
      .read_from_container(&mut Cursor::new(&on_disk))
      .unwrap();
    let described = parsed
      .get_field(Tag::ImageDescription, In::PRIMARY)
      .expect("the caption in IFD0");
    let ExifValue::Ascii(parts) = &described.value else {
      panic!("`ImageDescription` is ASCII, or the writer changed");
    };
    let text = String::from_utf8_lossy(
      parts.first().expect("one ASCII value"),
    );
    assert_eq!(text, CAPTION);

    // The photo is the photo that went in: stripping our packet off the restamped
    // file lands exactly on the unstamped bytes, so a caption pass recompresses
    // nothing, which is the whole reason revisiting a keeper is allowed at all.
    assert_eq!(
      &*provenance::strip_app1(&on_disk).unwrap(),
      &pixels[..]
    );

    assert_eq!(
      m.caption_counts().unwrap().described,
      1,
      "the column follows the file, never the other way round"
    );
    std::fs::remove_dir_all(&dir).unwrap();
  }
}
