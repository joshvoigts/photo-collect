//! The two models, and the one kind of thing either of them is shown.
//!
//! `[model]` and `[describe]` are two config sections because they are two models.
//! The first is asked sixteen yes/no questions and reads a calibrated probability
//! off one token — zero generated tokens per photo, and no way to say anything that
//! is not one of those sixteen. The second is a vision-language model with a
//! generative head, served on the ordinary OpenAI-compatible
//! `/v1/chat/completions`. So this module holds *two* traits rather than one: a
//! judge generates nothing and a writer decides nothing, and no call site needs
//! both. Neither one is an authority either way — a judge's answers become a folder
//! through [`decide::classify`], and a writer's become two columns on a row that is
//! already placed.
//!
//! [`Prompt`] is where "the models never see provenance" stops being a habit. It
//! used to be true because two request builders each remembered to call
//! [`provenance::strip_app1`]. Now a `Prompt` can only be built out of a JPEG by a
//! constructor that takes the packet off first, so there is no value to hand a
//! request that *has* a stamped photo in it. What the tests below assert on is the
//! bytes that reach the socket rather than the bytes a builder was supposed to
//! sanitize.
//!
//! The promise is exactly as wide as the packet: `strip_app1` removes the
//! `Exif\0\0` APP1 this tool writes and leaves any other segment — a camera's or a
//! DAM's XMP — alone. Nothing in a photo this program sends carries one, because
//! every JPEG a model sees came out of `encode`'s clean JFIF header. Should an
//! encoder or a `restamp` ever learn to carry somebody else's metadata, that
//! sentence stops being true and the stripping has to widen with it.
//!
//! Two implementations of each trait exist in total: [`Http`], which is what ships,
//! and the `#[cfg(test)]` fakes at the bottom of this file — which is what every
//! decision a test has an opinion about rests on, with no server, no port, and no
//! sandbox that allows `bind`.

use crate::config::Describe;
use crate::decide::{self, Answers, Question};
use crate::provenance;
use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::time::Duration;
use ureq::Agent;

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// What one caption may write back into the manifest.
///
/// A description is 15 to 25 words and a landmark is three, so this is room for
/// both with a model that likes full stops — and a ceiling on what one runaway
/// generation can write. Past it the reply is truncated, fails to parse, and is
/// counted as a failure rather than stored.
const CAPTION_TOKENS: u32 = 128;

/// What one session label may write back. Six words, with room for a model that
/// dresses them up, and the same ceiling on one generation as a caption.
const LABEL_TOKENS: u32 = 40;

/// A photo, plus whatever words go with it: the whole of what a model is shown.
///
/// Nothing else can be put in front of a model — which is the point. A provenance
/// packet is the one thing in this tool that must never leave the machine, and it
/// travels *inside* the JPEGs this program writes, so the request type takes the
/// packet off in its constructor rather than trusting a caller to. That covers the
/// caption pass in particular, whose bytes come off `out_path`: a stamped file is
/// exactly what is sitting there, and a request built from it would carry a source
/// path and hand the model its own previous answer to copy.
pub struct Prompt {
  /// Already stripped of any `Exif\0\0` APP1. Owned, so a prompt outlives the
  /// buffer it was made from — a worker builds one and hands it across a trait
  /// object, and the `Cow` `strip_app1` returns would not survive that.
  image: Option<Vec<u8>>,
  instruction: String,
  /// Ceiling on what one generation may answer with. Part of the prompt because
  /// it is a property of the question: a label is six words and a caption is a
  /// sentence, and the same model answers both.
  tokens: u32,
  /// What a retry line calls this request, so "model request failed" and "caption
  /// request failed" stay tellable apart in a log that interleaves them.
  what: &'static str,
  /// Which questions this request asks, in the order they are sent, and the list
  /// the reply is read back against. Usually all of [`decide::QUESTIONS`]; one
  /// out of it for a pass revisiting a photo that already answered the rest
  /// ([`Prompt::asking_one`], [`crate::backfill`]).
  ///
  /// Empty for the two prompts a *writer* answers: a caption and a session label
  /// generate, they are not asked a question, and this field never reaches the
  /// body they are built into.
  asking: &'static [Question],
}

impl Prompt {
  /// A photo and nothing else: what the decision model is shown. The sixteen
  /// questions *are* the ask, and they are `decide`'s to render, not the
  /// transport's, so there is no instruction carried here.
  pub fn photo(jpeg: &[u8]) -> Result<Self> {
    Ok(Self {
      image: Some(bare(jpeg)?),
      instruction: String::new(),
      tokens: 0,
      what: "model",
      asking: &decide::QUESTIONS,
    })
  }

  /// A photo and exactly one question about it.
  ///
  /// For the case where a photo has already been decided and one question has
  /// joined the set since: the picture is re-shown, one number comes back, and the
  /// reply is complete rather than missing every other answer. Cheaper than the full
  /// ask only in the words it sends — the picture is prefilled either way, so a
  /// single question costs about what the whole set does — which is why this exists
  /// for *one* photo at a time rather than as a way to spread a decision out.
  pub fn asking_one(
    question: &'static Question,
    jpeg: &[u8],
  ) -> Result<Self> {
    Ok(Self {
      image: Some(bare(jpeg)?),
      instruction: String::new(),
      tokens: 0,
      what: "backfill",
      asking: std::slice::from_ref(question),
    })
  }

  /// A photo and the words that say what to write about it.
  pub fn image(instruction: &str, jpeg: &[u8]) -> Result<Self> {
    Ok(Self {
      image: Some(bare(jpeg)?),
      instruction: instruction.to_string(),
      tokens: CAPTION_TOKENS,
      what: "caption",
      // A writer is told something, not asked anything.
      asking: &[],
    })
  }

  /// Words and no photo: what the naming pass is shown. The frames were already
  /// looked at, by the pass that wrote the captions a brief quotes, which is what
  /// makes naming cheap enough to run over a whole library.
  pub fn text(instruction: impl Into<String>) -> Self {
    Self {
      image: None,
      instruction: instruction.into(),
      tokens: LABEL_TOKENS,
      what: "label",
      asking: &[],
    }
  }

  /// The photo, packet-free, or `None` for a text-only ask.
  pub fn jpeg(&self) -> Option<&[u8]> {
    self.image.as_deref()
  }

  /// The words: the caption prompt, or a session's brief. Empty for a photo the
  /// decision model is asked about on its own.
  pub fn instruction(&self) -> &str {
    &self.instruction
  }

  /// A base64 data URL, which is the only way a JPEG reaches a server on another
  /// box: a path is not something it can open.
  fn data_url(jpeg: &[u8]) -> String {
    format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg))
  }
}

/// The JPEG a request may be built out of: the same bytes, with no provenance.
fn bare(jpeg: &[u8]) -> Result<Vec<u8>> {
  Ok(
    provenance::strip_app1(jpeg)
      .context("stripping provenance from a model request")?
      .into_owned(),
  )
}

/// Ask about a photo. Answered with probabilities, never with prose.
///
/// `Send + Sync` because one judge is shared by every worker of a run rather than
/// cloned per thread: the answers are a property of the photo, so there is nothing
/// a second client would need to hold for itself.
pub trait Judge: Send + Sync {
  fn ask(&self, prompt: &Prompt) -> Result<Answers>;
}

/// Write about a photo, or about what a run already knows of one. Answered with
/// prose, never with a decision.
pub trait Writer: Send + Sync {
  fn say(&self, prompt: &Prompt) -> Result<String>;
}

/// One `llama-server` (or anything else speaking its protocol), named by the
/// config section that points at it.
///
/// The same type implements both traits, and a run holds two of them: `Http` is
/// what `[model]` and `[describe]` already say they are. The two differ in how
/// they were built — see [`Http::deciding`] and [`Http::writing`] — because what
/// they are willing to wait for is a fact about generating versus reading.
pub struct Http {
  agent: Agent,
  url: String,
  name: String,
}

impl Http {
  /// The decision model's transport. A decision request generates nothing, so the
  /// patience here is a stalled box, not a long answer.
  ///
  /// A body timeout as well as a connect one: without it one inference server that
  /// stops mid-reply parks a worker forever. Statuses are turned into errors by
  /// [`post_json`] so the server's own text reaches the operator.
  pub fn deciding(url: &str, name: &str) -> Self {
    Self::new(url, name, 60, 300)
  }

  /// The writing model's transport, shared by both passes that use it — captions
  /// over the keepers and labels over the sessions.
  ///
  /// Patient because everything this one does generates: a caption is tens of
  /// tokens, and with `[describe].workers` requests sharing one inference slot a
  /// request waits behind its neighbours before it starts. A session label is a
  /// short generation, and short requests still queue behind long ones on the same
  /// server, so it inherits the same patience rather than carrying its own.
  ///
  /// Private, and [`Http::wanted`] the only way to one: a pass that needs this model
  /// has to say which setting needs it, or the error it produces on a machine with no
  /// `[describe].url` tells nobody what to edit.
  fn writing(url: &str, name: &str) -> Self {
    Self::new(url, name, 120, 900)
  }

  /// The writing model, if this run needs one — or the reason it cannot have it.
  ///
  /// Two settings ask for a model that can generate: `[describe].enabled`, and
  /// `[occasions].name`. Both are opt-in precisely because of what they cost, and
  /// neither works with `[model].url`, which is a d1-2B that reads probabilities and
  /// has no generative head to answer with. So the check is one function called by
  /// both commands that can reach either pass — `ingest` and `rebuild` — rather than
  /// two copies that agree until one of them is edited.
  ///
  /// `wanted_by` names what is asking, in the spelling the operator typed or the key
  /// they set, because the missing line is in a *different* section: being told
  /// "`[occasions].name` needs `[describe].url`" is the fix, and being told "no model
  /// configured" is a search. Everything on the `&[..]` is named when several ask at
  /// once, since one of them being satisfied does not answer the other.
  ///
  /// `wanted_by` empty is `Ok(None)`, and that is the ordinary library: nothing is
  /// captioned and nothing is named unless a setting says so. A dry run belongs here
  /// too — it asks nothing of anybody, so it has nothing to require, and pricing a
  /// library before a server is standing up is the first thing anyone does with it.
  pub fn wanted(
    cfg: &Describe,
    wanted_by: &[&str],
  ) -> Result<Option<Self>> {
    if wanted_by.is_empty() {
      return Ok(None);
    }
    let url = cfg.url.as_deref().ok_or_else(|| {
      anyhow!(
        "{} need{} a vision-language model: set [describe].url (it is a \
         different model from [model].url, which cannot write)",
        wanted_by.join(" and "),
        if wanted_by.len() == 1 { "s" } else { "" },
      )
    })?;
    Ok(Some(Self::writing(url, &cfg.name)))
  }

  fn new(
    url: &str,
    name: &str,
    send_body: u64,
    receive: u64,
  ) -> Self {
    Self {
      agent: Agent::new_with_config(
        Agent::config_builder()
          .http_status_as_error(false)
          .timeout_connect(Some(Duration::from_secs(15)))
          .timeout_send_body(Some(Duration::from_secs(send_body)))
          .timeout_recv_response(Some(Duration::from_secs(receive)))
          .timeout_recv_body(Some(Duration::from_secs(receive)))
          .build(),
      ),
      url: url.to_string(),
      name: name.to_string(),
    }
  }
}

impl Judge for Http {
  /// One request, one read per question, zero output tokens.
  ///
  /// The reply is read against the questions *this prompt sent*, so a request that
  /// carried one question is answered in full by one answer rather than reported as
  /// missing every answer it never asked for.
  fn ask(&self, prompt: &Prompt) -> Result<Answers> {
    let body = systemone_body(&self.name, prompt)?;
    let resp = post_json(
      &self.agent,
      &self.url,
      "systemone",
      &body,
      prompt.what,
    )?;
    decide::parse_answers(&resp, prompt.asking)
  }
}

impl Writer for Http {
  /// One request, one generated answer back. The reply's text and nothing else:
  /// what it *means* — a caption's two lines, a session's six words — belongs to
  /// whoever asked, and parsing it is not this module's business.
  fn say(&self, prompt: &Prompt) -> Result<String> {
    let body = chat_body(&self.name, prompt);
    let resp = post_json(
      &self.agent,
      &self.url,
      "chat/completions",
      &body,
      prompt.what,
    )?;
    content(&resp).ok_or_else(|| {
      anyhow!(
        "response has no message content: {}",
        decide::brief(&resp)
      )
    })
  }
}

/// The body sent to `/v1/systemone`, built apart from the request so its shape can
/// be asserted — a wrong part name is a 400 on every single photo.
///
/// The bytes in it are the bytes [`Prompt`] was built from, which is the whole
/// reason the stripping is not here: this function has nothing to forget.
fn systemone_body(model: &str, prompt: &Prompt) -> Result<Value> {
  let jpeg = prompt.jpeg().ok_or_else(|| {
    anyhow!(
      "the decision model is asked about a photo, and this prompt carries \
       only words"
    )
  })?;
  Ok(json!({
    // Required by llama-server's OpenAI-compatible layer, which rejects a
    // request without it even though the value is never used.
    "model": model,
    // `lfm2-d1` — the architecture d1-2B serves as — is the one the endpoint
    // allows a null state for: the image is the whole state.
    "state": null,
    "images": [Prompt::data_url(jpeg)],
    "questions": decide::render(prompt.asking),
  }))
}

/// The body sent to `/v1/chat/completions`, built apart from the request so the
/// shape can be asserted: a wrong part name or an image in the wrong place is a
/// 400 on every single photo, which is the class of mistake that should not have
/// to be discovered by a run.
///
/// One builder covers both asks that go to it. A caption is typed content parts
/// with the image *before* the text that refers to it, which is llama.cpp's
/// multimodal format; a session label is text and no image, and so a plain string.
fn chat_body(model: &str, prompt: &Prompt) -> Value {
  let content = match prompt.jpeg() {
    Some(jpeg) => json!([
      {
        "type": "image_url",
        "image_url": { "url": Prompt::data_url(jpeg) },
      },
      { "type": "text", "text": prompt.instruction() },
    ]),
    None => Value::String(prompt.instruction().to_string()),
  };
  json!({
    // Required by llama-server's OpenAI-compatible layer, like the decision
    // request's: a server that routes on the field 404s a name it is not
    // serving.
    "model": model,
    // Greedy. Both prompts are consts and the sampling is not random either, so
    // the same input gives the same answer: that is what makes a re-run a diff
    // rather than a fresh roll each time. Liquid's own guidance for the VL
    // models is temperature 0.1, which is this behaviour with the dice left in.
    "temperature": 0.0,
    "max_tokens": prompt.tokens,
    "stream": false,
    "messages": [{ "role": "user", "content": content }],
  })
}

/// The reply's text. Usually a string; some OpenAI-compatible servers hand back
/// the content parts array instead, and joining them is three lines rather than a
/// photo that looks like it cannot be captioned.
fn content(resp: &Value) -> Option<String> {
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

/// How many times to ask one model one thing before giving up on it.
const ATTEMPTS: u32 = 3;

/// A failed attempt: what to show the operator, and whether asking again could
/// plausibly help.
struct Failure {
  message: String,
  worth_retrying: bool,
}

/// One request is one read per question, so a retry is cheap and a dropped photo
/// is not. A 4xx is our payload's fault and will fail identically, so only
/// trouble (no answer at all), 429 and 5xx are worth another go.
fn retryable(status: Option<u16>) -> bool {
  match status {
    None => true,
    Some(429) => true,
    Some(status) => (500..600).contains(&status),
  }
}

fn retry_now(err: &str, attempt: u32, what: &str) {
  eprintln!(
    "{what} request failed (attempt {attempt}/{ATTEMPTS}): {err}; retrying"
  );
  std::thread::sleep(Duration::from_secs(u64::from(attempt)));
}

/// The status is read here rather than by ureq's `http_status_as_error`, which
/// reports the bare code: when the server rejects a photo it says why in the
/// body ("image too large", "unknown question"), and that sentence is the only
/// thing that makes a per-photo error actionable.
fn post(
  agent: &Agent,
  endpoint: &str,
  body: &Value,
) -> Result<Value, Failure> {
  let transport = |e: ureq::Error| Failure {
    message: e.to_string(),
    worth_retrying: retryable(None),
  };
  let mut resp =
    agent.post(endpoint).send_json(body).map_err(transport)?;
  let status = resp.status().as_u16();
  if status >= 400 {
    let detail = resp.body_mut().read_to_string().unwrap_or_default();
    let detail = detail.trim();
    let mut shown: String = detail.chars().take(400).collect();
    if detail.chars().count() > 400 {
      shown.push('…');
    }
    let message = if shown.is_empty() {
      format!("http status: {status}")
    } else {
      format!("http status: {status}: {shown}")
    };
    return Err(Failure {
      message,
      worth_retrying: retryable(Some(status)),
    });
  }
  // Only a 2xx body reaches here, so a failure is a truncated read rather
  // than a rejected request.
  resp.body_mut().read_json::<Value>().map_err(transport)
}

/// `[model].url` and `[describe].url` are the server's base URL, but pasting
/// llama-server's OpenAI-compatible `/v1` prefix along with it is an easy mistake
/// and a costly one: every photo in the run comes back 404, because the path
/// built here is `{base}/v1/{path}`. Accepting both spellings costs three lines,
/// and both endpoints (`systemone` for the decision model, `chat/completions` for
/// the one that writes) go through it, so neither can forget to.
pub(crate) fn endpoint(url: &str, path: &str) -> String {
  let mut base = url.trim_end_matches('/');
  while let Some(stripped) = base.strip_suffix("/v1") {
    base = stripped;
  }
  format!("{base}/v1/{path}")
}

/// POST one JSON body and read one JSON reply, with the retry policy: trouble
/// (no answer at all), 429 and 5xx are tried up to `ATTEMPTS` times, a 4xx is our
/// payload's fault and will fail identically, so the operator hears about it once
/// per photo instead of three times.
///
/// Shared by both models on purpose. The retry rule is a fact about HTTP and a
/// stalled inference box, not a fact about decision-making versus captioning, and
/// the two runs are otherwise slow enough that a divergent policy would go unseen
/// for a library's worth of photos. `what` labels the retry line, so "model
/// request failed" and "caption request failed" stay tellable apart in a log that
/// interleaves them.
fn post_json(
  agent: &Agent,
  url: &str,
  path: &str,
  body: &Value,
  what: &str,
) -> Result<Value> {
  let endpoint = endpoint(url, path);
  let mut attempt = 1u32;
  loop {
    match post(agent, &endpoint, body) {
      Ok(v) => return Ok(v),
      Err(f) if attempt < ATTEMPTS && f.worth_retrying => {
        retry_now(&f.message, attempt, what);
        attempt += 1;
      }
      Err(f) => {
        return Err(
          anyhow!(f.message).context(format!("POST {endpoint}")),
        )
      }
    }
  }
}

/// The two fakes every test in this crate speaks to instead of a server.
///
/// A closure each, because what makes a test worth reading is the script in it —
/// this photo is a blur, this session is called `birthday party` — and the
/// bookkeeping a scenario needs is the scenario's own. The traits are the point:
/// the pipeline cannot tell a fake from `Http`, so what a test drives is the code
/// that ships, not a shim written for the test.
#[cfg(test)]
pub(crate) struct FakeJudge<F>(pub(crate) F);

#[cfg(test)]
impl<F: Fn(&[u8]) -> Result<Answers> + Send + Sync> Judge
  for FakeJudge<F>
{
  /// The photo, packet-free — the same thing `Http` is handed, which is the whole
  /// reason a fake can stand in for it.
  fn ask(&self, prompt: &Prompt) -> Result<Answers> {
    (self.0)(prompt.jpeg().unwrap_or_default())
  }
}

/// See [`FakeJudge`].
///
/// This one numbers the asks, because the naming pass's interesting failure is
/// *which* request went wrong: a dead endpoint is eight refusals in a row with
/// nothing written between them, and one bad session among nineteen is not.
#[cfg(test)]
pub(crate) struct FakeWriter<F> {
  /// `(which call, what it was shown) -> the reply`.
  pub(crate) answer: F,
  asked: AtomicUsize,
}

#[cfg(test)]
impl<F: Fn(usize, &Prompt) -> Result<String> + Send + Sync>
  FakeWriter<F>
{
  pub(crate) fn new(answer: F) -> Self {
    Self {
      answer,
      asked: AtomicUsize::new(0),
    }
  }

  /// How many asks came through. This is how a test proves a photo or a session
  /// never reached a model at all.
  pub(crate) fn asked(&self) -> usize {
    self.asked.load(Ordering::Relaxed)
  }
}

#[cfg(test)]
impl<F: Fn(usize, &Prompt) -> Result<String> + Send + Sync> Writer
  for FakeWriter<F>
{
  fn say(&self, prompt: &Prompt) -> Result<String> {
    let n = self.asked.fetch_add(1, Ordering::Relaxed);
    (self.answer)(n, prompt)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::decide::QUESTIONS;
  use crate::provenance::{self, Identity};
  use base64::engine::general_purpose::STANDARD;

  /// A stamped JPEG: what is sitting in `final/`, and what must never reach a
  /// server.
  fn stamped() -> (Vec<u8>, Vec<u8>) {
    let prov = provenance::Provenance {
      sha256: Some("a".repeat(64)),
      taken: Some("20240714-143022".into()),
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
    assert_ne!(stamped, unstamped, "it does have a packet");
    (stamped, unstamped)
  }

  /// The preamble's invariant, stated once, for both models: a `Prompt` cannot
  /// hold a packet, so no request can carry one. This is the assertion standing
  /// between a config change and thirty thousand source paths leaving the machine
  /// — and between a recaptioning and a model handed its own last answer to
  /// copy.
  #[test]
  fn a_prompt_cannot_be_built_out_of_a_stamped_jpeg() {
    let (stamped, unstamped) = stamped();
    let marker = b"Exif\0\0";
    for prompt in [
      Prompt::photo(&stamped).unwrap(),
      Prompt::image("describe it", &stamped).unwrap(),
    ] {
      let sent = prompt.jpeg().expect("the photo it was given");
      assert_eq!(
        sent, unstamped,
        "exactly the photo, and only the photo"
      );
      assert!(
        !sent.windows(marker.len()).any(|w| w == marker),
        "and nothing else's, either"
      );
    }
  }

  /// The shape `/v1/systemone` needs, asserted rather than discovered by paying
  /// for a run to find it.
  #[test]
  fn the_decision_body_carries_the_photo_and_every_question() {
    let jpeg = provenance::fake_jpeg();
    let prompt = Prompt::photo(&jpeg).unwrap();
    let body = systemone_body("d1-2B", &prompt).unwrap();
    assert_eq!(body["model"], "d1-2B");
    // The image is the whole state, which is the one shape d1-2B answers.
    assert!(body["state"].is_null());
    let data = body["images"][0]
      .as_str()
      .expect("one image")
      .strip_prefix("data:image/jpeg;base64,")
      .expect("a data url")
      .to_string();
    assert_eq!(STANDARD.decode(data).unwrap(), jpeg);
    // Every question in the set, and each with the criteria that pin down what yes
    // means.
    let questions = body["questions"].as_object().unwrap();
    assert_eq!(questions.len(), QUESTIONS.len());
    for q in QUESTIONS.iter() {
      let asked = &questions[q.id];
      assert_eq!(asked["type"], "noul");
      assert_eq!(asked["instructions"], q.ask);
      assert_eq!(asked["criteria"]["true"], q.yes);
      assert_eq!(asked["criteria"]["false"], q.no);
    }
  }

  /// The shape of a revisit: one question sent, one answer awaited.
  ///
  /// This is what lets a migration ask about a photo it already decided. Read
  /// against the whole set, a reply holding one answer is a server failure — so the
  /// request and the read have to be keyed to the same slice, and that slice is what
  /// a `Prompt` carries rather than what the transport assumes.
  #[test]
  fn one_question_is_a_whole_request() {
    let jpeg = provenance::fake_jpeg();
    let question =
      decide::find("golden_hour").expect("golden_hour is a question");
    let prompt = Prompt::asking_one(question, &jpeg).unwrap();
    let body = systemone_body("d1-2B", &prompt).unwrap();
    let questions = body["questions"].as_object().unwrap();
    assert_eq!(questions.len(), 1, "and not the rest of the set");
    assert_eq!(
      questions["golden_hour"]["instructions"],
      question.ask
    );
    assert_eq!(
      questions["golden_hour"]["criteria"]["true"],
      question.yes
    );
    // The photo is the photo, and packet-free as ever: what a backfill hands in is a
    // stamped keeper read out of `final/`, which is the one file that must not leave.
    let marker = b"Exif\0\0";
    let sent = prompt.jpeg().expect("the photo");
    assert!(
      !sent.windows(marker.len()).any(|w| w == marker),
      "the request carries no provenance"
    );
    // And a reply with only this answer in it is a complete reply.
    let resp =
      json!({ "answers": { "golden_hour": { "noul": 0.75 } } });
    let answers =
      decide::parse_answers(&resp, prompt.asking).unwrap();
    assert_eq!(answers.to_json(), r#"{"golden_hour":0.75}"#);
  }

  /// What the request has to get right for llama.cpp's multimodal endpoint, and
  /// what it has to get wrong for every photo in the run to fail: the image
  /// travels as a data URL, and it goes before the text that refers to it.
  #[test]
  fn the_caption_body_puts_the_image_before_the_question() {
    let jpeg = provenance::fake_jpeg();
    let prompt = Prompt::image("describe it", &jpeg).unwrap();
    let body = chat_body("lfm-vl", &prompt);
    assert_eq!(body["model"], "lfm-vl");
    let parts = body["messages"][0]["content"]
      .as_array()
      .expect("typed content parts")
      .clone();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["type"], "image_url");
    let want =
      format!("data:image/jpeg;base64,{}", STANDARD.encode(&jpeg));
    let got = parts[0]["image_url"]["url"]
      .as_str()
      .expect("a data url the server can decode");
    // The JPEG itself, inline: a path is not something a server on another box
    // can read.
    assert_eq!(got, want);
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(parts[1]["text"], "describe it");
    // Greedy, and bounded: both of these are what make a caption comparable
    // between runs instead of a fresh roll each time.
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["max_tokens"], CAPTION_TOKENS);
    assert_eq!(body["stream"], false);
  }

  /// A session label is the same endpoint with no image, which is the whole
  /// reason naming a library costs a sentence rather than three hundred
  /// photographs: the frames were looked at by the pass that wrote the captions
  /// the brief quotes.
  #[test]
  fn the_label_body_carries_the_name_and_no_image() {
    let body =
      chat_body("lfm-vl", &Prompt::text("the finished brief"));
    assert_eq!(body["model"], "lfm-vl");
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["max_tokens"], LABEL_TOKENS);
    assert_eq!(body["stream"], false);
    assert_eq!(body["messages"][0]["role"], "user");
    // Text, not the caption step's typed content parts: naming reads the
    // library, and an image here would be the whole cost of the step.
    assert_eq!(body["messages"][0]["content"], "the finished brief");
    assert!(
      body["messages"][0]["content"].as_array().is_none(),
      "no multimodal parts: a label costs one short text generation"
    );
  }

  /// A prompt that asks for words alone cannot be sent to the model that answers
  /// in probabilities, and says so rather than posting an empty image list.
  #[test]
  fn a_judge_is_not_asked_about_a_prompt_with_no_photo() {
    let err =
      systemone_body("d1-2B", &Prompt::text("name this afternoon"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("only words"), "{err}");
  }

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

  #[test]
  fn endpoint_accepts_a_base_url_or_a_v1_url() {
    assert_eq!(
      endpoint("http://192.0.2.50:8080", "systemone"),
      "http://192.0.2.50:8080/v1/systemone"
    );
    assert_eq!(
      endpoint("http://localhost:8080/v1/", "systemone"),
      "http://localhost:8080/v1/systemone"
    );
    // The captioner is a second endpoint on the same base, and the trailing
    // `/v1` mistake is made per URL the operator pastes, not per endpoint.
    assert_eq!(
      endpoint("http://localhost:8080/v1", "chat/completions"),
      "http://localhost:8080/v1/chat/completions"
    );
  }

  /// The writing model is wanted by two settings, and the answer is either "nobody
  /// is needed", "here is a client", or an error naming the setting that is short of
  /// a URL — which is the whole reason the three live in one function.
  #[test]
  fn a_writer_is_unasked_for_wanted_or_refused_by_name() {
    // `Http` holds an agent rather than a `Debug`-able value, so the refusal is
    // taken out of the `Result` by `.err()` rather than by `unwrap_err`.
    let refused = |asked: &[&str]| {
      Http::wanted(&Describe::default(), asked)
        .err()
        .expect("no [describe].url, so a refusal is the only answer")
        .to_string()
    };
    assert!(
      Http::wanted(&Describe::default(), &[])
        .unwrap()
        .is_none(),
      "an ordinary library wants nothing, which is the one answer that is not an \
       error"
    );
    for asked in ["[describe].enabled", "[occasions].name"] {
      let err = refused(&[asked]);
      assert!(err.contains(asked), "{err}");
      assert!(err.contains("[describe].url"), "{err}");
      assert!(err.contains(" needs "), "{err}");
      assert!(err.ends_with("cannot write)"), "{err}");
    }
    // Both asking, one refusal naming both: satisfying one key does not answer
    // the other, and an error quoting only the first sends a person away with a
    // run that still fails on the second.
    let err = refused(&["[describe].enabled", "[occasions].name"]);
    assert!(
      err.contains("[describe].enabled and [occasions].name"),
      "{err}"
    );
    assert!(err.contains(" need "), "{err}");

    let set = Describe {
      url: Some("http://127.0.0.1:8080".into()),
      ..Default::default()
    };
    assert!(Http::wanted(&set, &["[describe].enabled"])
      .unwrap()
      .is_some());
  }

  #[test]
  fn only_trouble_is_worth_retrying() {
    assert!(retryable(None));
    assert!(retryable(Some(429)));
    assert!(retryable(Some(503)));
    assert!(!retryable(Some(400)));
    assert!(!retryable(Some(404)));
  }
}
