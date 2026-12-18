//! One question, asked of the photos a library already has.
//!
//! A category joins [`crate::decide::QUESTIONS`] and every keeper stored beside it
//! stops covering the questions it was answered under, which is a debt the ordinary
//! `ingest` pays — by re-decoding the source, re-encoding it, re-running both dedupe
//! checks and re-asking every question, per photo. All of that is correct for a
//! library whose JPEGs have gone missing and worthless for one that only grew a
//! question: the picture the model needs is already sitting in `final/`, resized,
//! oriented, and stripped of its packet by [`crate::model::Prompt`] on the way out.
//!
//! So this pass reads those JPEGs and asks one question of each. Four things it does
//! **not** do, and each is the point:
//!
//! - **No source tree, no decode, no encode.** The photo is the output file, the way
//!   the caption pass reads it for the same reason.
//! - **No folders.** Nothing here re-classifies, so nothing here moves a photo. That
//!   is also why an *excluding* question is refused outright — see [`run`].
//! - **No replacement.** The new number is written over the top of the stored object,
//!   key by key, and every other probability survives untouched.
//! - **No new state.** The resume marker is the key itself: a keeper whose `answers`
//!   mentions the question is not queued. A run stopped at photo nine thousand
//!   resumes at nine thousand and one with nothing to remember and nothing to clear.
//!
//! What it cannot fix is a keeper that owes some *other* question too. Those still go
//! back to the model on the next `ingest` and get asked everything, so the closing
//! line counts them rather than letting the pass imply the library is settled.

use crate::decide::Question;
use crate::manifest::{BackfillTarget, Manifest};
use crate::model::{Judge, Prompt};
use crate::progress::Beat;
use crate::{decide, describe, provenance};
use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// What one keeper came back with.
enum Took {
  /// The number landed in the file and then on the row.
  Answered,
  /// Asked because `--all` said to, and the model repeated itself: nothing was
  /// written, so the keeper keeps the timestamp it had.
  Unchanged,
  /// The queue's text prefilter let a keeper through that already had the answer, so
  /// no request was spent on it.
  Already,
  /// The JPEG is gone, would not open, or carries a packet that will not read back.
  /// Counted apart from `failed` for the reason `pipeline::ModelHealth` gives: this
  /// one is not the endpoint's doing, so it must not move the stop.
  Unreadable,
  /// The row went away while the request was in flight.
  Lost,
}

/// What a backfill did, and what it therefore left for the next run.
#[derive(Debug)]
pub struct Report {
  pub question: &'static str,
  /// Keepers the queue held. With `stopped` it is the difference between this
  /// number and the rest that says how much of the library is still owed a question.
  pub queued: usize,
  pub answered: usize,
  /// Asked, and the model repeated the number already on record, so no JPEG was
  /// rewritten. A second run of a question whose calibration looked wrong is mostly
  /// these, and the byte-equality that produces them is what proves the pass can be
  /// re-run over a whole library without touching it.
  ///
  /// Counted apart from `answered` rather than inside it, but *not* apart from the
  /// stop: see [`run`]'s `replies`.
  pub unchanged: usize,
  /// Keepers the SQL prefilter handed over that turned out to hold the answer after
  /// all, so no request went out. Unreachable through this build's own queue — the
  /// prefilter matches the quoted key and `--all` skips the check — and kept because
  /// the check in [`one`] is the one that decides whether to spend a request.
  pub already: usize,
  pub unreadable: usize,
  pub lost: usize,
  /// Requests the endpoint did not answer. Stopping needs this *and* the absence of
  /// any reply, so it is never the only thing the stop is keyed on.
  pub failed: usize,
  /// The pass got out of its own way before the queue emptied, on
  /// [`crate::describe::give_up`] — the same eight the caption pass uses, rather than
  /// a second number to argue about.
  pub stopped: bool,
  /// Keepers that still do not cover the current question set. These are the ones the
  /// next `ingest` re-asks in full, which is the honest limit of a pass that answers
  /// one question at a time.
  pub still_owed: usize,
}

impl Report {
  /// The line a backfill prints. `failed` is hidden at zero and never hidden
  /// otherwise, as in [`crate::describe::Pass::line`]: a clean migration should not
  /// spend the reader's eye on a zero, and a run that has one needs it seen.
  pub fn line(&self) -> String {
    let mut parts = vec![
      format!("{} queued", self.queued),
      format!("{} answered", self.answered),
    ];
    if self.unchanged > 0 {
      parts.push(format!("{} said the same", self.unchanged));
    }
    if self.already > 0 {
      parts.push(format!("{} already had it", self.already));
    }
    if self.unreadable > 0 {
      parts.push(format!("{} unreadable", self.unreadable));
    }
    if self.lost > 0 {
      parts.push(format!("{} went away", self.lost));
    }
    if self.failed > 0 {
      parts.push(format!("{} failed", self.failed));
    }
    format!("{}: {}", self.question, parts.join(" · "))
  }

  /// The sentence about the *next* run, which is the one worth reading after a
  /// migration: it says whether the library is done, or whether an `ingest` is about
  /// to spend real requests.
  pub fn owed_line(&self) -> String {
    if self.still_owed == 0 {
      return format!(
        "every keeper now answers all {} questions",
        decide::QUESTIONS.len()
      );
    }
    let unit = if self.still_owed == 1 {
      "keeper"
    } else {
      "keepers"
    };
    format!(
      "{} {unit} still predate the questions and will be asked all {} of them \
       by the next ingest",
      self.still_owed,
      decide::QUESTIONS.len()
    )
  }
}

/// What a backfill would do, worked out with no server and no writes.
#[derive(Debug)]
pub struct Preview {
  pub question: &'static str,
  pub queued: usize,
  /// The debt the run would *leave*, not the debt the library starts in: see
  /// [`preview`].
  pub still_owed: usize,
}

/// [`run`] with the asking left out, so the refusal below and the queue size are one
/// computation rather than two that can drift apart.
///
/// `still_owed` is what a *finished* run would report, which means the question being
/// offered has to come out of the debt on both sides of it. Reporting today's debt
/// instead reads as a warning in the one case the command exists for — a library that
/// owes nothing but this question is, right now, entirely in debt — and a `--dry-run`
/// that ends "every keeper still owes a question" before a run that ends "every
/// keeper now answers every question" has taught nobody anything about what they were
/// about to buy.
pub fn preview(
  manifest: &Manifest,
  question: &Question,
  exclude: &[String],
  all: bool,
) -> Result<Preview> {
  refuse_an_excluding_question(question, exclude)?;
  Ok(Preview {
    question: question.id,
    queued: manifest.backfill_targets(question.id, all)?.len(),
    still_owed: debt_besides(manifest, Some(question.id))?,
  })
}

/// Ask `question` of every keeper that never was, from the JPEGs in `final/`.
///
/// **An excluding question is refused, and that is the load-bearing guard.** This pass
/// writes probabilities and touches no folder, so a question on
/// `[model] exclude_categories` would leave a library whose rows argue for `exclude/`
/// while their photos sit in `final/` — a disagreement only the next `ingest`'s
/// reclassification settles, and nobody who ran one command would expect a second
/// one. Answering an excluding question *is* deciding where a photo lives, and
/// deciding that is the folders' business.
///
/// `all` re-asks keepers that already have an answer: the second run of a question
/// whose first calibration looked wrong. It costs the library again, and writes
/// nothing where the model repeats itself.
pub fn run(
  manifest: &Manifest,
  judge: &dyn Judge,
  question: &'static Question,
  exclude: &[String],
  workers: usize,
  all: bool,
) -> Result<Report> {
  refuse_an_excluding_question(question, exclude)?;
  let targets = manifest.backfill_targets(question.id, all)?;
  let total = targets.len();
  let mut report = Report {
    question: question.id,
    queued: total,
    answered: 0,
    unchanged: 0,
    already: 0,
    unreadable: 0,
    lost: 0,
    failed: 0,
    stopped: false,
    still_owed: current_debt(manifest)?,
  };
  if total == 0 {
    return Ok(report);
  }

  // Oldest first, taken from the front, for the reason `caption_targets` gives: the
  // resume marker is a key rather than a cursor, so which end of a thirty-thousand
  // queue you are holding when you stop is decided by this order.
  let queue = Mutex::new(VecDeque::from(targets));
  let done = AtomicUsize::new(0);
  let answered = AtomicUsize::new(0);
  let unchanged = AtomicUsize::new(0);
  let already = AtomicUsize::new(0);
  let unreadable = AtomicUsize::new(0);
  let lost = AtomicUsize::new(0);
  let failed = AtomicUsize::new(0);
  // Set by the first worker that proves the endpoint useless, so the others stop
  // pulling rather than grinding through a queue whose fate is already decided.
  // Requests already in flight still finish.
  let stop = AtomicBool::new(false);
  let beat = Beat::of_total("backfilling", total);

  // Requests the endpoint answered, which is what the stop is keyed on and is *not*
  // the same as `answered`. A number that landed is a reply, a number the library
  // already held is a reply, and a number written for a row that has since gone is a
  // reply — `--all` over a settled library is mostly the second of those, and keying
  // on the first alone would let eight timeouts call a healthy server useless after
  // ten thousand good answers. `already` and `unreadable` stay out: neither is
  // evidence about an endpoint, because neither sent a request.
  //
  // The closure is the rule once, rather than twice: the worker's check and the
  // closing `stopped` have to agree or the pass reports a stop it never acted on, or
  // the reverse.
  //
  // Worth knowing before changing this: `pipeline::ModelHealth` is the deciding
  // pass's version of the same idea — a streak that re-arms, so an endpoint that dies
  // at photo twenty thousand is seen rather than paid for three attempts at a time,
  // per photo, forever after. This pass borrows the caption pass's rule instead; that
  // is a choice about which eight to argue about, not an oversight.
  let replies = || {
    answered.load(Ordering::Relaxed)
      + unchanged.load(Ordering::Relaxed)
      + lost.load(Ordering::Relaxed)
  };

  // At least one worker, whatever the caller said: a pool of zero spawns nobody, and a
  // pass that queues thirty thousand keepers, asks none of them and returns success is
  // the worst kind of no-op — it reads as a run that had nothing to do. The CLI turns
  // `--workers 0` into the configured default; this is the floor under every caller.
  let pool = workers.max(1).min(total);
  std::thread::scope(|scope| {
    let mut handles = Vec::new();
    for _ in 0..pool {
      handles.push(scope.spawn(|| loop {
        if stop.load(Ordering::Relaxed) {
          break;
        }
        let next =
          queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(target) = next else { break };
        match one(manifest, judge, question, all, &target) {
          Ok(Took::Answered) => {
            answered.fetch_add(1, Ordering::Relaxed);
          }
          Ok(Took::Unchanged) => {
            unchanged.fetch_add(1, Ordering::Relaxed);
          }
          Ok(Took::Already) => {
            already.fetch_add(1, Ordering::Relaxed);
          }
          Ok(Took::Unreadable) => {
            unreadable.fetch_add(1, Ordering::Relaxed);
          }
          Ok(Took::Lost) => {
            lost.fetch_add(1, Ordering::Relaxed);
          }
          // One keeper's reason, printed and gone. The endpoint not answering is the
          // only failure that can stop the pass, and it stops it on the count below
          // rather than by leaving here: four thousand good photos are not forfeit
          // because one request timed out.
          Err(error) => {
            eprintln!(
              "could not ask {} about {}: {error:#}",
              question.id, target.out_path
            );
            failed.fetch_add(1, Ordering::Relaxed);
          }
        }
        done.fetch_add(1, Ordering::Relaxed);
        beat.tick(Some(Path::new(&target.out_path)));
        if describe::give_up(
          replies(),
          failed.load(Ordering::Relaxed),
        ) {
          stop.store(true, Ordering::Relaxed);
          break;
        }
      }));
    }
    for handle in handles {
      if handle.join().is_err() {
        bail!("a backfill worker thread panicked");
      }
    }
    Ok::<(), anyhow::Error>(())
  })?;

  report.answered = answered.load(Ordering::Relaxed);
  report.unchanged = unchanged.load(Ordering::Relaxed);
  report.already = already.load(Ordering::Relaxed);
  report.unreadable = unreadable.load(Ordering::Relaxed);
  report.lost = lost.load(Ordering::Relaxed);
  report.failed = failed.load(Ordering::Relaxed);
  // Stopping is not finishing: the queue still had keepers on it when the pass gave
  // up. Both halves matter — eight failures against a queue of eight is a library
  // that was simply small, and it finished. And `replies()` rather than
  // `report.answered`, for the reason the closure exists: a pass that got ten
  // thousand agreements and eight timeouts proved the server works.
  report.stopped = describe::give_up(replies(), report.failed)
    && done.load(Ordering::Relaxed) < total;
  report.still_owed = current_debt(manifest)?;
  Ok(report)
}

/// The one thing this pass refuses to do, kept where `preview` can reach it too, so
/// the dry run cannot offer what the run would decline. See [`run`].
fn refuse_an_excluding_question(
  question: &Question,
  exclude: &[String],
) -> Result<()> {
  if exclude.iter().any(|id| id == question.id) {
    bail!(
      "`{}` is on [model] exclude_categories, and a backfill answers without \
       moving anything — it would leave rows saying exclude and folders saying \
       keep. Add the question to the config and run `ingest`, which decides and \
       places in one pass.",
      question.id
    );
  }
  Ok(())
}

/// How many keepers do not cover the questions this build asks.
fn current_debt(manifest: &Manifest) -> Result<usize> {
  let ids: Vec<&str> =
    decide::QUESTIONS.iter().map(|q| q.id).collect();
  manifest.keepers_predating(&ids)
}

/// [`current_debt`] with one question treated as settled, which is the state a
/// backfill of it ends in — and the only form a `--dry-run` can print without lying
/// about the run it is quoting.
///
/// A keeper with no answers at all stays in the count either way, because
/// [`Manifest::keepers_predating`] reads a null as "predates everything": this pass
/// gives it one number, so it still owes the rest of them, and the next `ingest`
/// really does take it back in full.
fn debt_besides(
  manifest: &Manifest,
  except: Option<&str>,
) -> Result<usize> {
  let ids: Vec<&str> = decide::QUESTIONS
    .iter()
    .map(|q| q.id)
    .filter(|id| Some(*id) != except)
    .collect();
  manifest.keepers_predating(&ids)
}

/// One keeper: read it, ask it, merge, write the file, write the row.
///
/// **The file goes first, deliberately, and the order is what keeps a half-done
/// keeper honest.** A `rebuild` recovers a row's answers from the JPEG's packet, so a
/// row carrying a number the file does not is a claim the next recovery walks back —
/// the migration would quietly undo itself a week later, on a run whose summary line
/// says nothing about it. The other way round costs one spent request.
///
/// **One disagreement the order cannot prevent, and the row takes it anyway.** When a
/// packet runs out of room `ans` is the first field sacrificed
/// ([`crate::provenance::Dropped::TooLong`]), and `ans` is the whole payload here — so
/// the file can land without the number the row is about to carry. Refusing the row in
/// that case is not the safe option: the key would be absent from file *and* row, the
/// keeper queued again tomorrow, the request spent again, and the answer lost again,
/// once a night for as long as the library exists. A degraded packet that says so out
/// loud is the cheaper failure, and it is the call the caption pass makes about its
/// `alt` for the same reason.
fn one(
  manifest: &Manifest,
  judge: &dyn Judge,
  question: &'static Question,
  all: bool,
  target: &BackfillTarget,
) -> Result<Took> {
  // The queue's filter is a substring test on JSON text, so this is where the claim
  // is checked properly — and where a keeper that already has the answer is turned
  // away before a request is spent on it.
  let stored = match target.answers.as_deref() {
    None => Map::new(),
    Some(text) => {
      let Some(object) = parse(text) else {
        eprintln!(
          "the answers stored for {} are not JSON this build reads; leaving \
           the row alone",
          target.src_path
        );
        return Ok(Took::Unreadable);
      };
      object
    }
  };
  // `--all` is the case where the stored answer is precisely the thing being
  // re-checked, so it cannot veto the request. Without it, a keeper that has the
  // answer is turned away before its photo is even read.
  if !all && stored.contains_key(question.id) {
    return Ok(Took::Already);
  }

  let path = Path::new(&target.out_path);
  let Ok(jpeg) = std::fs::read(path) else {
    eprintln!(
      "could not read {}; leaving the row alone",
      target.out_path
    );
    return Ok(Took::Unreadable);
  };
  let prompt = Prompt::asking_one(question, &jpeg)
    .context("building a backfill request")?;
  let fresh = judge
    .ask(&prompt)
    .with_context(|| format!("asking {}", question.id))?;

  let merged = overlay(&stored, &fresh.to_json())?;
  // The packet carries `ans=` so a rebuilt library recovers the probabilities a photo
  // was decided by, which makes a migrated row and a migrated file one change rather
  // than two. `restamp` merges, so `sha=`, `phash=` and the caption all survive.
  let (stamped, rest) = provenance::restamp(&jpeg, |prov| {
    prov.answers = Some(merged.clone())
  })
  .with_context(|| format!("stamping {}", target.out_path))?;
  if !rest.merged {
    eprintln!(
      "no provenance in {}: wrote a packet holding only the answers, so a \
       `rebuild` will find nothing else in it",
      target.out_path
    );
  }
  if !rest.dropped.is_empty() {
    eprintln!(
      "the packet for {} left out {}: the row holds them and the file does \
       not, so a `rebuild` finds nothing to recover and the next ingest takes \
       the photo back for the whole set",
      target.out_path,
      provenance::omitted(&rest.dropped)
    );
  }
  // "Same bytes" is the honest test of "nothing to say", taken from the caption pass:
  // a library whose answers have not moved should come out of a pass exactly as it
  // went in, timestamps included, and byte equality cannot be fooled by a number that
  // merely happens to be the same length.
  if stamped == jpeg
    && target.answers.as_deref() == Some(merged.as_str())
  {
    return Ok(Took::Unchanged);
  }
  provenance::write_stamped(path, &stamped)
    .with_context(|| format!("replacing {}", target.out_path))?;

  // The row's `out_bytes` is a claim about this file, and the packet just changed it —
  // so it goes in *ahead* of the answers, exactly as it does in `describe_one`, for
  // exactly the reason spelled there: the size is the half nothing else corrects, and a
  // keeper whose number landed with a stale size beside it is a disagreement that
  // outlives the run. Best-effort either way — a size write that fails is a sentence,
  // not a lost answer.
  if let Err(error) =
    manifest.set_out_bytes(&target.src_path, stamped.len() as i64)
  {
    eprintln!(
      "could not record the new size of {}: {error:#}",
      target.out_path
    );
  }
  // Last, and only if there is still a row to write: the photo left the library while
  // the request was in flight, and its answer belongs to a keeper that is gone.
  if !manifest.set_answers(&target.src_path, &merged)? {
    return Ok(Took::Lost);
  }
  Ok(Took::Answered)
}

/// A stored `answers` object, or `None` when the text is not one.
fn parse(text: &str) -> Option<Map<String, Value>> {
  serde_json::from_str::<Value>(text)
    .ok()
    .and_then(|value| value.as_object().cloned())
}

/// `fresh` written over the top of `stored`, key by key.
///
/// An overlay rather than a replacement, because a keeper holds every other
/// probability somebody paid for and the one number this pass asked about is the
/// only part of the object it is entitled to change. A reply that will not parse is an
/// error rather than a dropped key: a missing answer has to stay a fact about the
/// request, not a silent gap a later run reads as "never asked".
fn overlay(
  stored: &Map<String, Value>,
  fresh: &str,
) -> Result<String> {
  let mut out = stored.clone();
  let added = parse(fresh).with_context(|| {
    format!("reading the answers the model sent back: {fresh}")
  })?;
  for (id, value) in added {
    out.insert(id, value);
  }
  Ok(Value::Object(out).to_string())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::decide::{Answers, Decision};
  use crate::manifest::{Record, Status};
  use crate::provenance::Identity;
  use serde_json::json;
  use std::path::PathBuf;
  use std::sync::atomic::AtomicUsize;

  /// Keeps two fixtures from landing on the same directory in the same second: a
  /// `Drop` that deletes a folder is only safe when nobody else is standing in it.
  static SEQ: AtomicUsize = AtomicUsize::new(0);

  /// A manifest, a `final/` folder, and the temp directory both live in.
  struct Library {
    dir: PathBuf,
    manifest: Manifest,
  }

  impl Library {
    fn new(tag: &str) -> Self {
      let dir = std::env::temp_dir().join(format!(
        "pc-backfill-{tag}-{}-{}-{}",
        std::process::id(),
        crate::naming::now_secs(),
        SEQ.fetch_add(1, Ordering::Relaxed)
      ));
      std::fs::create_dir_all(&dir).unwrap();
      Self {
        manifest: Manifest::open(&dir.join("state.db")).unwrap(),
        dir,
      }
    }

    /// A keeper: a row saying `placed`/`keep`, and the stamped JPEG behind it.
    ///
    /// The packet already carries a `sha=`, a caption and a source path, because the
    /// claim worth testing is that a migration *adds* one answer to a finished file
    /// and erases nothing that was in it.
    fn keeper(&self, name: &str, answers: Option<&str>) -> PathBuf {
      let prov = provenance::Provenance {
        sha256: Some("a".repeat(64)),
        taken: Some("20240714-143022".into()),
        alt: Some("Two people lean on a railing.".into()),
        answers: answers.map(str::to_string),
        identity: Identity::Plain(format!("/s/{name}")),
        ..Default::default()
      };
      let block = prov.to_exif().unwrap();
      let bytes = provenance::splice_app1(
        &provenance::fake_jpeg(),
        &block.tiff,
      )
      .unwrap();
      let out = self.dir.join(name);
      std::fs::write(&out, &bytes).unwrap();
      self
        .manifest
        .upsert(&Record {
          src_path: format!("/s/{name}"),
          status: Status::Placed,
          decision: Some(Decision::Keep.as_str().into()),
          answers: answers.map(str::to_string),
          out_bytes: bytes.len() as i64,
          out_path: Some(out.to_string_lossy().into_owned()),
          ..Default::default()
        })
        .unwrap();
      out
    }

    fn row(&self, name: &str) -> Record {
      self
        .manifest
        .get(&format!("/s/{name}"))
        .unwrap()
        .expect("the row is still there")
    }
  }

  impl Drop for Library {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.dir);
    }
  }

  /// A judge that answers the one question it is sent, and counts the asks so "was
  /// anything spent" is an assertion rather than a hope.
  ///
  /// It can also refuse a window of requests, which is how the stop rule gets driven
  /// rather than stood behind: an endpoint that fails every request is the easy case,
  /// and the one worth pinning is the server that answers, hiccups for eight, and
  /// answers again.
  struct One {
    answer: f64,
    /// Request `n` is refused when `live_first <= n < live_first + then_dead`.
    live_first: usize,
    then_dead: usize,
    asks: AtomicUsize,
  }

  impl One {
    fn new(answer: f64) -> Self {
      Self::flaky(answer, 0, 0)
    }

    /// A server that answers, then refuses `then_dead` requests, then answers again.
    fn flaky(
      answer: f64,
      live_first: usize,
      then_dead: usize,
    ) -> Self {
      Self {
        answer,
        live_first,
        then_dead,
        asks: AtomicUsize::new(0),
      }
    }

    fn asked(&self) -> usize {
      self.asks.load(Ordering::Relaxed)
    }
  }

  impl Judge for One {
    fn ask(&self, _prompt: &Prompt) -> Result<Answers> {
      // Counted before the verdict, so `asked` is requests made and not replies won:
      // a stopped pass is proved by the requests it did *not* make.
      let n = self.asks.fetch_add(1, Ordering::Relaxed);
      if n >= self.live_first
        && n < self.live_first.saturating_add(self.then_dead)
      {
        bail!("the endpoint is not answering (request {n})");
      }
      // The reply a one-question request actually gets back: the answer asked for,
      // and nothing else. Deliberately not `Answers::complete`, which fills the whole
      // set — a fake that did that here would be answering a list of questions nobody
      // sent it, and the merge would happily store them.
      Ok(
        Answers::from_json(&format!(
          "{{\"golden_hour\":{}}}",
          self.answer
        ))
        .expect("one answer"),
      )
    }
  }

  fn question() -> &'static Question {
    decide::find("golden_hour").expect("golden_hour is a question")
  }

  fn nothing_excluded() -> Vec<String> {
    Vec::new()
  }

  /// A number for every question except the ones named: a row that predates exactly
  /// those, which is the state a `--dry-run` has to price.
  fn answers_except(omit: &[&str]) -> String {
    let mut out = Map::new();
    for q in decide::QUESTIONS.iter() {
      if !omit.contains(&q.id) {
        out.insert(q.id.into(), json!(0.5));
      }
    }
    Value::Object(out).to_string()
  }

  /// The whole point, end to end: one number added, every other probability left
  /// alone — including two belonging to questions nobody asks any more — and the
  /// packet's other claims still in the file afterwards.
  #[test]
  fn a_migration_adds_one_number_and_moves_nothing_else() {
    let lib = Library::new("merge");
    // `urban` and `architecture` are a retired pair, so this row is exactly the
    // library the command exists for: asked under the old set, holding the old
    // numbers, owing the new one. What happens to those two keys is the promise
    // README makes to anyone upgrading — they stay, as history.
    let out = lib.keeper(
      "one.jpg",
      Some(
        r#"{"portrait":0.9,"nature":0.4,"blur":0.02,"urban":0.9,"architecture":0.8}"#,
      ),
    );
    let judge = One::new(0.8);

    let report = run(
      &lib.manifest,
      &judge,
      question(),
      &nothing_excluded(),
      2,
      false,
    )
    .unwrap();

    assert_eq!(report.answered, 1, "{}", report.line());
    assert_eq!(report.failed, 0);
    assert_eq!(judge.asked(), 1);

    let row = lib.row("one.jpg");
    let stored: Map<String, Value> =
      serde_json::from_str(&row.answers.expect("answers")).unwrap();
    assert_eq!(stored["golden_hour"], 0.8, "the new number");
    assert_eq!(stored["portrait"], 0.9, "and nothing else moved");
    assert_eq!(stored["nature"], 0.4);
    assert_eq!(stored["blur"], 0.02);
    // The retired numbers survive the pass that made them retired. `answers` is a
    // map for exactly this, and the one key this run bought is the only key it was
    // entitled to write.
    assert_eq!(stored["urban"], 0.9, "history stays in the row");
    assert_eq!(stored["architecture"], 0.8);
    // The keeper is still a keeper: the pass writes probabilities and re-decides
    // nothing, so the folder a row claims is the folder it keeps claiming.
    assert_eq!(row.status, Status::Placed);
    assert_eq!(row.decision.as_deref(), Some("keep"));

    // The file says the same thing as the row — and still says everything it said
    // before. A `rebuild` reads this packet and nothing else, so an answer that only
    // reached the column would be undone the first time the library was recovered.
    let packet = provenance::from_exif(&std::fs::read(&out).unwrap())
      .unwrap()
      .expect("a packet");
    let in_file: Map<String, Value> =
      serde_json::from_str(packet.answers.as_deref().unwrap())
        .unwrap();
    assert_eq!(in_file["golden_hour"], 0.8);
    assert_eq!(in_file["portrait"], 0.9);
    // The packet is stamped with the same merged object the row got, retired keys
    // and all. That is what `cluster::MAX_BYTES` means when it calls the `ans`
    // figure a floor: a library that has been through renames carries the history
    // into every file it rewrites.
    assert_eq!(
      in_file["urban"], 0.9,
      "history stays in the file too"
    );
    assert_eq!(in_file["architecture"], 0.8);
    assert_eq!(
      packet.sha256.as_deref(),
      Some("a".repeat(64).as_str())
    );
    assert_eq!(
      packet.alt.as_deref(),
      Some("Two people lean on a railing.")
    );
    assert_eq!(
      row.out_bytes,
      std::fs::metadata(&out).unwrap().len() as i64,
      "and the row's size is the file's size"
    );

    // The honest limit, printed rather than implied: this keeper still has no
    // answer for most of the questions — the fixture gave it a handful and this
    // pass bought one — so the next `ingest` will take it back to the model.
    assert_eq!(report.still_owed, 1);
    assert!(
      report.owed_line().starts_with("1 keeper "),
      "{}",
      report.owed_line()
    );
  }

  /// The resume marker is the key, so a second run costs nothing and a stopped one
  /// picks up where it left off with nothing to clear.
  #[test]
  fn a_keeper_that_answered_is_not_asked_again() {
    let lib = Library::new("resume");
    lib.keeper("one.jpg", Some(r#"{"portrait":0.9}"#));
    let judge = One::new(0.6);

    run(
      &lib.manifest,
      &judge,
      question(),
      &nothing_excluded(),
      1,
      false,
    )
    .unwrap();
    let second = run(
      &lib.manifest,
      &judge,
      question(),
      &nothing_excluded(),
      1,
      false,
    )
    .unwrap();

    assert_eq!(second.answered, 0);
    assert_eq!(
      second.queued, 0,
      "the queue was empty, not the answers"
    );
    assert_eq!(
      judge.asked(),
      1,
      "and no request was spent finding that out"
    );
  }

  /// `--all` re-asks everybody. What it must not do is rewrite a file whose answer
  /// did not change: byte equality is the honest test of "nothing to say", and a
  /// pass that touched thirty thousand JPEGs to store the number they already held
  /// would leave an operator with no way to tell a migration from a no-op.
  #[test]
  fn asking_again_writes_nothing_when_the_model_repeats_itself() {
    let lib = Library::new("again");
    let out = lib.keeper("one.jpg", Some(r#"{"golden_hour":0.8}"#));
    let before = std::fs::read(&out).unwrap();
    let judge = One::new(0.8);

    let report = run(
      &lib.manifest,
      &judge,
      question(),
      &nothing_excluded(),
      1,
      true,
    )
    .unwrap();

    assert_eq!(report.unchanged, 1, "{}", report.line());
    assert_eq!(judge.asked(), 1, "asked, and agreed");
    assert_eq!(std::fs::read(&out).unwrap(), before);
  }

  /// A keeper whose JPEG has gone is a disk's problem, not the endpoint's, and must
  /// not count toward the stop: eight moved files would otherwise abort a run over a
  /// library that was answering perfectly.
  #[test]
  fn a_missing_jpeg_is_not_a_failed_request() {
    let lib = Library::new("gone");
    let out = lib.keeper("one.jpg", Some(r#"{"portrait":0.9}"#));
    std::fs::remove_file(&out).unwrap();
    let judge = One::new(0.8);

    let report = run(
      &lib.manifest,
      &judge,
      question(),
      &nothing_excluded(),
      1,
      false,
    )
    .unwrap();

    assert_eq!(report.unreadable, 1);
    assert_eq!(report.failed, 0, "nothing was asked of any server");
    assert!(!report.stopped);
    assert_eq!(judge.asked(), 0);
    assert_eq!(
      lib.row("one.jpg").answers.as_deref(),
      Some(r#"{"portrait":0.9}"#),
      "and the row is exactly as it was"
    );
  }

  /// The guard, from both doors: the dry run cannot promise what the run refuses.
  #[test]
  fn an_excluding_question_is_refused_before_anything_is_asked() {
    let lib = Library::new("excluded");
    lib.keeper("one.jpg", Some(r#"{"portrait":0.9}"#));
    let judge = One::new(0.9);
    let blur = vec!["blur".to_string()];

    let err = run(
      &lib.manifest,
      &judge,
      decide::find("blur").unwrap(),
      &blur,
      1,
      false,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("exclude_categories"), "{err}");
    assert!(err.contains("`blur`"), "{err}");
    assert_eq!(judge.asked(), 0);

    let preview_err = preview(
      &lib.manifest,
      decide::find("blur").unwrap(),
      &blur,
      false,
    )
    .unwrap_err()
    .to_string();
    assert_eq!(preview_err, err);

    // The same question is fine the moment the list says it is not an objection.
    let ok = preview(
      &lib.manifest,
      decide::find("blur").unwrap(),
      &[],
      false,
    )
    .unwrap();
    assert_eq!(ok.queued, 1);
  }

  /// The merge is a pure function, and its two failure shapes are worth pinning
  /// apart: a reply that will not parse is an error (an answer must not silently go
  /// missing), while an unreadable *stored* object is a row nobody may overwrite.
  #[test]
  fn the_merge_adds_a_key_and_refuses_to_invent_the_rest() {
    let stored =
      parse(r#"{"portrait":0.9,"blur":0.02}"#).expect("an object");
    let merged = overlay(&stored, r#"{"golden_hour":0.75}"#).unwrap();
    let out: Map<String, Value> =
      serde_json::from_str(&merged).unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(out["golden_hour"], 0.75);
    assert_eq!(out["portrait"], 0.9);

    // A key it is given wins: re-asking a question is the point of `--all`.
    let over = overlay(&stored, r#"{"portrait":0.1}"#).unwrap();
    assert!(over.contains("0.1"), "{over}");

    assert!(
      overlay(&stored, "not json").is_err(),
      "a reply that will not parse is an error, not a dropped answer"
    );
    assert!(
      parse(r#"[0.9, 0.1]"#).is_none(),
      "an array is not an answer object, and would be a rewrite of a record \
       on a guess"
    );
  }

  /// The dry run's job is to quote the run it is standing in for, and the naive
  /// version of it does not: measured before anything happens, the debt is *every*
  /// keeper's, so a library that owes nothing but this question opens with "30000
  /// still owe a question" in front of a run that ends "every keeper now answers every
  /// question". The only number worth printing is the one the run leaves behind.
  #[test]
  fn the_dry_run_prices_the_run_it_is_offering() {
    let lib = Library::new("preview");
    // Two keepers that owe nothing but this question, and one that also owes
    // `portrait`, which a pass asking one question cannot answer.
    lib.keeper("a.jpg", Some(&answers_except(&["golden_hour"])));
    lib.keeper("b.jpg", Some(&answers_except(&["golden_hour"])));
    lib.keeper(
      "c.jpg",
      Some(&answers_except(&["golden_hour", "portrait"])),
    );

    let p =
      preview(&lib.manifest, question(), &nothing_excluded(), false)
        .unwrap();
    assert_eq!(p.queued, 3);
    assert_eq!(
      p.still_owed, 1,
      "one keeper still owes `portrait`; the other two are settled by this run"
    );

    let report = run(
      &lib.manifest,
      &One::new(0.7),
      question(),
      &nothing_excluded(),
      2,
      false,
    )
    .unwrap();
    assert_eq!(report.answered, 3, "{}", report.line());
    assert_eq!(
      report.still_owed, p.still_owed,
      "and the run left what the dry run promised"
    );
    assert!(
      report.owed_line().starts_with("1 keeper "),
      "{}",
      report.owed_line()
    );
  }

  /// The stop rule's false positive, driven rather than hoped about. A `--all` over a
  /// settled library answers nothing *new* — every reply matches the number on record,
  /// so `answered` sits at zero while the endpoint works perfectly — and eight
  /// refusals after a couple of good replies used to be read as proof it was dead.
  /// `give_up` is written to need a reply before it gives up; the fix is that a reply
  /// has to mean a reply.
  #[test]
  fn a_server_that_agrees_is_a_server_that_answered() {
    let lib = Library::new("flaky");
    for n in 0..15 {
      lib.keeper(
        &format!("{n:02}.jpg"),
        Some(r#"{"golden_hour":0.7}"#),
      );
    }
    // Two good replies, eight refusals, then healthy again: a server that restarted
    // mid-run, which is the case the pass has to shrug off. One worker, so the order
    // is the queue's and the counts are exact.
    let judge = One::flaky(0.7, 2, 8);

    let report = run(
      &lib.manifest,
      &judge,
      question(),
      &nothing_excluded(),
      1,
      true,
    )
    .unwrap();

    assert_eq!(report.failed, 8);
    assert_eq!(report.unchanged, 7, "{}", report.line());
    assert!(
      !report.stopped,
      "eight failures after seven agreements is a working server, not a dead \
       one: {}",
      report.line()
    );
    assert_eq!(
      judge.asked(),
      15,
      "and the queue emptied rather than being abandoned"
    );
  }

  /// The other half of the same rule, and the reason it is not simply deleted: an
  /// endpoint that never answers is proved by eight requests, and the remaining
  /// twenty-nine thousand are not worth spending on it.
  #[test]
  fn a_server_that_never_answers_stops_the_pass() {
    let lib = Library::new("dead");
    for n in 0..20 {
      lib.keeper(&format!("{n:02}.jpg"), Some(r#"{"portrait":0.9}"#));
    }
    let judge = One::flaky(0.7, 0, usize::MAX);

    let report = run(
      &lib.manifest,
      &judge,
      question(),
      &nothing_excluded(),
      1,
      false,
    )
    .unwrap();

    assert_eq!(report.failed, describe::ABORT_AFTER);
    assert!(report.stopped, "{}", report.line());
    assert!(report.line().contains("failed"), "{}", report.line());
    assert_eq!(
      judge.asked(),
      describe::ABORT_AFTER,
      "it stopped pulling from the queue, not merely reporting that it did"
    );
    assert_eq!(
      preview(&lib.manifest, question(), &nothing_excluded(), false)
        .unwrap()
        .queued,
      20,
      "and a run that wrote nothing re-queues everything"
    );
  }

  /// A pass that queues thirty thousand keepers, asks none of them and returns
  /// success is the worst kind of no-op, and `--workers 0` was one: the pool was
  /// `workers.min(total)` threads, so zero meant a clean summary line and no work.
  #[test]
  fn zero_workers_is_one_worker() {
    let lib = Library::new("zeroworkers");
    lib.keeper("one.jpg", Some(r#"{"portrait":0.9}"#));
    let judge = One::new(0.4);

    let report = run(
      &lib.manifest,
      &judge,
      question(),
      &nothing_excluded(),
      0,
      false,
    )
    .unwrap();

    assert_eq!(report.answered, 1, "{}", report.line());
    assert!(
      !report.line().contains("failed"),
      "a clean run does not spend the line on a zero: {}",
      report.line()
    );
  }
}
