//! Model traits and the sanitized image prompt sent to them.
//!
//! See [the model notes](../docs/internals.md#model).

use crate::config::{Describe, DEFAULT_MAX_TOKENS};
use crate::decide::{self, Answers, Question};
use crate::provenance;
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::time::Duration;
use ureq::Agent;

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// Previous answer and refusal shown on a retry.
#[derive(Clone)]
struct Pushback {
  said: String,
  why: String,
}

/// Sanitized photo and instructions for one model request.
pub struct Prompt {
  /// Owned JPEG bytes without the provenance APP1 segment.
  image: Option<Vec<u8>>,
  instruction: String,
  /// Previous answer and reason when retrying a generation.
  pushed: Option<Pushback>,
  /// Request kind used in log messages.
  what: &'static str,
  /// Questions sent and parsed for this request.
  asking: &'static [Question],
}

impl Prompt {
  /// Build a decision request for one JPEG.
  pub fn photo(jpeg: &[u8]) -> Result<Self> {
    Ok(Self {
      image: Some(bare(jpeg)?),
      instruction: String::new(),
      pushed: None,
      what: "model",
      asking: &decide::QUESTIONS,
    })
  }

  /// Build a request for exactly one question.
  pub fn asking_one(
    question: &'static Question,
    jpeg: &[u8],
  ) -> Result<Self> {
    Ok(Self {
      image: Some(bare(jpeg)?),
      instruction: String::new(),
      pushed: None,
      what: "backfill",
      asking: std::slice::from_ref(question),
    })
  }

  /// Build a generation request for one JPEG.
  pub fn image(instruction: &str, jpeg: &[u8]) -> Result<Self> {
    Ok(Self {
      image: Some(bare(jpeg)?),
      instruction: instruction.to_string(),
      pushed: None,
      what: "caption",
      // A writer is told something, not asked anything.
      asking: &[],
    })
  }

  /// Build a text-only generation request.
  pub fn text(instruction: impl Into<String>) -> Self {
    Self {
      image: None,
      instruction: instruction.into(),
      pushed: None,
      what: "label",
      asking: &[],
    }
  }

  /// Retry with the previous answer and refusal included.
  fn pushed_back(&self, said: &str, why: String) -> Self {
    Self {
      image: self.image.clone(),
      instruction: self.instruction.clone(),
      pushed: Some(Pushback {
        said: said.to_string(),
        why,
      }),
      what: self.what,
      asking: self.asking,
    }
  }

  /// Packet-free JPEG, or `None` for a text-only request.
  pub fn jpeg(&self) -> Option<&[u8]> {
    self.image.as_deref()
  }

  /// Caption prompt or occasion brief; empty for decision-only requests.
  pub fn instruction(&self) -> &str {
    &self.instruction
  }

  /// Encode a JPEG as a data URL.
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

/// Ask a decision question and return probabilities.
pub trait Judge: Send + Sync {
  fn ask(&self, prompt: &Prompt) -> Result<Answers>;
}

/// Generate text for a photo or text-only prompt.
pub trait Writer: Send + Sync {
  fn say(&self, prompt: &Prompt) -> Result<String>;
}

/// HTTP transport for either model protocol.
pub struct Http {
  agent: Agent,
  url: String,
  name: String,
  /// Generation ceiling for writing requests.
  max_tokens: u32,
}

impl Http {
  /// Build the decision-model transport.
  pub fn deciding(url: &str, name: &str) -> Self {
    // Judges use the default generation ceiling.
    Self::new(url, name, 60, 300, DEFAULT_MAX_TOKENS)
  }

  /// Build the generation-model transport.
  fn writing(url: &str, name: &str, max_tokens: u32) -> Self {
    Self::new(url, name, 120, 900, max_tokens)
  }

  /// Build a writer when captions or occasion naming requires one.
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
    Ok(Some(Self::writing(url, &cfg.name, cfg.max_tokens)))
  }

  fn new(
    url: &str,
    name: &str,
    send_body: u64,
    receive: u64,
    max_tokens: u32,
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
      max_tokens,
    }
  }
}

impl Judge for Http {
  /// Send one decision request and parse its answers.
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
  /// Send one generation request and validate its response.
  fn say(&self, prompt: &Prompt) -> Result<String> {
    let body = chat_body(&self.name, prompt, self.max_tokens);
    let resp = post_json(
      &self.agent,
      &self.url,
      "chat/completions",
      &body,
      prompt.what,
    )?;
    // Distinguish missing, empty, and truncated content.
    let text = content(&resp).unwrap_or_default();
    if text.trim().is_empty() {
      bail!(
        "{}: {}",
        if resp["choices"][0]["message"].get("content").is_some() {
          "the model generated no words"
        } else {
          "response has no message content"
        },
        stopped_short(&self.name, &resp)
      );
    }
    if is_cut_short(&resp) {
      bail!(
        "the model's answer stopped mid-sentence: {}",
        stopped_short(&self.name, &resp)
      );
    }
    Ok(text)
  }
}

/// Whether the response ended at the token limit.
fn is_cut_short(resp: &Value) -> bool {
  resp["choices"][0]["finish_reason"].as_str() == Some("length")
}

/// Explain an empty or truncated response using response metadata.
fn stopped_short(asked: &str, resp: &Value) -> String {
  let message = &resp["choices"][0]["message"];
  let written = content(resp)
    .map(|text| text.trim().chars().count())
    .unwrap_or_default();
  let thought = message["reasoning_content"]
    .as_str()
    .or_else(|| message["reasoning"].as_str())
    .unwrap_or_default();
  let made = resp["usage"]["completion_tokens"].as_u64();
  let finish =
    resp["choices"][0]["finish_reason"].as_str().unwrap_or("");
  let served = resp["model"].as_str().unwrap_or("");
  let mut said = Vec::new();
  for (key, value) in [
    ("prompt", resp["usage"]["prompt_tokens"].as_u64()),
    ("completion", made),
  ] {
    if let Some(n) = value {
      said.push(format!("{key}={n}"));
    }
  }
  if !finish.is_empty() {
    said.push(format!("finish_reason={finish}"));
  }
  if !served.is_empty() && served != asked {
    said.push(format!("asked \"{asked}\", answered \"{served}\""));
  }
  let why = if written > 0 {
    "it stopped at a ceiling rather than at the end of the sentence, so \
     this photo or occasion keeps its NULL instead of storing half an answer \
     — raise [describe].max_tokens if the model thinks that long, and turn \
     reasoning off on the server if it is looping"
  } else if !thought.trim().is_empty() {
    said.push(format!(
      "{} characters of thinking came back in reasoning_content",
      thought.trim().chars().count()
    ));
    "the budget went on thinking and the answer never started"
  } else if made.is_none() {
    "the server reported no token counts and no answer, so nothing here can \
     say which of them ran out — what it did send is quoted"
  } else if made == Some(0) && finish == "length" {
    "it ran out of room before the first word: the picture and the prompt \
     filled the server's -c"
  } else if made == Some(0) {
    "it stopped without writing a token, which is what a model that cannot \
     write answers with — check [describe].url is not [model].url, and that \
     llama-server was started with --jinja"
  } else {
    "it generated words and put none of them in content, which is a chat \
     template eating the answer — llama-server wants --jinja"
  };
  if said.is_empty() {
    format!("{} ({why})", decide::brief(resp))
  } else {
    format!("{}: {why}", said.join(" "))
  }
}

/// Build a System One request body.
fn systemone_body(model: &str, prompt: &Prompt) -> Result<Value> {
  let jpeg = prompt.jpeg().ok_or_else(|| {
    anyhow!(
      "the decision model is asked about a photo, and this prompt carries \
       only words"
    )
  })?;
  Ok(json!({
    // Required by the server protocol.
    "model": model,
    // The image is the entire state.
    "state": null,
    "images": [Prompt::data_url(jpeg)],
    "questions": decide::render(prompt.asking),
  }))
}

/// Build a chat completion request body.
fn chat_body(model: &str, prompt: &Prompt, max_tokens: u32) -> Value {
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
  let mut messages =
    vec![json!({ "role": "user", "content": content })];
  if let Some(pushed) = prompt.pushed.as_ref() {
    messages
      .push(json!({ "role": "assistant", "content": pushed.said }));
    messages.push(json!({ "role": "user", "content": pushed.why }));
  }
  json!({
    // Required by the server protocol.
    "model": model,
    // Greedy decoding makes retries deterministic.
    "temperature": 0.0,
    "max_tokens": max_tokens,
    "stream": false,
    "messages": messages,
  })
}

/// Generate text, retrying once with the refused answer as context.
pub(crate) fn ask<T>(
  writer: &dyn Writer,
  what: &str,
  prompt: &Prompt,
  read: impl Fn(&str) -> Result<T, String>,
) -> Result<T> {
  let reply = writer.say(prompt)?;
  let why = match read(&reply) {
    Ok(answer) => return Ok(answer),
    Err(why) => why,
  };
  // Report the refusal before retrying.
  let because = complaint(&why).to_string();
  eprintln!("{what} refused ({because}); asking again");
  let again = writer
    .say(&prompt.pushed_back(&reply, why))
    .with_context(|| {
      format!(
        "asking again after the first {what} was refused: {because}"
      )
    })?;
  read(&again).map_err(|second| {
    anyhow!(
      "the model returned no {what} in two asks ({}): {}",
      complaint(&second),
      brief_text(&again)
    )
  })
}

/// Extract the operator-facing refusal line.
fn complaint(refusal: &str) -> &str {
  refusal.lines().next().unwrap_or(refusal)
}

/// Shorten text for an error message.
pub(crate) fn brief_text(text: &str) -> String {
  let mut shown: String = text.chars().take(200).collect();
  if shown.chars().count() < text.chars().count() {
    shown.push('…');
  }
  shown
}

/// Extract text from a response, including content-part arrays.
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

/// Whether another attempt could help.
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

/// POST JSON and preserve useful server error details.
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
  // Treat unreadable 2xx bodies as transport failures.
  resp.body_mut().read_json::<Value>().map_err(transport)
}

/// Build an endpoint URL, accepting an optional `/v1` suffix.
pub(crate) fn endpoint(url: &str, path: &str) -> String {
  let mut base = url.trim_end_matches('/');
  while let Some(stripped) = base.strip_suffix("/v1") {
    base = stripped;
  }
  format!("{base}/v1/{path}")
}

/// POST JSON with the shared retry policy.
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

/// Test judge driven by a closure.
#[cfg(test)]
pub(crate) struct FakeJudge<F>(pub(crate) F);

#[cfg(test)]
impl<F: Fn(&[u8]) -> Result<Answers> + Send + Sync> Judge
  for FakeJudge<F>
{
  /// Pass the sanitized JPEG to the fake.
  fn ask(&self, prompt: &Prompt) -> Result<Answers> {
    (self.0)(prompt.jpeg().unwrap_or_default())
  }
}

/// Test writer driven by a closure and request counter.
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

  /// Number of requests received.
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
  use std::sync::Mutex;

  /// Build stamped and sanitized JPEG fixtures.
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

  /// Check that prompts never contain provenance packets.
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

  /// Check the System One request shape.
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

  /// Check that one question forms a complete request.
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
    // Backfill input must also be packet-free.
    let marker = b"Exif\0\0";
    let sent = prompt.jpeg().expect("the photo");
    assert!(
      !sent.windows(marker.len()).any(|w| w == marker),
      "the request carries no provenance"
    );
    // One answer is a complete reply for this request.
    let resp =
      json!({ "answers": { "golden_hour": { "noul": 0.75 } } });
    let answers =
      decide::parse_answers(&resp, prompt.asking).unwrap();
    assert_eq!(answers.to_json(), r#"{"golden_hour":0.75}"#);
  }

  /// Check the multimodal request shape.
  #[test]
  fn the_caption_body_puts_the_image_before_the_question() {
    let jpeg = provenance::fake_jpeg();
    let prompt = Prompt::image("describe it", &jpeg).unwrap();
    let body = chat_body("lfm-vl", &prompt, DEFAULT_MAX_TOKENS);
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
    // The server cannot read a local path.
    assert_eq!(got, want);
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(parts[1]["text"], "describe it");
    // Greedy and bounded generation.
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["stream"], false);
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    // Check the configured generation ceiling.
    assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
  }

  /// Check the generation ceiling's bounds.
  #[test]
  fn the_fuse_sits_between_a_caption_and_a_runaway_loop() {
    assert!(
      DEFAULT_MAX_TOKENS >= 1_024,
      "a ceiling near the size of the answer is what silently blanked a \
       library of captions"
    );
    assert!(
      DEFAULT_MAX_TOKENS <= 4_096,
      "a fuse this side of patience: past it, one stuck generation costs \
       minutes of a shared inference slot, and a read timeout costs a \
       transport retry of the identical bytes on top. The ceiling's rival is \
       the wall clock, not the server's `-c`, which is far above both"
    );
  }

  /// Check that text-only label requests carry no image.
  #[test]
  fn the_label_body_carries_the_name_and_no_image() {
    let body = chat_body(
      "lfm-vl",
      &Prompt::text("the finished brief"),
      DEFAULT_MAX_TOKENS,
    );
    assert_eq!(body["model"], "lfm-vl");
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
    assert_eq!(body["stream"], false);
    assert_eq!(body["messages"][0]["role"], "user");
    // Text-only request.
    assert_eq!(body["messages"][0]["content"], "the finished brief");
    assert!(
      body["messages"][0]["content"].as_array().is_none(),
      "no multimodal parts: a label costs one short text generation"
    );
  }

  /// Check that a retry includes the refused answer and reason.
  #[test]
  fn the_second_ask_shows_the_model_its_own_answer() {
    const TOO_LONG: &str =
      "That answer is not usable. Try again, shorter.";
    let jpeg = provenance::fake_jpeg();
    let first = Prompt::image("describe it", &jpeg).unwrap();
    let body = chat_body(
      "lfm-vl",
      &first.pushed_back(
        "ALT: a paragraph, and then more of it",
        TOO_LONG.to_string(),
      ),
      DEFAULT_MAX_TOKENS,
    );
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
      messages[1]["content"],
      "ALT: a paragraph, and then more of it"
    );
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"], TOO_LONG);
    // The original image remains in the retry.
    let parts = messages[0]["content"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "image_url");
    assert!(parts[0]["image_url"]["url"]
      .as_str()
      .expect("a data url")
      .starts_with("data:image/jpeg;base64,"));
  }

  /// Check the one-retry policy end to end.
  #[test]
  fn a_refused_answer_is_asked_again_and_then_given_up_on() {
    const TOO_LONG: &str =
      "Your answer was too long.\nAnswer again in four words or fewer.";
    let four_words_or_less = |reply: &str| {
      (reply.split_whitespace().count() <= 4)
        .then(|| reply.to_string())
        .ok_or_else(|| TOO_LONG.to_string())
    };
    // Capture the retry's transcript.
    let told = Mutex::new(None);
    let rambling = FakeWriter::new(|n, prompt| {
      if n == 1 {
        *told.lock().unwrap() = prompt.pushed.clone();
      }
      Ok(if n == 0 {
        "a caption that goes on and on and on and on".to_string()
      } else {
        "a beach, at sunset".to_string()
      })
    });
    let answer = ask(
      &rambling,
      "description",
      &Prompt::text("describe it"),
      four_words_or_less,
    )
    .unwrap();
    assert_eq!(answer, "a beach, at sunset");
    assert_eq!(rambling.asked(), 2, "refused once, asked once more");
    let pushed = told
      .lock()
      .unwrap()
      .clone()
      .expect("the retry carries a transcript");
    assert_eq!(
      pushed.said, "a caption that goes on and on and on and on",
      "the model is shown the answer that was refused"
    );
    assert_eq!(pushed.why, TOO_LONG);

    // Check the second refusal is returned.
    let stubborn = FakeWriter::new(|_, _| {
      Ok("on and on and on and on".to_string())
    });
    let err = ask(
      &stubborn,
      "label",
      &Prompt::text("name this afternoon"),
      four_words_or_less,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("no label in two asks"), "{err}");
    assert!(err.contains("Your answer was too long."), "{err}");
    assert!(
      !err.contains("four words"),
      "the second line of a refusal is an instruction to the model, not a fact \
       for the operator: {err}"
    );
    assert_eq!(stubborn.asked(), 2, "never a third generation");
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

  /// The failure that stops a whole caption pass — a 200 with an empty completion —
  /// has to name the thing that ran out, because the reply itself says nothing and
  /// the operator is left holding a library and a guess.
  #[test]
  fn an_empty_completion_blames_the_room_not_the_photo() {
    let resp = json!({
      "model": "lfm-vl",
      "choices": [{
        "message": {"content": ""},
        "finish_reason": "length",
      }],
      "usage": {"prompt_tokens": 4090, "completion_tokens": 0},
    });
    let why = stopped_short("lfm-vl", &resp);
    assert!(why.contains("prompt=4090"), "{why}");
    assert!(why.contains("completion=0"), "{why}");
    assert!(why.contains("finish_reason=length"), "{why}");
    assert!(why.contains("-c"), "{why}");
    // The name the server answered under is only worth a clause when it is not
    // the one asked for: a router that answers correctly repeats it.
    assert!(!why.contains("answered"), "{why}");
  }

  /// A thinking model spends the budget before it answers, and says so in a field
  /// this tool never reads as an answer — so the error has to point at it.
  #[test]
  fn a_thinking_model_that_never_got_to_answering_says_so() {
    let resp = json!({
      "choices": [{
        "message": {
          "content": "",
          "reasoning_content": "The frame shows a woman and a child…",
        },
        "finish_reason": "length",
      }],
      "usage": {"prompt_tokens": 3400, "completion_tokens": 512},
    });
    let why = stopped_short("lfm-vl", &resp);
    assert!(why.contains("thinking"), "{why}");
    assert!(why.contains("reasoning_content"), "{why}");
    assert!(!why.contains("bigger -c"), "{why}");
  }

  /// `[describe].url` aimed at the deciding model is the mistake the two config
  /// sections exist to prevent, and it looks exactly like this from here.
  #[test]
  fn an_endpoint_with_nothing_to_generate_is_named_as_one() {
    let why = stopped_short(
      "lfm-vl",
      &json!({
        "model": "d1-2B",
        "choices": [{
          "message": {"content": ""},
          "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 900, "completion_tokens": 0},
      }),
    );
    assert!(why.contains("cannot write"), "{why}");
    assert!(why.contains("--jinja"), "{why}");
    assert!(why.contains("asked \"lfm-vl\""), "{why}");
    assert!(why.contains("answered \"d1-2B\""), "{why}");
  }

  /// A proxy that reports neither numbers nor words leaves the reply as the only
  /// evidence — and must not guess. `usage` missing is not `completion=0`, and a
  /// confident wrong diagnosis costs an operator an afternoon of `--jinja`.
  #[test]
  fn a_reply_with_no_numbers_is_quoted_without_blaming_anything() {
    let why =
      stopped_short("lfm-vl", &json!({"choices": [{"message": {}}]}));
    assert!(why.contains("choices"), "{why}");
    assert!(!why.contains("prompt="), "{why}");
    assert!(!why.contains("template"), "{why}");
    assert!(!why.contains("-c"), "{why}");
    assert!(why.contains("no token counts"), "{why}");
  }

  /// The failure a parser cannot see for itself: a reply cut off at a ceiling
  /// arrives with words in it and looks like an answer. Half a caption is what a
  /// screen reader gets, and a stored label is never revisited, so the transport
  /// refuses it and says which ceiling.
  #[test]
  fn an_answer_cut_short_mid_sentence_is_refused() {
    let cut = json!({
      "choices": [{
        "message": {"content": "ALT: Two people lean on a railing as the"},
        "finish_reason": "length",
      }],
      "usage": {"prompt_tokens": 3400, "completion_tokens": 2048},
    });
    assert!(is_cut_short(&cut), "finish_reason says it ran out");
    let why = stopped_short("lfm-vl", &cut);
    assert!(why.contains("completion=2048"), "{why}");
    assert!(why.contains("stopped at a ceiling"), "{why}");
    assert!(why.contains("half an answer"), "{why}");
    assert!(why.contains("[describe].max_tokens"), "{why}");
    // An answer that stopped because it had finished is nobody's problem.
    assert!(!is_cut_short(&json!({
      "choices": [{
        "message": {"content": "ALT: Two people lean on a railing."},
        "finish_reason": "stop",
      }],
    })));
  }

  /// `brief_text` is what keeps one bad photo from writing a paragraph to stderr,
  /// and it counts characters: a truncated reply is otherwise cut mid-word, in the
  /// one message where a cut-off sentence is the thing being reported.
  #[test]
  fn a_reply_is_quoted_short_into_the_error() {
    let long = "x".repeat(400);
    let shown = brief_text(&long);
    assert_eq!(shown.chars().count(), 201);
    assert!(shown.ends_with('…'));
    assert_eq!(brief_text("short"), "short");
  }

  /// Words were generated and none of them reached `content`: the model is fine
  /// and the template is not, which is a different fix than a different model.
  #[test]
  fn words_that_never_reached_content_blame_the_template() {
    let why = stopped_short(
      "lfm-vl",
      &json!({
        "choices": [{
          "message": {"content": ""},
          "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 900, "completion_tokens": 41},
      }),
    );
    assert!(why.contains("template"), "{why}");
    assert!(why.contains("completion=41"), "{why}");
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
      // Some number that is not the default: a key that parses and is then
      // ignored is worse than no key, because the operator believes they moved
      // the ceiling.
      max_tokens: 8192,
      ..Default::default()
    };
    let writer = Http::wanted(&set, &["[describe].enabled"])
      .unwrap()
      .expect("the url is set");
    assert_eq!(
      writer.max_tokens, 8192,
      "the configured fuse is the fuse"
    );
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
