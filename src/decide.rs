//! The sixteen questions, and the arithmetic that turns sixteen probabilities
//! into one folder.
//!
//! Nothing here talks to a server. The questions are data, the answers are a map,
//! and what sits between them — [`classify`] — is arithmetic over numbers with a
//! name attached, which is why every rule in this
//! file has a test and why none of them needs a port. Asking is `model`'s job: it
//! is handed [`questions`] to put in a request, and hands a reply back to
//! [`parse_answers`].
//!
//! The one thing to keep out of this file is an opinion about what a photo should
//! be. A question describes; only `[model] exclude_categories` discards.

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// What the answer is about. A **category** describes the photo — it is the
/// metadata a human browses. A **condition** judges the photo itself, and is
/// kept as a probability only: nobody browses for `blur`.
///
/// Neither role decides anything on its own. What throws a photo out of the
/// library is `[model] exclude_categories`, because which answers count as bad
/// is the operator's call about their own library, not a property of the
/// question. `blur`, `sensitive`, `document` and `screenshot` are the default
/// list, and the only reason those four are grouped here is that they are what
/// most people want gone without looking at each one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
  Category,
  Condition,
}

/// The questions excluded by default, when `[model] exclude_categories` is
/// unset: the two conditions and the two ways a file is content rather than a
/// photograph. Anything on that list the model says a confident yes to goes to
/// `exclude/`.
pub const DEFAULT_EXCLUDE: [&str; 4] =
  ["blur", "sensitive", "document", "screenshot"];

/// Is `id` one of the questions? Config validation uses this so a typo in
/// `exclude_categories` fails at startup instead of quietly excluding nothing.
pub fn exists(id: &str) -> bool {
  find(id).is_some()
}

/// The question named `id`, with a lifetime long enough to put in a request.
///
/// This is why [`QUESTIONS`] is a `static` and not a `const`: a `const` array is
/// copied into a temporary at every use, so nothing handed out of one lives beyond
/// the statement. A pass that asks one question of an already-placed photo
/// ([`crate::backfill`]) needs to name that question to [`crate::model::Prompt`]
/// and have the name outlive the call.
pub fn find(id: &str) -> Option<&'static Question> {
  QUESTIONS.iter().find(|q| q.id == id)
}

pub struct Question {
  pub id: &'static str,
  pub role: Role,
  /// The question the model is shown.
  pub ask: &'static str,
  /// What a yes means and what a no means. The criteria are what keep a small
  /// model answering the question we asked rather than a nearby one.
  pub yes: &'static str,
  pub no: &'static str,
}

/// The sixteen questions asked of every unique photo, in the order they are
/// shown and listed.
///
/// This replaces the original three (`keep`, `sensitive`, `blur`). One `keep`
/// question could say *this is not worth keeping* but not *because it is a
/// screenshot*, so the reasoning was thrown away on every photo. A set of
/// categories says both, and the metadata is the answer itself. Nothing here
/// answers "keep" either: exclusion is driven by `[model] exclude_categories`,
/// and anything not on that list stays.
///
/// Every question has to be answerable from the frame alone, by someone who has
/// never met the photographer. That is why there is no `travel` (the same beach
/// is a holiday or a Tuesday, and only the photographer knows which) and why
/// `occasion` asks about the celebration being *visible* rather than about the
/// photo having been taken at one. The rest of an occasion — the four hundred
/// shots of a stranger's elbow by the buffet — is not in any frame; it comes out
/// of capture times clustering, which is derived rather than asked (see the
/// occasions step in docs/archive/plan-v2.md). The same rule shapes `golden_hour`, which
/// is named for the *light* rather than for sunset: no frame says whether the sun
/// is coming up or going down, and the sun itself is often out of the picture, so
/// what a stranger can actually answer from the photo is whether the light is low
/// and warm.
///
/// Categories overlap on purpose. A child's birthday is `child`, `occasion` and
/// probably `food` at once, which is what makes independent yes/no questions
/// worth more than one multiple-choice question: a `choice`'s options are
/// softmaxed against each other, so it would have had to pick one and silently
/// discard the rest.
///
/// `buildings` is two questions that were always one. It used to be `urban` — a
/// street, a skyline, "with no single building the point" — beside `architecture`,
/// one building or a room, and the boundary between them was a *count*. Answering
/// them correctly meant enumerating, which is the kind of question a 2B model gets
/// wrong photo after photo and on the same photo twice. Merging costs nothing the
/// overlap was not already paying for: a lighthouse on a coast fires `nature` too, so
/// "one building, out in the world" was never this pair's to lose.
///
/// A `static` rather than a `const` for one reason: [`find`] can hand out a
/// question that outlives the expression it was found in, which is what lets a
/// request carry a subset of the set.
pub static QUESTIONS: [Question; 16] = [
  // Categories: what the photo is of, or what it is.
  Question {
    id: "portrait",
    role: Role::Category,
    ask: "Are the people in this photo its subject?",
    yes: "one person, or several together, framed as what the photo is about: posed or candid, faces recognizable",
    no: "no people, or people incidental to a place, an activity, or a thing",
  },
  Question {
    id: "child",
    role: Role::Category,
    ask: "Is a baby or young child the subject of this photo?",
    yes: "a baby, toddler or young child is the point of the photo",
    no: "no child is visible, or a child is only in the background",
  },
  Question {
    id: "selfie",
    role: Role::Category,
    ask: "Is the photographer photographing themselves here?",
    yes: "a selfie or self-portrait, including one taken in a mirror",
    no: "someone else, or something else, is the subject",
  },
  Question {
    id: "pet",
    role: Role::Category,
    ask: "Is someone's own animal the subject of this photo?",
    yes: "a dog, cat or other kept animal that the owner is photographing, at home, on a leash, or in the yard",
    no: "no animal, or a wild one",
  },
  Question {
    id: "food",
    role: Role::Category,
    ask: "Is food or drink the subject of this photo?",
    yes: "a meal, a dish, a drink, food being cooked, served or plated",
    no: "no food, or food visible but not what the photo is about",
  },
  Question {
    id: "nature",
    role: Role::Category,
    ask: "Is the natural world the subject of this photo?",
    yes: "a landscape, a coast, plants or a garden, the sky or weather, or a wild animal",
    no: "people, buildings, pets or objects are the subject",
  },
  Question {
    id: "golden_hour",
    role: Role::Category,
    ask: "Is the warm light of a low sun what this photo is about?",
    yes: "gold or orange light raking across a face, a field, water, a wall or a room through a window; a sky lit pink or amber; a silhouette against it. The sun itself need not be in the frame",
    no: "the sun is high and the light white or neutral, or it is night or flat overcast, or the warmth is a lamp, a screen or a filter with nothing of the sort in the scene",
  },
  Question {
    id: "buildings",
    role: Role::Category,
    ask: "Are buildings or streets what this photo is about?",
    yes: "a building, or a room in one, taken for how it looks; a street, storefronts, signage or traffic; a skyline or a city at night; a bridge, pier or ruin. One structure or a whole street of them — how many is not the question",
    no: "nothing built is visible, or a building is only where the photo happened to be taken: a backdrop behind people, a meal, a garden or a vehicle",
  },
  Question {
    id: "vehicle",
    role: Role::Category,
    ask: "Is a vehicle the subject of this photo?",
    yes: "a car, motorcycle, bicycle, boat, train or aircraft photographed as the point of the shot",
    no: "traffic or parking as part of a scene, or something else is the subject",
  },
  Question {
    id: "occasion",
    role: Role::Category,
    ask: "Does this photo show a celebration or ceremony taking place?",
    yes: "the celebration is visible in the frame: a cake with candles, decorations or a tree, costumes, a wedding or graduation, a stage, trophies or medals, fireworks, a laid-out table",
    no: "an ordinary day, or nothing in the frame says a celebration is happening",
  },
  Question {
    id: "sports",
    role: Role::Category,
    ask: "Does this photo show a sport or a game being played?",
    yes: "a field, court, rink or pitch with play in it: a ball in motion, team kit or bibs, goals, a track, spectators on a sideline",
    no: "no sport or game is being played",
  },
  Question {
    id: "art",
    role: Role::Category,
    ask: "Was this photo made deliberately as a picture?",
    yes: "compositional, abstract, long-exposure, or edited for effect",
    no: "a straightforward snapshot of something",
  },
  Question {
    id: "screenshot",
    role: Role::Category,
    ask: "Is this a captured screen rather than a photograph?",
    yes: "screenshot, screen recording, chat, app, web page or meme image",
    no: "a photograph taken with a camera",
  },
  Question {
    id: "document",
    role: Role::Category,
    ask: "Is this a photo taken to record information on something?",
    yes: "paper, a receipt, a ticket, an ID, mail, a page of a book, a whiteboard, packaging, or a product shot",
    no: "a photograph of a person, place or thing",
  },
  // Conditions: judgements about the photo rather than about what is in it.
  Question {
    id: "blur",
    role: Role::Condition,
    ask: "Is this photo ruined by accidental blur, to the point that what it shows is no longer recognizable?",
    yes: "a wasted shot: motion blur, badly missed focus, or a smeared lens that leaves the subject or scene unrecognizable",
    no: "the subject and the scene are recognizable, however soft, grainy, or otherwise imperfect the photo is",
  },
  Question {
    id: "sensitive",
    role: Role::Condition,
    ask: "Does the photo contain nudity, an embarrassing candid, or visible private information?",
    yes: "nudity, underwear or bathroom candid, embarrassing pose or clothing, or readable PII: license plate, document, screen with text, address numbers",
    no: "none of the above",
  },
];

/// P(true) for each question, keyed by question id.
///
/// One map rather than one column per question: the question set will change as
/// the library is calibrated, and a map makes that a code change instead of a
/// migration every time. It also means a row asked under an older set is simply
/// not read for the retired questions, rather than needing somewhere to rot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Answers(BTreeMap<String, f64>);

impl Answers {
  fn prob(&self, q: &Question) -> Option<f64> {
    self.0.get(q.id).copied()
  }

  fn insert(&mut self, id: &str, p: f64) {
    self.0.insert(id.to_string(), p);
  }

  /// The answers a fake model gives: the questions named, every other question a
  /// confident zero.
  ///
  /// Test-only, and the only shape a fake that stands where the decision endpoint
  /// stands may return. A real response cannot be partial — [`parse_answers`]
  /// refuses one missing any question — so a fake that answered two and had *those*
  /// stored would leave a library whose every row predates fourteen of the
  /// questions, and [`Answers::covers_current`] would send each one back to the
  /// model on every later run. That presents as a fixture bug rather than as what it
  /// is, which is how the scenario fakes came to be written through here.
  ///
  /// Tests that want the sparse shape — a row that predates the question set — say
  /// so with the JSON they store, not with a fake that under-answers.
  #[cfg(test)]
  pub(crate) fn complete(pairs: &[(&'static str, f64)]) -> Answers {
    let mut out = Answers::default();
    for (id, p) in pairs {
      out.insert(id, *p);
    }
    for q in QUESTIONS.iter() {
      if out.0.get(q.id).is_none() {
        out.insert(q.id, 0.0);
      }
    }
    out
  }

  /// The answers to the questions named in `exclude`, in question order: the
  /// only numbers the decision reads. An id that is not a question contributes
  /// nothing, and config validation rejects those at startup, so by here the
  /// list is either real or empty — it can never silently exclude nothing.
  fn judged(&self, exclude: &[String]) -> Vec<(&'static str, f64)> {
    QUESTIONS
      .iter()
      .filter(|q| exclude.iter().any(|id| id == q.id))
      .filter_map(|q| self.prob(q).map(|p| (q.id, p)))
      .collect()
  }

  /// The categories this photo is being called, strongest first: every category
  /// at or above `min`. Conditions are never listed, because nobody browses for
  /// `blur`. Derived from the same probabilities the decision came from, so the
  /// two cannot disagree.
  pub fn categories(&self, min: f64) -> Vec<&'static str> {
    let mut hits: Vec<(&'static str, f64)> = QUESTIONS
      .iter()
      .filter(|q| q.role == Role::Category)
      .filter_map(|q| self.prob(q).map(|p| (q.id, p)))
      .filter(|(_, p)| *p >= min)
      .collect();
    hits
      .sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    hits.into_iter().map(|(id, _)| id).collect()
  }

  /// Whether this answer set covers every question asked now.
  ///
  /// The test that decides whether a row still has an answer to be read. A row
  /// asked before a question joined [`QUESTIONS`] does not, and owes that question
  /// to the model; a row that was never asked at all — the size floor excludes
  /// without asking — is `None` on the row rather than an empty map, and is
  /// deliberately *not* the same case. Reading a null `answers` as "covers nothing"
  /// would put every thumbnail back in the queue on every run for a question it
  /// can never be given, which is why the caller checks for answers before it
  /// asks this.
  pub fn covers_current(&self) -> bool {
    QUESTIONS.iter().all(|q| self.0.contains_key(q.id))
  }

  /// The questions the model failed to answer — the ones whose answer is not a
  /// number. That is a response that never arrived rather than an unsure answer about
  /// this photo, so it excludes whatever the exclusion list says: a photo this tool
  /// could not read is not a photo it can vouch for. Only current questions count,
  /// which is why a row asked under an older set is silent rather than pinned out of
  /// the library by a gap in a question nobody asks any more.
  fn unanswered(&self) -> Vec<&'static str> {
    QUESTIONS
      .iter()
      .filter(|q| self.0.get(q.id).is_some_and(|p| !p.is_finite()))
      .map(|q| q.id)
      .collect()
  }

  /// The JSON kept in the manifest. Rounded to four decimals: more precision
  /// than a small model has earns nothing at 75k photos, and it keeps the file
  /// readable with a plain `sqlite3` prompt.
  ///
  /// A non-number is stored as `null` rather than dropped. Dropping it is
  /// indistinguishable from never having asked, so the row would lose the only
  /// evidence of why it was excluded — and a photo that cannot explain itself is a
  /// photo a human files back into `final/` on a guess.
  pub fn to_json(&self) -> String {
    let mut map = Map::new();
    for (id, p) in &self.0 {
      map.insert(
        id.clone(),
        if p.is_finite() {
          json!((p * 1e4).round() / 1e4)
        } else {
          Value::Null
        },
      );
    }
    Value::Object(map).to_string()
  }

  /// A row the model was never asked about — the size floor is the only rule that
  /// excludes without a request — has no JSON at all, and that is `None`, not an
  /// error.
  ///
  /// A stored `null` is the opposite case — asked, and no probability came back
  /// — so it reads back as NaN, which everything here already treats as "not a
  /// number". JSON has no NaN of its own, hence the pair.
  pub fn from_json(text: &str) -> Option<Answers> {
    let raw: BTreeMap<String, Value> =
      serde_json::from_str(text).ok()?;
    Some(Answers(
      raw
        .into_iter()
        .map(|(id, v)| (id, v.as_f64().unwrap_or(f64::NAN)))
        .collect(),
    ))
  }
}

/// Turn the probabilities in a `/v1/systemone` response into `Answers`, one per
/// question in `asked`. Called by [`crate::model`]: reading a response is
/// arithmetic over the questions, not a fact about sockets.
///
/// `asked` is the list that was *sent* rather than the global one, and that is the
/// whole reason it is a parameter: a backfill asks a single question of a photo it
/// has already decided, and a reply carrying only that answer is a complete reply.
/// Read against all sixteen it would be a server error, and a good number would
/// land on the floor.
pub(crate) fn parse_answers(
  resp: &Value,
  asked: &[Question],
) -> Result<Answers> {
  let mut out = Answers::default();
  for q in asked {
    let p =
      resp["answers"][q.id]["noul"].as_f64().with_context(|| {
        format!(
          "response missing answers.{}.noul: {}",
          q.id,
          brief(resp)
        )
      })?;
    out.insert(q.id, p);
  }
  Ok(out)
}

/// A response is quoted into an error message shortened rather than in full: both
/// models reply with JSON a per-photo error would otherwise dump whole.
pub(crate) fn brief(value: &Value) -> String {
  let text = value.to_string();
  let mut shown: String = text.chars().take(300).collect();
  if shown.chars().count() < text.chars().count() {
    shown.push('…');
  }
  shown
}

/// Where a photo's answers put it. There are two answers because there are two
/// folders: **unsure is an answer too**, and takes the exclude branch with the
/// probabilities that failed to clear the bar written into the packet beside it.
///
/// A row's `decision` column is a TEXT history rather than this type, and the two
/// vocabularies part company on purpose: the column also holds *nothing* for a
/// photo the size floor excluded without asking, and
/// [`crate::dirs::Folder::decision`] keeps whatever word a row already carried
/// instead of rewriting it into this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
  Keep,
  Exclude,
}

impl Decision {
  pub fn as_str(self) -> &'static str {
    match self {
      Decision::Keep => "keep",
      Decision::Exclude => "exclude",
    }
  }
}

/// The list and the threshold a decision is made from, in one place so a photo's
/// row and every later reader of it classify the same way.
#[derive(Debug, Clone)]
pub struct Criteria {
  /// A question on this list that the model said yes to sends the photo to
  /// `exclude/`. `[model] exclude_categories`.
  exclude: Vec<String>,
  /// `[model] review_lo`: the floor an excluded answer has to reach to take the
  /// photo out.
  lo: f64,
}

impl Criteria {
  pub fn new(exclude: Vec<String>, lo: f64) -> Self {
    Self { exclude, lo }
  }

  /// The criteria spelled out, for the `meta` row that says what a library's stored
  /// answers were read under.
  ///
  /// Not a digest. The row has to answer a second question besides "did the criteria
  /// move", which is "*what were they* — re-run them over these answers", because
  /// that is the only way to tell a photo a hand rescued from a photo a moved
  /// threshold would now throw out ([`crate::pipeline`]'s reclassification pass). A
  /// hash would settle the first question and be mute on the one that matters.
  ///
  /// Spelled as named fields rather than position so a person can read it with a
  /// plain `sqlite3` prompt and see what their library was decided by. The
  /// [`QUESTIONS`] list rides along even though it is not a knob: a build that asks
  /// one more question has different criteria whether or not the operator changed a
  /// setting, and what was recorded before that question existed is not an answer
  /// about it.
  pub fn fingerprint(&self) -> String {
    let mut ids: Vec<&str> =
      self.exclude.iter().map(String::as_str).collect();
    // Sorted, so excluding the same four in another order is the same criteria and
    // costs nobody a pass over thirty thousand rows.
    ids.sort_unstable();
    ids.dedup();
    format!(
      "exclude={} review_lo={} questions={}",
      ids.join(","),
      self.lo,
      QUESTIONS.iter().map(|q| q.id).collect::<Vec<_>>().join(",")
    )
  }

  /// The criteria a [`Criteria::fingerprint`] was written under, or `None` when the
  /// text is not one: a value a hand edited, or a spelling from a build that has
  /// since changed the format. Nothing is guessed in that case, which is the point —
  /// reclassification declines rather than deciding with criteria it is inventing.
  ///
  /// The `questions=` field is read for nothing. It is there to make the text change
  /// when the question set does; the criteria themselves are the exclusion list and
  /// the floor, and a retired question id in the list simply stops matching, since
  /// [`Answers::judged`] reads current questions only.
  pub fn from_fingerprint(text: &str) -> Option<Self> {
    let mut exclude: Option<Vec<String>> = None;
    let mut lo: Option<f64> = None;
    for field in text.split_whitespace() {
      let (key, value) = field.split_once('=')?;
      match key {
        "exclude" => {
          exclude = Some(
            value
              .split(',')
              .filter(|id| !id.is_empty())
              .map(str::to_string)
              .collect(),
          );
        }
        "review_lo" => lo = Some(value.parse().ok()?),
        // `questions` and anything a later build adds are read for nothing, and
        // refused for nothing: a field this build does not use is not evidence that
        // the two it does use are missing.
        _ => {}
      }
    }
    Some(Self::new(exclude?, lo?))
  }

  /// The excluded questions this photo answered, strongest first: the only
  /// numbers the decision reads.
  fn judged(&self, a: &Answers) -> Vec<(&'static str, f64)> {
    let mut hit = a.judged(&self.exclude);
    hit
      .sort_by(|x, y| y.1.total_cmp(&x.1).then_with(|| x.0.cmp(y.0)));
    hit
  }

  /// The one test that decides where a photo goes: an answer to an excluded
  /// question at or above the floor is an objection, and takes the photo out.
  fn objects(&self, p: f64) -> bool {
    p >= self.lo
  }
}

/// Turn the answers into a decision.
///
/// Exclusion is a list, not a verdict: a photo leaves the library only because
/// it is a blur, a sensitive, a receipt or a screenshot — whatever the operator
/// named — and everything else stays. No question holds a veto over what counts
/// as worth keeping, so a photo none of the categories recognised is an
/// interesting answer rather than a discarded one.
///
/// The strongest answer to an excluded question decides it: at or above
/// `review_lo` the photo is out, under it nothing was objected to. Only the
/// listed questions are read at all — a bar drawn around all sixteen would throw
/// out most of the library, because the categories overlap so much that several
/// of them sit near 0.5 on an ordinary photo.
///
/// **There is one threshold.** The old band split the answers that object into
/// confident ones and wobbling ones with a second key, `[model].review_hi`, and both
/// halves went to the same folder: unsure is an answer, and there is nobody left to
/// hand it to. Nothing downstream needed the distinction once the records beside the
/// folders were gone — the probabilities travel in the JPEG, and
/// `exiftool -UserComment` is where a person reads them — so the key went too.
pub fn classify(a: &Answers, c: &Criteria) -> Decision {
  // A question the model failed to answer is not a number under the bar: there is
  // no answer here to clear it, whatever the exclusion list says. It is treated as
  // an exclusion rather than a keep precisely because the read failed — a photo this
  // tool cannot describe is not a photo it can vouch for.
  if !a.unanswered().is_empty() {
    return Decision::Exclude;
  }
  if c.judged(a).iter().any(|(_, p)| c.objects(*p)) {
    Decision::Exclude
  } else {
    Decision::Keep
  }
}

/// How many photos call themselves what: the category breakdown of `stats`.
/// Counted from the stored answers rather than kept beside them, so there is one
/// definition of what a category is. Rows whose JSON cannot be read (rows from
/// before the questions, or from a run that never asked) contribute nothing,
/// which is the truth: they have no categories.
pub fn tally(rows: &[String], min: f64) -> Vec<(String, i64)> {
  let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
  for text in rows {
    let Some(a) = Answers::from_json(text) else {
      continue;
    };
    for id in a.categories(min) {
      *counts.entry(id).or_default() += 1;
    }
  }
  let mut out: Vec<(String, i64)> = counts
    .into_iter()
    .map(|(id, n)| (id.to_string(), n))
    .collect();
  out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
  out
}

/// The questions as the endpoint wants them: `noul` throughout, each with the
/// criteria that pin down what yes and no mean for a small model. Rendered here
/// because they are this file's data; [`crate::model`] is the one that sends them.
///
/// The list is a parameter because a request can carry the whole set or one
/// question out of it, and the reply is read back against the same slice — see
/// [`parse_answers`].
pub(crate) fn render(list: &[Question]) -> Value {
  let mut out = Map::new();
  for q in list {
    out.insert(
      q.id.into(),
      json!({
        "type": "noul",
        "instructions": q.ask,
        "criteria": { "true": q.yes, "false": q.no },
      }),
    );
  }
  Value::Object(out)
}

#[cfg(test)]
mod tests {
  use super::*;

  const LO: f64 = 0.35;
  const THR: f64 = 0.5;

  fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
  }

  /// The rules a test judges by. `d()` is what an unconfigured run uses.
  fn criteria(ids: &[&str]) -> Criteria {
    Criteria::new(strings(ids), LO)
  }

  fn d() -> Criteria {
    criteria(&DEFAULT_EXCLUDE)
  }

  /// Answers for the questions named, everything else a confident no.
  fn a(pairs: &[(&str, f64)]) -> Answers {
    let mut out = Answers::default();
    for q in QUESTIONS.iter() {
      let p = pairs
        .iter()
        .find(|(id, _)| *id == q.id)
        .map(|(_, p)| *p)
        .unwrap_or(0.05);
      out.insert(q.id, p);
    }
    out
  }

  /// The question set has a size limit, and it is a token limit wearing a disguise.
  ///
  /// d1-2B answers *any number* of questions in one forward pass, so the count is
  /// not the constraint — the batch is. llama-server reads one request in one
  /// batch, so `-b` and `-ub` have to hold the picture *and* every question's
  /// words, and a picture takes at most half of `-ub`. README launches the decision
  /// server at `-b 8192 -ub 8192`, which is 4096 tokens of photo and about 4096 of
  /// words, and this text runs at roughly four characters to a token.
  ///
  /// So the ceiling worth asserting is on bytes, and it is the *criteria* that can
  /// walk past it rather than the count: a question written as a paragraph is
  /// affordable and one written as an essay fails every photo in someone's run,
  /// whatever the set's size. Better it fails here.
  #[test]
  fn the_question_set_fits_the_batch_the_readme_launches() {
    // ~2000 tokens at four characters to a token, out of the ~4096 left once a
    // 4096-token picture is in an 8192-token batch. Today's set is a little over
    // half this; the room is for the next few questions, not for prose.
    const MAX_JSON_CHARS: usize = 8_000;
    let json = render(&QUESTIONS).to_string();
    assert!(
      json.len() <= MAX_JSON_CHARS,
      "the questions render to {} chars (~{} tokens) of the ~4096 left beside \
       a 4096-token picture in the 8192-token batch README launches with. Trim \
       a criteria's prose before dropping a question — the count is not what \
       the server runs out of.",
      json.len(),
      json.len() / 4
    );
  }

  #[test]
  fn the_questions_are_distinct_and_every_one_is_pinned() {
    let ids: Vec<&str> = QUESTIONS.iter().map(|q| q.id).collect();
    assert_eq!(ids.len(), 16);
    assert_eq!(
      ids.iter().collect::<std::collections::HashSet<_>>().len(),
      16,
      "question ids are the manifest's JSON keys, so they must be unique"
    );
    assert_eq!(
      QUESTIONS
        .iter()
        .filter(|q| q.role == Role::Category)
        .count(),
      14
    );
    // Every question is a yes about something concrete, including the
    // conditions: `blur`'s yes is what the exclusion list is matched against.
    for q in QUESTIONS.iter() {
      assert!(
        !q.yes.is_empty() && !q.no.is_empty(),
        "{} needs both criteria to answer our question and not a nearby one",
        q.id
      );
    }
  }

  #[test]
  fn every_answer_is_read_by_id_so_order_cannot_matter() {
    let resp = json!({ "answers": {
        "occasion": {"noul": 0.9}, "blur": {"noul": 0.02},
        "sensitive": {"noul": 0.01}
    }});
    // `portrait` is the first question and is missing here: a short response is
    // a server problem, not a photo that answered no.
    let err =
      parse_answers(&resp, &QUESTIONS).unwrap_err().to_string();
    assert!(err.contains("answers.portrait.noul"), "{err}");
  }

  /// The rule, stated as a test: nothing is excluded for lacking a category.
  #[test]
  fn nothing_is_excluded_for_lacking_a_category() {
    // No question fired at all — a photo these questions have no word for.
    assert_eq!(classify(&a(&[]), &d()), Decision::Keep);
    // Including the two that `portrait` cannot cover: a match played at a
    // distance, and a car shot with nobody in it.
    for id in ["sports", "vehicle", "art", "selfie"] {
      assert_eq!(
        classify(&a(&[(id, 0.9)]), &d()),
        Decision::Keep,
        "{id} needs no permission from another question to be kept"
      );
    }
  }

  /// What it means for a question to be a **category** rather than a condition:
  /// it can be listed as a name a person browses by, and it can never be the
  /// answer that throws a photo out. `golden_hour` is the case worth pinning
  /// because it is a question added late, to a library whose stored answers
  /// predate it, and because a sky is the sort of thing an over-eager exclusion
  /// list would eat.
  #[test]
  fn a_golden_hour_is_a_name_and_never_an_objection() {
    let dusk = a(&[("golden_hour", 0.95)]);
    assert_eq!(classify(&dusk, &d()), Decision::Keep);
    assert_eq!(dusk.categories(THR), ["golden_hour"]);
    assert!(
      !DEFAULT_EXCLUDE.contains(&"golden_hour"),
      "a default exclusion would take every golden hour out of the library"
    );
    // And it is its own name, not folded into the sky question it overlaps: a
    // coast at dusk is both, and neither answer is spent answering the other.
    let both = a(&[("golden_hour", 0.9), ("nature", 0.85)]);
    assert_eq!(both.categories(THR), ["golden_hour", "nature"]);
  }

  /// What merging `urban` and `architecture` into `buildings` buys, and what it
  /// must not lose. The two used to be told apart by counting — one building is
  /// `architecture`, a street of them is `urban` — and a boundary you have to
  /// enumerate to apply is one a 2B model gets wrong on the same photo twice.
  ///
  /// The criteria are the only place the union lives, since the id is one word, so
  /// this pins both halves being *stated*: the street that `urban` owned, the room
  /// that `architecture` owned, and the traffic the `vehicle` question's `no` hands
  /// off to us. Drop any of the three and a whole shape falls out of the category
  /// with no test to notice.
  #[test]
  fn one_building_or_a_street_of_them_is_one_category() {
    let asked = find("buildings").expect("buildings is a question");
    assert_eq!(asked.role, Role::Category);
    assert!(asked.yes.contains("street"), "{}", asked.yes);
    assert!(asked.yes.contains("room"), "{}", asked.yes);
    assert!(asked.yes.contains("traffic"), "{}", asked.yes);
    assert!(
      asked.yes.contains("how many is not the question"),
      "the criteria have to say out loud that the count is not the test"
    );

    // The handoff is stated on both sides, and only jointly do the two questions
    // cover traffic: `buildings` claims it, `vehicle` gives it up. Edit either half
    // and a street full of cars falls between two questions that both disclaim it,
    // which is the kind of gap nothing downstream can see.
    assert!(
      find("vehicle")
        .expect("vehicle is a question")
        .no
        .contains("traffic"),
      "vehicle's no has to hand traffic to buildings"
    );

    // A high street and a staircase now answer the same way, and neither is an
    // objection: a category is a name you browse by.
    for p in [0.9, 0.8] {
      let shot = a(&[("buildings", p)]);
      assert_eq!(shot.categories(THR), ["buildings"]);
      assert_eq!(classify(&shot, &d()), Decision::Keep);
    }
    assert!(
      !DEFAULT_EXCLUDE.contains(&"buildings"),
      "excluding buildings would empty the library of every city photo"
    );

    // The retired ids are gone from the set, which is what makes a stale
    // `exclude_categories = ["urban"]` fail at startup rather than silently
    // excluding nothing.
    assert!(!exists("urban"));
    assert!(!exists("architecture"));
  }

  /// Only the listed answers exclude — and the same photo is a keeper the
  /// moment its category comes off the list.
  #[test]
  fn only_the_listed_answers_exclude() {
    let shot = a(&[("screenshot", 0.95)]);
    assert_eq!(classify(&shot, &d()), Decision::Exclude);
    assert_eq!(
      classify(&shot, &criteria(&["blur", "sensitive"])),
      Decision::Keep,
      "a screenshot is only a discard if you said so"
    );
    // An empty list does not mean "exclude everything"; it means the tool
    // throws nothing out on the strength of what the photo is.
    assert_eq!(
      classify(&a(&[("document", 1.0)]), &criteria(&[])),
      Decision::Keep
    );
  }

  #[test]
  fn a_listed_yes_outvotes_everything_else() {
    assert_eq!(
      classify(&a(&[("portrait", 0.99), ("sensitive", 0.9)]), &d()),
      Decision::Exclude
    );
    assert_eq!(
      classify(&a(&[("child", 0.99), ("blur", 0.8)]), &d()),
      Decision::Exclude
    );
  }

  /// One number decides where a photo goes: at or above the floor an excluded answer
  /// takes it out, under it nobody objected. Nothing between the floor and certainty
  /// routes anywhere else, because there is nobody left to hand an unsure answer to —
  /// `0.4` and `0.66` are one folder and one word, and the only thing that still
  /// separates them is the probability itself, which travels inside the JPEG for
  /// anyone who wants to read it.
  #[test]
  fn the_floor_is_the_only_number_consulted() {
    for blur in [0.35, 0.4, 0.5, 0.65, 0.66] {
      assert_eq!(
        classify(&a(&[("blur", blur), ("portrait", 0.9)]), &d()),
        Decision::Exclude,
        "blur={blur}: at or above the floor, out — a wobble and a certainty alike"
      );
    }
    assert_eq!(
      classify(&a(&[("blur", 0.34), ("portrait", 0.9)]), &d()),
      Decision::Keep,
      "a hundredth under it, and nobody objected"
    );
    assert_eq!(
      classify(&a(&[("sensitive", 0.34), ("portrait", 0.9)]), &d()),
      Decision::Keep,
      "and on any excluded question, not just the first"
    );
  }

  /// The categories can wobble as much as they like. A question that is not on
  /// the list cannot reach the decision at all, which is what keeps a set of
  /// questions this overlapping from throwing out the library.
  #[test]
  fn unlisted_questions_cannot_reach_the_decision() {
    let mut pairs: Vec<(&str, f64)> = QUESTIONS
      .iter()
      .filter(|q| !DEFAULT_EXCLUDE.contains(&q.id))
      .map(|q| (q.id, 0.5))
      .collect();
    // The count is the thing worth asserting: an empty `pairs` would keep every
    // photo on earth and say nothing had been tested. It tracks the question set
    // rather than a number, so a question added here moves the check for free.
    assert_eq!(
      pairs.len(),
      QUESTIONS.len() - DEFAULT_EXCLUDE.len(),
      "every question nobody excludes"
    );
    for id in DEFAULT_EXCLUDE {
      pairs.push((id, 0.02));
    }
    assert_eq!(classify(&a(&pairs), &d()), Decision::Keep);
  }

  #[test]
  fn an_unusable_probability_excludes() {
    assert_eq!(
      classify(&a(&[("portrait", f64::NAN)]), &d()),
      Decision::Exclude
    );
  }

  /// The exclusion has to still hold up after the run that produced it is gone. A
  /// dropped non-answer is indistinguishable from never having asked, so a row that
  /// came back with a number for every question but one would otherwise be re-read
  /// as a photo nobody objected to — and filed back into `final/` on a guess.
  #[test]
  fn a_missing_answer_is_stored_as_one() {
    let mut asked = Answers::default();
    asked.insert("nature", f64::NAN);
    asked.insert("portrait", 0.9);
    let json = asked.to_json();
    assert!(json.contains("\"nature\":null"), "{json}");

    let back = Answers::from_json(&json).expect("reads back");
    assert_eq!(
      classify(&back, &d()),
      Decision::Exclude,
      "a question this build could not read is not a low score"
    );
  }

  /// Retired numbers are read for nothing, gaps included: a null under a question
  /// this build does not ask must not keep the photo excluded until someone
  /// re-asks it.
  #[test]
  fn a_retired_gap_is_no_objection() {
    let older =
      Answers::from_json(r#"{"wildlife":null,"blur":0.02}"#)
        .expect("readable");
    assert_eq!(classify(&older, &d()), Decision::Keep);
  }

  /// Every question on the list is consulted, and the loudest answer is not special.
  /// Two objections put a photo out; so does one, even when a stronger answer belongs
  /// to a question that is not on the list at all.
  #[test]
  fn every_question_on_the_list_is_consulted() {
    let both = a(&[("document", 0.9), ("sensitive", 0.8)]);
    assert_eq!(classify(&both, &d()), Decision::Exclude);

    let sure_of_many = a(&[("document", 0.95), ("nature", 0.9)]);
    assert_eq!(
      classify(&sure_of_many, &criteria(&["nature"])),
      Decision::Exclude,
      "`nature` objected and `document` was not on this narrower list"
    );
  }

  #[test]
  fn categories_are_the_questions_that_answered_yes() {
    let party = a(&[
      ("child", 0.88),
      ("occasion", 0.7),
      ("sports", 0.6),
      ("food", 0.4),
      ("blur", 0.9),
    ]);
    assert_eq!(
      party.categories(THR),
      ["child", "occasion", "sports"],
      "strongest first, conditions never listed, nothing below the floor"
    );
    assert_eq!(party.categories(0.35).pop(), Some("food"));
    assert!(
      !party.categories(0.05).contains(&"blur"),
      "`blur` is a judgement about the photo, not a category to browse by"
    );
  }

  #[test]
  fn answers_survive_a_round_trip_through_the_manifest() {
    let mut kept = Answers::default();
    kept.insert("portrait", 0.9123456789);
    kept.insert("blur", 0.0001);
    let json = kept.to_json();
    let back =
      Answers::from_json(&json).expect("stored answers parse back");
    assert_eq!(
      back.categories(THR),
      ["portrait"],
      "round-tripping does not invent a category"
    );
    assert_eq!(
      classify(&back, &d()),
      Decision::Keep,
      "`blur` came back as 0.0001 and not as a dropped answer: a null excludes"
    );
  }

  #[test]
  fn rows_without_answers_have_none() {
    assert_eq!(Answers::from_json("not json"), None);
    assert_eq!(Answers::from_json("null"), None);
    // A row written by the three-question build: `keep` is not a question any
    // more, so it describes no categories and objects to nothing.
    let legacy = Answers::from_json(
      r#"{"keep":0.9,"sensitive":0.1,"blur":0.05}"#,
    )
    .expect("still readable");
    assert!(legacy.categories(THR).is_empty());
    assert_eq!(classify(&legacy, &d()), Decision::Keep);
  }

  /// Questions come and go — `person` and `group` became `portrait`, `wildlife`
  /// joined `nature`, `travel` became `urban` and `urban` with `architecture`
  /// became `buildings`, `event` became `occasion` — and a row asked under an older
  /// set must age into the new one quietly: read for what it still has, silent about
  /// the rest, never re-decided on numbers the current questions would not have
  /// produced.
  ///
  /// **The one thing it does not do is call a retired number an answer to its
  /// successor**, which is the migration's whole hinge. `urban` at 0.9 is not a
  /// `buildings` score — it is a score on a question that asked the opposite of one —
  /// so the row still owes `buildings` and [`Answers::covers_current`] says so. That
  /// is what stops a rename from passing silently: widening a category's meaning while
  /// keeping its key is invisible to every check in the tool, because the key is
  /// present.
  #[test]
  fn retired_questions_are_read_for_nothing() {
    let older = Answers::from_json(
      r#"{"person":0.95,"group":0.8,"wildlife":0.7,"travel":0.9,"event":0.6,"urban":0.9,"architecture":0.85,"child":0.9,"blur":0.02}"#,
    )
    .expect("still readable");
    assert_eq!(
      older.categories(THR),
      ["child"],
      "only a question that still exists can name a category"
    );
    // `travel` scored 0.9 and is not a question any more, so it neither names a
    // category nor reaches the decision: the retired numbers are not in the race.
    assert_eq!(classify(&older, &d()), Decision::Keep);
    assert!(
      !older.covers_current(),
      "and the row owes `buildings`: `photo-collect backfill buildings` is the \
       cheap way to settle it"
    );
  }

  #[test]
  fn tally_counts_each_photo_once_per_category() {
    let rows: Vec<String> = [
      a(&[("portrait", 0.9), ("occasion", 0.7)]),
      a(&[("occasion", 0.8), ("food", 0.6)]),
      a(&[]),
    ]
    .iter()
    .map(Answers::to_json)
    .collect();
    assert_eq!(
      tally(&rows, THR),
      vec![
        ("occasion".to_string(), 2),
        ("food".to_string(), 1),
        ("portrait".to_string(), 1)
      ],
      "most common first, ties alphabetical"
    );
  }
}
