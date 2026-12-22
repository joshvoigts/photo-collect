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

/// The first answer, and the sentence about it, on a second ask. See
/// [`Prompt::pushed_back`].
#[derive(Clone)]
struct Pushback {
  said: String,
  why: String,
}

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
  /// The model's own first answer, and the sentence saying what was wrong with
  /// it, when this request is the second ask. `None` for a first ask.
  ///
  /// It belongs to the prompt rather than to a retry loop because it *is* part of
  /// what the model is shown — and because a retry that repeats the first request
  /// byte for byte cannot help: both writer passes are greedy, so the same bytes
  /// get the same reply. Making the ask change is the only way round it.
  pushed: Option<Pushback>,
  /// What a retry line calls this request, so "model request failed" and "caption
  /// request failed" stay tellable apart in a log that interleaves them.
  what: &'static str,
  /// Which questions this request asks, in the order they are sent, and the list
  /// the reply is read back against. Usually all of [`decide::QUESTIONS`]; one
  /// out of it for a pass revisiting a photo that already answered the rest
  /// ([`Prompt::asking_one`], [`crate::backfill`]).
  ///
  /// Empty for the two prompts a *writer* answers: a caption and an occasion label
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
      pushed: None,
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
      pushed: None,
      what: "backfill",
      asking: std::slice::from_ref(question),
    })
  }

  /// A photo and the words that say what to write about it.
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

  /// Words and no photo: what the naming pass is shown. The frames were already
  /// looked at, by the pass that wrote the captions a brief quotes, which is what
  /// makes naming cheap enough to run over a whole library.
  pub fn text(instruction: impl Into<String>) -> Self {
    Self {
      image: None,
      instruction: instruction.into(),
      pushed: None,
      what: "label",
      asking: &[],
    }
  }

  /// This ask again, over the top of the answer that was refused.
  ///
  /// The photo and the instruction ride along unchanged, because the second
  /// request is the same question; what is added is the model's own words and one
  /// sentence about them. The reply is shown rather than described because a
  /// model told "too long" with no way to see *which* answer is being talked about
  /// is being asked to guess.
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

  /// The photo, packet-free, or `None` for a text-only ask.
  pub fn jpeg(&self) -> Option<&[u8]> {
    self.image.as_deref()
  }

  /// The words: the caption prompt, or an occasion's brief. Empty for a photo the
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
  /// The `max_tokens` fuse, from `[describe].max_tokens`. See
  /// [`crate::config::Describe::max_tokens`].
  max_tokens: u32,
}

impl Http {
  /// The decision model's transport. A decision request generates nothing, so the
  /// patience here is a stalled box, not a long answer.
  ///
  /// A body timeout as well as a connect one: without it one inference server that
  /// stops mid-reply parks a worker forever. Statuses are turned into errors by
  /// [`post_json`] so the server's own text reaches the operator.
  pub fn deciding(url: &str, name: &str) -> Self {
    // The fuse is a fact about `[describe]`, and a judge generates nothing, so
    // this is the default rather than a configured number. The type has one
    // shape either way, which is what lets `Http` answer both traits.
    Self::new(url, name, 60, 300, DEFAULT_MAX_TOKENS)
  }

  /// The writing model's transport, shared by both passes that use it — captions
  /// over the keepers and labels over the occasions.
  ///
  /// Patient because everything this one does generates: a caption is hundreds of
  /// tokens once a thinking model's reasoning is counted, and with
  /// `[describe].workers` requests sharing one inference slot a request waits
  /// behind its neighbours before it starts. An occasion label is a shorter
  /// generation, and short requests still queue behind long ones on the same
  /// server, so it inherits the same patience rather than carrying its own.
  ///
  /// Private, and [`Http::wanted`] the only way to one: a pass that needs this model
  /// has to say which setting needs it, or the error it produces on a machine with no
  /// `[describe].url` tells nobody what to edit.
  fn writing(url: &str, name: &str, max_tokens: u32) -> Self {
    Self::new(url, name, 120, 900, max_tokens)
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
  /// what it *means* — a caption's two lines, an occasion's six words — belongs to
  /// whoever asked, and parsing it is not this module's business.
  ///
  /// A completion with no words in it, and one cut off mid-sentence, are both
  /// refused here rather than passed up to those parsers. An empty completion is
  /// not a blank caption: it is a server that answered properly and generated
  /// nothing, and the reply already holds the numbers that say why
  /// ([`stopped_short`]). A cut one is worse than an empty one, because it looks
  /// like an answer: `parse` cannot tell a two-line reply from a reply whose
  /// second line stopped at a comma, and a stored label is never revisited.
  /// `finish_reason` is the only place the server says it ran out, and this is
  /// the only layer that reads it.
  fn say(&self, prompt: &Prompt) -> Result<String> {
    let body = chat_body(&self.name, prompt, self.max_tokens);
    let resp = post_json(
      &self.agent,
      &self.url,
      "chat/completions",
      &body,
      prompt.what,
    )?;
    // Three ways a reply arrives with nothing usable in it, told apart by the
    // reply itself: no `content` field at all, a `content` that is empty or
    // `null` — a server with nothing to generate has been seen answering that
    // way — and words stopped at a ceiling, which is the case below.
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

/// Whether the server stopped this answer at a ceiling instead of letting it
/// finish. `content` is ignored: a truncated reply is exactly the case where the
/// text looks finished and is not.
fn is_cut_short(resp: &Value) -> bool {
  resp["choices"][0]["finish_reason"].as_str() == Some("length")
}

/// Why a request that was answered properly came back with nothing usable.
///
/// There are a handful of real reasons and each has its own fix, so the numbers in
/// the reply are worth more here than the reply is:
///
/// - Words, and `finish_reason=length`: the answer was cut off part-way. Either
///   `[describe].max_tokens` is smaller than this model's thinking, or the decoder
///   is in a repetition loop and the fuse is the only thing that stopped it.
/// - `completion=0 finish_reason=length`: there was no room left to generate in.
///   The picture plus the prompt filled the server's `-c`.
/// - `reasoning_content` full while `content` is empty: a thinking model ran out
///   inside its chain of thought and never started the answer.
/// - `completion=0 finish_reason=stop`: it stopped with nothing written, which is
///   what a decision checkpoint looks like from behind a router — it has no
///   generative head to answer with — and also what a chat template the server is
///   not applying looks like, because the turn ends before the answer. The name the
///   server answered under separates the two, so it is quoted when it differs from
///   the one asked for. Aimed at a server of its own, that same mistake answers 501
///   instead, and the server's own sentence reaches the operator from
///   [`post_json`].
/// - Tokens generated, none of them in `content`: the reply has the words somewhere
///   this tool is not reading, which is a template problem rather than a model one.
///
/// A server that reports no numbers at all gets its reply quoted and no fix
/// asserted: without `usage` there is nothing here to tell a server that
/// generated nothing from one that generated and hid the words.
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
/// multimodal format; an occasion label is text and no image, and so a plain string.
///
/// `max_tokens` arrives from `[describe]` rather than being settled here, because
/// the right ceiling is a fact about the server this request is aimed at — see
/// [`crate::config::Describe::max_tokens`] for why it is a fuse and not a budget,
/// and [`stopped_short`] for what happens to an answer that reaches it.
///
/// A second ask is a transcript, not a fresh question: the original ask, the
/// answer that was refused, and the line saying what was wrong with it. See
/// [`ask`] for why the retry has to change what the model is shown.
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
    // Required by llama-server's OpenAI-compatible layer, like the decision
    // request's: a server that routes on the field 404s a name it is not
    // serving.
    "model": model,
    // Greedy. Both prompts are consts and the sampling is not random either, so
    // the same input gives the same answer: that is what makes a re-run a diff
    // rather than a fresh roll each time. Liquid's own guidance for the VL
    // models is temperature 0.1, which is this behaviour with the dice left in.
    // It is also why a refused answer is asked again *differently* rather than
    // asked again — see [`Prompt::pushed_back`].
    "temperature": 0.0,
    "max_tokens": max_tokens,
    "stream": false,
    "messages": messages,
  })
}

/// Ask a writer for something words-shaped, and ask again over its own answer
/// when the answer is not what was asked for.
///
/// The retry is a transcript, not a fresh question:
///
/// ```text
/// user:       the brief
/// assistant:  the reply that was refused
/// user:       what was wrong with it
/// assistant:  (asked a second time)
/// ```
///
/// Only what `read` makes of the reply happens here. A reply the *server* cut
/// short never reaches `read` at all: [`Writer::say`] refuses it, because the
/// text of a truncated answer looks finished and no parser can tell.
///
/// `read` is the caller's parser and it returns the sentence, because it is the
/// only thing that knows which rule was broken: a caption runs on at forty words
/// and an occasion label at sixty characters, and neither number means anything to a
/// transport. Telling a model "too long" with no transcript is asking it to guess
/// which answer is being discussed — and both writer passes are greedy, so a retry
/// that repeats the first request byte for byte would earn the first answer back
/// again.
///
/// Two asks and no more. A model that cannot answer the question twice has a bad
/// day or a bad prompt, and the third generation buys nothing — the failure is
/// counted, the row keeps its NULL, and the next run asks again, which is the same
/// recovery a transport failure already gets.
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
  // Said out loud, because a refusal costs a second generation and a pass that
  // quietly doubles in length reads as a slow server. The line the operator needs
  // is the rule, not the shape restated underneath it for the model.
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

/// The complaint and nothing else. By construction a refusal's first line names
/// the rule that broke and the rest is the shape restated for the *model*, which
/// the operator has already read once.
fn complaint(refusal: &str) -> &str {
  refusal.lines().next().unwrap_or(refusal)
}

/// A reply quoted into a message shortened rather than in full, so one bad photo
/// does not write a paragraph to stderr.
pub(crate) fn brief_text(text: &str) -> String {
  let mut shown: String = text.chars().take(200).collect();
  if shown.chars().count() < text.chars().count() {
    shown.push('…');
  }
  shown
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
/// this photo is a blur, this occasion is called `birthday party` — and the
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
/// nothing written between them, and one bad occasion among nineteen is not.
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

  /// How many asks came through. This is how a test proves a photo or an occasion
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
  use std::sync::Mutex;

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
    // The JPEG itself, inline: a path is not something a server on another box
    // can read.
    assert_eq!(got, want);
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(parts[1]["text"], "describe it");
    // Greedy, so a caption is comparable between runs rather than a fresh roll
    // each time — and bounded only by a fuse.
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["stream"], false);
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    // The ceiling used to be sized for the answer, and a thinking model spends
    // its budget before it answers — this server spends ~56 tokens deciding to
    // reply `OK` — so every keeper came back with an empty `content` at HTTP 200.
    assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
  }

  /// The two ways to get this number wrong, one of which silently blanked a
  /// library: too small and a thinking model never gets to answering, too large
  /// and a greedy decoder in a repetition loop runs until the server's context is
  /// gone, on a slot every other worker is queued behind. The default sits between
  /// them, and an answer that reaches it is refused rather than stored.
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

  /// An occasion label is the same endpoint with no image, which is the whole
  /// reason naming a library costs a sentence rather than three hundred
  /// photographs: the frames were looked at by the pass that wrote the captions
  /// the brief quotes.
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
    // Text, not the caption step's typed content parts: naming reads the
    // library, and an image here would be the whole cost of the step.
    assert_eq!(body["messages"][0]["content"], "the finished brief");
    assert!(
      body["messages"][0]["content"].as_array().is_none(),
      "no multimodal parts: a label costs one short text generation"
    );
  }

  /// The retry has to change the ask. Both writer passes are greedy, so a second
  /// request that repeats the first gets the first answer back again; the only
  /// thing that makes the retry a different question is the model's own reply
  /// under its own ask, and one sentence about it.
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
    // The photo rides along, and packet-free: it is the same question, and a
    // caption asked without the picture is a different one.
    let parts = messages[0]["content"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "image_url");
    assert!(parts[0]["image_url"]["url"]
      .as_str()
      .expect("a data url")
      .starts_with("data:image/jpeg;base64,"));
  }

  /// The punt, driven end to end: refused once, asked again once, and a second
  /// refusal is a counted failure rather than a third generation.
  #[test]
  fn a_refused_answer_is_asked_again_and_then_given_up_on() {
    const TOO_LONG: &str =
      "Your answer was too long.\nAnswer again in four words or fewer.";
    let four_words_or_less = |reply: &str| {
      (reply.split_whitespace().count() <= 4)
        .then(|| reply.to_string())
        .ok_or_else(|| TOO_LONG.to_string())
    };
    // The second request is watched from the inside: what the model is told is
    // the parser's own reason, not a sentence the caller had lying around.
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

    // Same reply twice: two asks is the whole policy, and the row keeps its NULL
    // so a later run tries again — with the reason, so the line says what the
    // model did wrong rather than only that it failed.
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
