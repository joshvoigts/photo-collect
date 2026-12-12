//! Descriptions: alt text for the keepers, written by a model that can write.
//!
//! A different model than the one that decides. `decide` asks sixteen yes/no
//! questions and reads a calibrated probability off one token — zero generated
//! tokens, and no way to say anything that is not one of those sixteen. A caption
//! needs a vision-language model with a generative head (`[describe].url`, e.g.
//! `lfm-vl`), served by the same `llama-server` binary on its ordinary
//! OpenAI-compatible `/v1/chat/completions`.
//!
//! The purpose is **accessibility first**: alt text for a screen reader, and a
//! sentence that survives a photo being emailed somewhere its filename cannot
//! follow. Search over the captions is a bonus that falls out of having them, and
//! `photo-collect grep` is the keyword stopgap, named for what it is.
//!
//! Nothing here decides anything. `alt` and `landmark` are metadata on a row that
//! is already placed: no photo changes folder, category or decision because of
//! what a captioner said about it. That is what keeps this step cheap to undo —
//! and what makes it safe for the caption to be wrong.
//!
//! Cost is the reason for the two rules that follow. A decision request generates
//! no tokens; a caption generates tens, so the pass is opt-in (`--describe`) and
//! runs over **keepers only**, after triage — captioning the pile about to be
//! excluded is pure waste. `photos.alt` is the resume marker the same way
//! `answers` is: NULL means never asked, so the column carries its own progress
//! and a run that is killed resumes where it stopped.

use crate::config::Describe;
use crate::decide;
use crate::manifest::{CaptionCounts, Manifest};
use crate::provenance;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use ureq::Agent;

/// The caption prompt, fixed in the binary.
///
/// A `const` for the same reason the sixteen questions are code rather than
/// config: two runs of the same photo have to be comparable, a prompt that drifts
/// through somebody's config file makes a re-run unreviewable, and the diff is the
/// place a change belongs.
///
/// It refuses three things on purpose — names, brands, relationships — because
/// the model has no way to know them and no later step gives it one. A caption
/// that guesses is worse than no caption: the guess is stored as fact and read
/// aloud to someone who cannot see the photo. So the caption has to live with "a
/// woman", and naming people stays where it belongs, in the deferred identity
/// work.
///
/// Both answers come out of one generation. A landmark is not a `noul` question
/// because a name is not a yes/no: a question can only be wrong quietly, whereas
/// "Golden Gate Bridge" in a field called `landmark` is a claim a human can see
/// and correct. Costing no extra request is the point of hanging it off the
/// caption instead of asking separately. It is still a hint, never a fact.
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

/// Ceiling on what one generation may write into the manifest — the reason for
/// the number, and what a reply past it does, are in `request`.
const MAX_TOKENS: u32 = 128;

/// One generated caption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caption {
  pub alt: String,
  /// A recognisable place, or `None` for both "looked and nothing was
  /// recognisable" and "never looked" — one value rather than two that can
  /// disagree, which is why the prompt's `none` is never stored.
  pub landmark: Option<String>,
}

/// Ask the vision-language model about one JPEG. One request, two lines back.
pub fn caption(
  agent: &Agent,
  url: &str,
  model: &str,
  jpeg: &[u8],
) -> Result<Caption> {
  let body = request(model, jpeg)?;
  let resp = decide::post_json(
    agent,
    url,
    "chat/completions",
    &body,
    "caption",
  )?;
  let reply = content(&resp).ok_or_else(|| {
    anyhow!(
      "response has no message content: {}",
      decide::brief(&resp)
    )
  })?;
  parse(&reply).ok_or_else(|| {
    anyhow!(
      "the model returned no description: {}",
      brief_text(&reply)
    )
  })
}

/// The body sent to `/v1/chat/completions`, built apart from the request so the
/// shape can be asserted: a wrong part name or an image in the wrong place is a
/// 400 on every single photo, which is the class of mistake that should not have
/// to be discovered by a run.
///
/// Provenance comes off here, on the way out. The caption pass is the one that
/// reads its bytes off `out_path` rather than out of the encoder, and a stamped
/// file is exactly what is sitting there — so without this the rule the plan opens
/// with would leak through `--describe` the first time captions ran, and worse,
/// `ImageDescription` would hold the *previous* caption and hand the model its own
/// old answer to copy.
fn request(model: &str, jpeg: &[u8]) -> Result<Value> {
  use base64::{engine::general_purpose::STANDARD, Engine as _};
  let jpeg = provenance::strip_app1(jpeg)
    .context("stripping provenance from the caption request")?;
  let b64 = STANDARD.encode(&*jpeg);
  Ok(json!({
    // Required by llama-server's OpenAI-compatible layer, like the decision
    // request's.
    "model": model,
    // Greedy. `PROMPT` is a const and the sampling is not random either, so the
    // same bytes give the same caption: that is what makes `--re-describe`
    // comparable run to run rather than a fresh roll each time. Liquid's own
    // guidance for the VL models is temperature 0.1, which is this behaviour with
    // the dice left in.
    "temperature": 0.0,
    // A description is 15 to 25 words and a landmark is three, so this is room
    // for both with a model that likes full stops — and a ceiling on what one
    // runaway generation can write into the manifest. Past it the reply is
    // truncated, fails to parse, and is counted as a failure rather than stored.
    "max_tokens": MAX_TOKENS,
    "stream": false,
    "messages": [{
      "role": "user",
      // llama.cpp's multimodal chat format: the image part goes *before* the
      // text that refers to it.
      "content": [
        {
          "type": "image_url",
          "image_url": { "url": format!("data:image/jpeg;base64,{b64}") },
        },
        { "type": "text", "text": PROMPT },
      ],
    }],
  }))
}

/// The reply's text. Usually a string; some OpenAI-compatible servers hand back
/// the content parts array instead, and joining them is three lines rather than a
/// photo that looks like it cannot be captioned.
pub(crate) fn content(resp: &Value) -> Option<String> {
  let content = &resp["choices"][0]["message"]["content"];
  match content {
    Value::String(s) => Some(s.clone()),
    Value::Array(parts) => {
      let text: Vec<&str> =
        parts.iter().filter_map(|p| p["text"].as_str()).collect();
      Some(text.join(" "))
    }
    _ => None,
  }
}

/// A reply quoted into an error message shortened rather than in full, so one
/// bad photo does not write a paragraph to stderr.
pub(crate) fn brief_text(text: &str) -> String {
  let mut shown: String = text.chars().take(200).collect();
  if shown.chars().count() < text.chars().count() {
    shown.push('…');
  }
  shown
}

/// Which field a line opens, if any.
///
/// Tolerant of the markdown a chat model dresses a label in — `**Alt:**`,
/// `- landmark:`, a stray backtick — because the alternative is losing a good
/// caption over formatting. A line that merely happens to contain a colon ("Two
/// people: a woman and a child") is not a field: only a name the prompt asked for
/// counts.
fn field(line: &str) -> Option<(Field, &str)> {
  let head = line.trim_start_matches([
    ' ', '\t', '*', '#', '>', '`', '"', '\'', '-', '\u{2022}',
  ]);
  let at = head.find(':')?;
  // The label has to be a label. A 40-character word before the colon is a
  // sentence with a colon in it.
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

/// The two lines the prompt asked for, out of whatever the model sent.
///
/// The safe direction is always the same one: keep the description, drop the
/// claim. An unlabelled reply never yields a landmark, because inventing a place
/// name out of a paragraph that never made one is the failure this step cannot
/// afford — the plan's gate for this model is *reading captions for invented
/// detail*, and storing invented detail in a column called `landmark` dresses it
/// up as something the tool knows.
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
      // The first answer stands: a model that second-guesses itself into a second
      // `LANDMARK:` line is offering a guess on top of a claim.
      Some((Field::Landmark, rest)) if landmark.is_none() => {
        landmark = Some(rest)
      }
      Some(_) => {}
      None => {
        // An unlabelled line after `ALT:` and before `LANDMARK:` is the caption
        // carrying over another line. Anywhere else it is prose nobody labelled,
        // which becomes the whole description when there is no `ALT:` at all.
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
    // `none` and its spellings are NULL, so "looked, no claim" and "never
    // looked" stay one value.
    .filter(|claim| !no_claim(claim));
  Caption { alt, landmark }.separated()
}

impl Caption {
  /// Split a claim out of a caption when the model put both answers on one line.
  ///
  /// The prompt asks for two lines and most models obey; one that does not still
  /// separates the two halves with the word `LANDMARK`, and leaving that in place
  /// puts "landmark none" at the end of a sentence a screen reader reads aloud.
  /// Only reached when there was no `LANDMARK:` line to read, so the labelled case
  /// never passes through here.
  fn separated(self) -> Option<Self> {
    if self.landmark.is_some() {
      return Some(self);
    }
    // `to_ascii_lowercase` maps byte for byte, so the offset it finds is a valid
    // one in the original — and the nine bytes of the label are ASCII, so cutting
    // there cannot land inside a character.
    let lower = self.alt.to_ascii_lowercase();
    let Some(at) = lower.find("landmark:") else {
      return Some(self);
    };
    // A reply that is nothing but a label is a claim with no description: a
    // failure, so the photo keeps its NULL and the next run asks again.
    let head = clean(&self.alt[..at])?;
    let claim = clean(&self.alt[at + "landmark:".len()..])
      .filter(|claim| !no_claim(claim));
    Some(Caption {
      alt: head,
      landmark: claim,
    })
  }
}

/// Collapse the whitespace and take off the wrapping a chat model adds: `**`
/// bold, surrounding quotes, a code fence's backticks. Shared with the naming
/// pass, which reads the same kind of reply off the same kind of model.
pub(crate) fn clean(text: &str) -> Option<String> {
  let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
  // Bold markers go from *inside* the sentence as well as around it, because alt
  // text is read aloud: a screen reader says "asterisk asterisk", and a model that
  // emphatically captions **a woman** is not putting markdown there on purpose. A
  // lone `*` stays, since that may be a real character someone typed.
  let one = one.replace("**", "");
  // Whitespace is in the pattern rather than a separate pass, because the
  // wrapping nests: `** "**a caption** "` has a space *between* two kinds of
  // decoration, and trimming the spaces afterwards would leave the quotes on.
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

/// Whether a landmark answer is really `none`.
///
/// The prompt asks for the word, and a small model declines in whichever way felt
/// right: `none visible.`, `N/A`, `No landmark.`, `not recognisable`. Every one of
/// them means NULL, because a stored "none" and a NULL would be two spellings of
/// the same fact, and the second would need its own filter in every query
/// downstream.
///
/// The first word decides, and that is deliberately narrow: `Notre Dame` begins
/// with the letters of a decline and is exactly the answer worth keeping.
///
/// Shared with the naming pass, which needs the same judgement for the same
/// reason — and pays more for getting it wrong, because a session's `suggested`
/// column is its resume marker, so a stored decline quietly retires the session
/// from every future sweep.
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

/// What a caption pass did.
#[derive(Debug)]
pub struct Pass {
  /// Captions written this run.
  pub described: usize,
  /// Keepers whose file already said exactly what the model said, so no JPEG was
  /// rewritten. `--re-describe` over a library whose prompt has not moved is all
  /// of these and none of the writing, which is the number that proves it: the pass
  /// that can rewrite the library is the one that should never change it without
  /// meaning to.
  pub unchanged: usize,
  /// Photos whose generation failed. Their rows are untouched — `alt` is still
  /// NULL — so the next `--describe` tries them again, which is the only reason a
  /// failure here is recoverable rather than permanent.
  pub failed: usize,
  /// Captions generated for a photo that left the library while it was being
  /// described. The write found no row: nothing is wrong, but the GPU time was
  /// spent on nothing and it is worth one number.
  pub abandoned: usize,
  /// Where the library stands when the pass finishes, keepers included.
  pub counts: CaptionCounts,
}

impl Pass {
  /// The line a caption pass prints, in the middle of which the operator decides
  /// whether to let it run overnight.
  ///
  /// `of N keepers` is the part that has to be on the line: "312 described" alone
  /// reads like a finished library, and at 8900 keepers it is a quarter of the
  /// way through an afternoon of inference. `failed` is hidden at zero and never
  /// hidden otherwise, because the failure is provisional and the operator needs
  /// to know the next run will try again.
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

/// How many keepers may fail before the pass stops, so long as nothing has
/// succeeded.
///
/// The rule asks nothing about *why* a caption failed, which is what makes it
/// safe to act on: a captioner that is genuinely up does not fail on eight
/// different JPEGs while succeeding on none of them. When it does, the fault is
/// the pairing rather than the photos — a `[describe].url` pointing at nothing,
/// a host that is merely routable, or a `[describe].name` that a server routing
/// on the field answers 404 to. Spent one photo at a time that is days of
/// inference producing nothing, and every one of those failures leaves `alt`
/// NULL, so the next run queues the entire library again.
const ABORT_AFTER: usize = 8;

/// Whether the pass has proved the endpoint useless rather than merely unlucky.
///
/// Shared by both passes that speak to the writing model — captions over keepers
/// and labels over sessions — because they are guarding the same failure: a server
/// that cannot answer, discovered one request at a time, with nothing written in
/// between.
pub(crate) fn give_up(succeeded: usize, failed: usize) -> bool {
  succeeded == 0 && failed >= ABORT_AFTER
}

/// How one keeper turned out, as far as the queue is concerned.
enum Outcome {
  /// A caption reached a row.
  Described,
  /// A caption was generated and had nowhere to go: the photo left the library
  /// while the model was writing it.
  Abandoned,
  /// No caption. Provisional — `alt` is still NULL, so the next run asks again.
  Failed,
}

/// What a finished pool did, before anyone asks how the library looks.
#[derive(Debug)]
struct Drained {
  described: usize,
  failed: usize,
  abandoned: usize,
}

/// Hand `targets` to `workers` threads and report what came back.
///
/// The work is a parameter so that the interesting part of this — a queue taken
/// from the front, a shared flag that makes every worker stop as soon as one of
/// them proves the endpoint useless, and the two counters the stop is keyed on —
/// can be *driven* rather than provisioned. Testing it through `run` means
/// handing the pass a server that refuses every request, which means binding a
/// port, which a sandboxed build host refuses with EACCES; a test written that
/// way reports green while checking nothing. The stopping rule is a state
/// machine, and a state machine should be tested by moving it, not by standing up
/// infrastructure behind it.
///
/// The stop is checked before taking the next item, so at most one request per
/// worker is in flight when it goes up. That is the right shape rather than
/// sloppiness: an in-flight generation is already paid for, and its result is
/// counted like any other.
///
/// Workers take one item at a time rather than a static slice of the list:
/// captions vary more in cost than decision requests do, and handing out chunks
/// leaves one thread finishing a minute after the rest went idle.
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
  let described = AtomicUsize::new(0);
  let failed = AtomicUsize::new(0);
  let abandoned = AtomicUsize::new(0);
  let done = AtomicUsize::new(0);
  // Set by the first worker that proves the endpoint useless (see `give_up`), so
  // the others stop pulling instead of grinding through a queue whose fate is
  // already decided. Requests already in flight still finish.
  let stop = AtomicBool::new(false);
  // Scoped, so the workers borrow the queue and the counters instead of each
  // needing its own `Arc`: this pool outlives none of them. Nothing is `move`d —
  // every worker takes a shared borrow, which is what `thread::scope` allows and
  // plain `thread::spawn` would not.
  //
  // Taken from the *front*: the queue arrives oldest first, and popping the back
  // would caption the library in reverse — which matters, because `alt` is the
  // resume marker and this decides which end of it you hold when a run stops.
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
        // A worker that gives up prints its own line whatever the stride is, so
        // the reason for stopping lands under a count that already shows it.
        if stopping || n.is_multiple_of(25) || n == total {
          println!(
            "[{n}/{total}] described={} failed={}",
            described.load(Ordering::Relaxed),
            failed.load(Ordering::Relaxed),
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

/// The writing model's transport, shared by both passes that use it — captions
/// over the keepers and labels over the sessions.
///
/// Patient because everything this agent talks to generates: a caption is tens of
/// tokens, and with `[describe].workers` requests sharing one inference slot a
/// request waits behind its neighbours before it starts. A zero-token decision read
/// needs none of this; a queue of generations needs all of it. A session label is a
/// short generation, and short requests still queue behind long ones on the same
/// server, so it inherits the same patience rather than carrying its own.
pub(crate) fn agent() -> Agent {
  Agent::new_with_config(
    Agent::config_builder()
      .http_status_as_error(false)
      .timeout_connect(Some(Duration::from_secs(15)))
      .timeout_send_body(Some(Duration::from_secs(120)))
      .timeout_recv_response(Some(Duration::from_secs(900)))
      .timeout_recv_body(Some(Duration::from_secs(900)))
      .build(),
  )
}

/// Describe every keeper that has never been described — or, with `all`, every
/// keeper at all, which is `--re-describe` and the way a changed prompt reaches a
/// library captioned under the old one.
///
/// The rows are already placed and already in a folder by the time this runs, and it
/// writes two columns plus the caption into the JPEG itself — the only pass in the
/// tool that revisits a finished file. Placement stays the folders' business: nothing
/// changes folder because of what a caption said.
///
/// It gives up after `ABORT_AFTER` failures with no successes: a wrong server is
/// worth eight requests and an error, not the library.
pub fn run(
  manifest: &Manifest,
  cfg: &Describe,
  all: bool,
) -> Result<Pass> {
  let url = cfg.url.as_deref().context(
    "no description model: set [describe].url, or drop --describe",
  )?;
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

  let agent = agent();

  // The pool's whole job, one keeper at a time: read the JPEG we wrote, ask for
  // a caption, put it in the file, put it on the row. Failures are reported here
  // rather than returned, because one unreadable photo is not a reason to stop the
  // pass — only `give_up` is. The file is written inside `describe_one`, ahead of
  // the column, so a failure between the two re-pays a generation rather than
  // losing a caption.
  let url = url.to_string();
  let model = cfg.name.clone();
  let workers = cfg.workers.min(targets.len());
  // Not a fourth `Outcome`: the queue's three states are about the row and the
  // generation, and whether the *file* changed is a fact about the JPEG beside
  // them, so `drain` stays about the queue. Counted on the arm that says the row
  // took the caption, so a keeper that went away mid-generation is not in both
  // numbers and the counts a pass prints still add up to the keepers it worked on.
  let unchanged = AtomicUsize::new(0);
  let drained = drain(targets, workers, |target| {
    match describe_one(&agent, &url, &model, &target.out_path) {
      Ok(out) => {
        let rewrote = out.rewrote;
        note_packet(&target.out_path, &out.rest);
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
          // The row went away mid-generation: nothing is broken, but the caption
          // was written for a photo that is no longer here. It is in the JPEG too
          // now, which is the better of the two places to have left it.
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

  // Re-checked here rather than inside the pool: a request already in flight
  // when the stop went up may still have succeeded, and then the endpoint works
  // and the pass merely got out of its own way. Nothing is claimed here that the
  // counters printed above don't support.
  if give_up(drained.described, drained.failed) {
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

/// Read the JPEG we wrote, get it described, and put the caption into the file.
///
/// The output, not the original: it is already resized and oriented, which is what
/// makes a backfill over a library whose source drive is asleep a plain read of the
/// destination.
///
/// Those bytes are stamped, so two things follow, and they are the reason this
/// function does more than ask a question. The packet has to come *off* before the
/// request — which is `request`'s job, not this one, because the invariant belongs
/// to the thing that builds a request rather than to whoever happened to read a
/// file — and the caption has to go back *in*, merged with what the file already
/// said, or the most expensive fact in the library lives in one database nobody can
/// read without the tool.
///
/// The file lands before the caller writes the `alt` column, and that order is the
/// point: a run killed in between costs one re-paid generation on the next pass,
/// where the opposite order loses a caption forever and quietly, because the column
/// would already say the photo had been described. It is the same instinct as
/// `try_process` discarding an old output only once the new one has landed.
///
/// And the bytes are compared before they are written, which is the cluster pass's
/// rule adopted here: `--re-describe` exists to push a changed prompt through a
/// library, and a library whose prompt has *not* changed should come out of it
/// exactly as it went in. Restamping a packet that already says this produces the
/// same bytes, so "same bytes" is the honest test of "nothing to say", and the one
/// that cannot be fooled by a caption that merely looks the same length.
fn describe_one(
  agent: &Agent,
  url: &str,
  model: &str,
  out_path: &str,
) -> Result<Described> {
  let path = Path::new(out_path);
  let jpeg = std::fs::read(path)
    .with_context(|| format!("reading {}", path.display()))?;
  let shot = caption(agent, url, model, &jpeg)?;
  let alt = shot.alt.clone();
  let (stamped, rest) =
    provenance::restamp(&jpeg, |prov| prov.alt = Some(alt))
      .context("merging the caption into the packet already there")?;
  let rewrote = stamped != jpeg;
  if rewrote {
    provenance::write_stamped(path, &stamped)?;
  }
  Ok(Described {
    shot,
    rewrote,
    rest,
  })
}

/// One keeper the caption pass finished with.
struct Described {
  shot: Caption,
  /// Whether the JPEG changed at all. `false` is the caption the file already
  /// carried, which is a generation spent and no write owed.
  rewrote: bool,
  rest: provenance::Restamped,
}

/// The one line per keeper worth telling the operator about, and only when there is
/// something to tell: a file that had no packet to merge into, or fields the caption
/// crowded out of it. Silent otherwise, because the ordinary keeper produces neither
/// and 30000 lines of nothing is not a report.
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
  use crate::manifest::{Record, STATUS_PLACED};
  use crate::provenance::Identity;
  use exif::{In, Reader, Tag, Value as ExifValue};
  use std::io::{Cursor, ErrorKind};
  use std::net::{TcpListener, TcpStream};

  /// The prompt is the whole safety argument for storing a sentence about
  /// someone's family, so the three refusals are asserted, not assumed.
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
    // What is in the frame, not what it means: the difference between alt text
    // and an interpretation someone cannot verify.
    assert!(PROMPT.contains("what is in the frame"));
  }

  /// The format the prompt asks for, which is the case every other rule below is
  /// a fallback from.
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

  /// A chat model that dresses the labels in markdown still gets its caption,
  /// because losing a generation over `**` is a stupid way to lose a generation.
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

  /// `none` and the ways a model spells declining are all NULL, so "looked, no
  /// claim" is one value and not two that can disagree.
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

  /// A place name is only ever stored when the model put it in the field that
  /// says it is a place name. Prose is prose, and prose about a beach does not
  /// become a landmark.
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

  /// Two lines with no labels at all: the first is the description, and the
  /// second is *not* promoted to a landmark — that guess is exactly the invented
  /// detail this step is supposed to refuse to store.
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

  /// A description that carries over a line is one description, joined.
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

  #[test]
  fn a_reply_is_quoted_short_into_the_error() {
    let long = "x".repeat(400);
    let shown = brief_text(&long);
    assert_eq!(shown.chars().count(), 201);
    assert!(shown.ends_with('…'));
    assert_eq!(brief_text("short"), "short");
  }

  /// The reply's text is sometimes an array of parts rather than a string, and
  /// both are a server answering correctly.
  #[test]
  fn the_content_part_or_the_content_array_are_both_an_answer() {
    let plain =
      json!({"choices": [{"message": {"content": "A dog."}}]});
    assert_eq!(content(&plain).as_deref(), Some("A dog."));
    let parts = json!({"choices": [{"message": {"content": [
        {"type": "text", "text": "A dog."},
        {"type": "text", "text": "It is wet."},
    ]}}]});
    assert_eq!(content(&parts).as_deref(), Some("A dog. It is wet."));
    let empty = json!({"choices": [{"message": {}}]});
    assert_eq!(content(&empty), None);
  }

  /// What the request has to get right for llama.cpp's multimodal endpoint, and
  /// what it has to get wrong for every photo in the run to fail: the image
  /// travels as a data URL, and it goes before the text that refers to it.
  #[test]
  fn the_request_puts_the_image_before_the_question() {
    let jpeg = crate::provenance::fake_jpeg();
    let body = request("lfm-vl", &jpeg).unwrap();
    assert_eq!(body["model"], "lfm-vl");
    let parts = body["messages"][0]["content"]
      .as_array()
      .expect("typed content parts")
      .clone();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["type"], "image_url");
    let want =
      format!("data:image/jpeg;base64,{}", base64_encode(&jpeg));
    let got = parts[0]["image_url"]["url"]
      .as_str()
      .expect("a data url the server can decode");
    // The JPEG itself, inline: a path is not something a server on another box
    // can read.
    assert_eq!(got, want);
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(parts[1]["text"], PROMPT);
    // Greedy, and bounded: both of these are what make a caption comparable
    // between runs instead of a fresh roll each time.
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["max_tokens"], MAX_TOKENS);
    assert_eq!(body["stream"], false);
  }

  /// The half of the invariant `--describe` would have broken two steps after it
  /// was written: the captioner reads its bytes off `out_path`, and `out_path` is a
  /// stamped file. So what reaches the model has to be the photo — not where it
  /// came from, and not the caption it wrote last time, which now lives in
  /// `ImageDescription` for a screen reader.
  #[test]
  fn the_caption_request_carries_no_provenance() {
    let prov = provenance::Provenance {
      sha256: Some("a".repeat(64)),
      alt: Some("Two people lean on a railing.".into()),
      identity: Identity::Plain(
        "/photos/source-c/DSC_0412.CR3".into(),
      ),
      ..Default::default()
    };
    let unstamped = provenance::fake_jpeg();
    let block = prov.to_exif().unwrap();
    let stamped =
      provenance::splice_app1(&unstamped, &block.tiff).unwrap();

    let body = request("lfm-vl", &stamped).unwrap();
    let url = body["messages"][0]["content"][0]["image_url"]["url"]
      .as_str()
      .expect("a data url");
    let sent = base64_decode(
      url.strip_prefix("data:image/jpeg;base64,").unwrap(),
    );
    assert_eq!(sent, unstamped, "the photo, and only the photo");
    let marker = b"Exif\0\0";
    assert!(
      !sent.windows(marker.len()).any(|w| w == marker),
      "and no packet in what leaves the machine"
    );
  }

  fn base64_encode(bytes: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    STANDARD.encode(bytes)
  }

  fn base64_decode(text: &str) -> Vec<u8> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    STANDARD
      .decode(text)
      .expect("base64 the server could decode")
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

  /// `--re-describe` over a prompt that has not moved: every generation paid for,
  /// not one JPEG rewritten, and the line says so rather than printing a number of
  /// writes that never happened.
  #[test]
  fn a_re_describe_that_changed_its_own_mind_says_so() {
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
        status: STATUS_PLACED.into(),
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
      let err = run(&m, &cfg, false).unwrap_err().to_string();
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
    // Nothing was written, so the next `--describe` starts from here rather
    // than having to be told to try again.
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
      status: STATUS_PLACED.into(),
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
      let pass = run(&m, &cfg, false);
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
