//! Ask one question of photos already in the library.
//!
//! See [the backfill notes](../docs/internals.md#backfill) for its limits and resume rules.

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

/// Outcome for one keeper.
enum Took {
  /// The new answer was stored.
  Answered,
  /// The model repeated an existing answer.
  Unchanged,
  /// The target already had the answer.
  Already,
  /// The JPEG could not be read; not a model failure.
  Unreadable,
  /// The row disappeared during the request.
  Lost,
}

/// Results of one backfill run.
#[derive(Debug)]
pub struct Report {
  /// Question asked by this report.
  pub question: &'static str,
  /// Number of targets queued.
  pub queued: usize,
  /// Requests answered and stored.
  pub answered: usize,
  /// Replies that did not change the stored JPEG.
  pub unchanged: usize,
  /// Targets already answered before a request.
  pub already: usize,
  /// JPEGs that could not be read.
  pub unreadable: usize,
  /// Rows that disappeared during the request.
  pub lost: usize,
  /// Requests without a reply.
  pub failed: usize,
  /// Stopped after repeated endpoint failures.
  pub stopped: bool,
  /// Keepers still missing answers to other questions.
  pub still_owed: usize,
}

impl Report {
  /// Format the backfill summary.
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

  /// Explain what the next ingest will ask.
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

/// A dry-run backfill report.
#[derive(Debug)]
pub struct Preview {
  /// Question asked by this report.
  pub question: &'static str,
  /// Number of targets queued.
  pub queued: usize,
  /// Debt remaining after the requested question.
  pub still_owed: usize,
}

/// Build a dry-run report without asking the model.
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

/// Ask one question of each eligible keeper; excluding questions are rejected.
///
/// `all` re-asks keepers that already have an answer.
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

  // Process oldest first; the answer key provides the resume marker.
  let queue = Mutex::new(VecDeque::from(targets));
  let done = AtomicUsize::new(0);
  let answered = AtomicUsize::new(0);
  let unchanged = AtomicUsize::new(0);
  let already = AtomicUsize::new(0);
  let unreadable = AtomicUsize::new(0);
  let lost = AtomicUsize::new(0);
  let failed = AtomicUsize::new(0);
  // Stop taking new work after repeated endpoint failures.
  let stop = AtomicBool::new(false);
  let beat = Beat::of_total("backfilling", total);

  // Count every reply as endpoint evidence, not only newly written answers.
  let replies = || {
    answered.load(Ordering::Relaxed)
      + unchanged.load(Ordering::Relaxed)
      + lost.load(Ordering::Relaxed)
  };

  // Always run at least one worker.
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
          // One failure does not stop the other requests.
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
  // Stop only on an unanswered-failure streak with work still queued.
  report.stopped = describe::give_up(replies(), report.failed)
    && done.load(Ordering::Relaxed) < total;
  report.still_owed = current_debt(manifest)?;
  Ok(report)
}

/// Refuse questions that would require placement changes; ingest must decide them.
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

/// Count remaining question debt with one question treated as settled.
///
/// Keepers with no answers still owe every other question.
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

/// Ask one question, merge its answer, rewrite the packet, then update the row.
///
/// The packet goes first so rebuild can recover the answer. If `ans` is dropped for
/// space, the row may retain it while the file does not; the warning makes that
/// disagreement visible and the next ingest retries it.
fn one(
  manifest: &Manifest,
  judge: &dyn Judge,
  question: &'static Question,
  all: bool,
  target: &BackfillTarget,
) -> Result<Took> {
  // Parse stored answers before spending a request.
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
  // `--all` re-asks even when the answer is already stored.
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
  // Merge answers into the packet while preserving its other fields.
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
  // Avoid rewriting unchanged answers, including the file's mtime.
  if stamped == jpeg
    && target.answers.as_deref() == Some(merged.as_str())
  {
    return Ok(Took::Unchanged);
  }
  provenance::write_stamped(path, &stamped)
    .with_context(|| format!("replacing {}", target.out_path))?;

  // Record the new output size before answers; size-write failures are nonfatal.
  if let Err(error) =
    manifest.set_out_bytes(&target.src_path, stamped.len() as i64)
  {
    eprintln!(
      "could not record the new size of {}: {error:#}",
      target.out_path
    );
  }
  // Update answers last in case the row disappeared during the request.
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

/// Overlay `fresh` answers on `stored`, preserving every other probability.
///
/// Malformed model replies are errors, not silently dropped answers.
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
