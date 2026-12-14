//! The sixteen questions, and the arithmetic that turns sixteen probabilities
//! into one folder.
//!
//! Nothing here talks to a server. The questions are data, the answers are a map,
//! and what sits between them — [`classify`], [`reasons`], [`explain`] — is
//! arithmetic over numbers with a name attached, which is why every rule in this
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
  QUESTIONS.iter().any(|q| q.id == id)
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
/// occasions step in docs/plan-v2.md).
///
/// Categories overlap on purpose. A child's birthday is `child`, `occasion` and
/// probably `food` at once, which is what makes independent yes/no questions
/// worth more than one multiple-choice question: a `choice`'s options are
/// softmaxed against each other, so it would have had to pick one and silently
/// discard the rest.
pub const QUESTIONS: [Question; 16] = [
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
    id: "urban",
    role: Role::Category,
    ask: "Is a city or town itself the subject of this photo?",
    yes: "a street, storefronts, signage, traffic, a skyline, a city at night, with no single building or person the point",
    no: "nothing built is visible, or one building or one person is the subject",
  },
  Question {
    id: "architecture",
    role: Role::Category,
    ask: "Is a building or an interior the subject of this photo?",
    yes: "a building, room, bridge or interior, photographed for how it looks",
    no: "a building is incidental background",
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

  /// The answers a fake model gives: the questions named, everything else never
  /// asked. Test-only, and enough to place a photo — `classify` reads the excluded
  /// questions and the ones with no number, and nothing else — which is what lets
  /// a scenario say *"a blur"* instead of describing sixteen probabilities.
  #[cfg(test)]
  pub(crate) fn named(pairs: &[(&'static str, f64)]) -> Answers {
    let mut out = Answers::default();
    for (id, p) in pairs {
      out.insert(id, *p);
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

  /// The questions the model failed to answer — the ones whose answer is not a
  /// number. That is a response that never arrived rather than an unsure answer
  /// about this photo, so it excludes whatever the exclusion list says, and so it
  /// is named first in `reasons`: an exclusion nobody can explain is an exclusion
  /// nobody acts on. Only current questions count, which is why a row asked under
  /// an older set is silent rather than pinned out of the library by a gap in a
  /// question nobody asks any more.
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

/// Turn the probabilities in a `/v1/systemone` response into `Answers`, in the
/// order the questions were sent. Called by [`crate::model`]: reading a response
/// is arithmetic over the questions, not a fact about sockets.
pub(crate) fn parse_answers(resp: &Value) -> Result<Answers> {
  let mut out = Answers::default();
  for q in QUESTIONS {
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
/// [`crate::audit::decision_in`] keeps whatever word a row already carried instead
/// of rewriting it into this one.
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

/// The list and the two thresholds a decision is made from, in one place so
/// `classify` and `reasons` cannot drift apart.
#[derive(Debug, Clone)]
pub struct Criteria {
  /// A question on this list that the model said yes to sends the photo to
  /// `exclude/`. `[model] exclude_categories`.
  exclude: Vec<String>,
  /// `[model] review_lo`: the floor an excluded answer has to reach to take the
  /// photo out. One definition, because [`Self::unsure`] reads the same number
  /// from the other side and the two are one rule.
  lo: f64,
  /// `[model] review_hi`: past this an answer is not a wobble. Routes nothing —
  /// both halves of the band go to `exclude/` — and only says which questions
  /// [`reasons`] credits with the exclusion.
  hi: f64,
}

impl Criteria {
  pub fn new(exclude: Vec<String>, lo: f64, hi: f64) -> Self {
    Self { exclude, lo, hi }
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

  /// An answer the model did not settle either way: past the floor, but not past
  /// `review_hi`. Not a third outcome — an exclusion whose reason was a wobble,
  /// which [`reasons`] says in as many words. A probability nothing resolved is
  /// as uncertain as one inside the band: neither is an objection anyone read.
  fn unsure(&self, p: f64) -> bool {
    p.is_nan() || (self.objects(p) && p <= self.hi)
  }

  /// Far enough past the band that the answer is not a wobble.
  fn out(&self, p: f64) -> bool {
    p > self.hi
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
/// **`review_hi` is deliberately absent here.** It splits the answers that
/// object into the confident ones and the wobbling ones, and both go to the same
/// folder: unsure is an answer, and there is nobody left to hand it to. What the
/// number still decides is which questions [`reasons`] credits, and only where
/// that is visible: a photo with one objected-to question prints `exclude(blur)`
/// at 0.64 and at 0.66 alike, because that question is the reason either way. The
/// two numbers part company only when several answers object and none of them is
/// clear — which is where `exclude(blur)` starts meaning *"nothing clearer did"*
/// rather than *"the model called this a blur"*.
pub fn classify(a: &Answers, c: &Criteria) -> Decision {
  // A question the model failed to answer is not a number under the bar: there is
  // no answer here to clear it, whatever the exclusion list says. It is an
  // exclusion whose reason is that the read failed — not the same fact as a low
  // score, and `reasons` names it first so nobody confuses the two.
  if !a.unanswered().is_empty() {
    return Decision::Exclude;
  }
  if c.judged(a).iter().any(|(_, p)| c.objects(*p)) {
    Decision::Exclude
  } else {
    Decision::Keep
  }
}

/// Which questions put a photo where it is, as question names. Derived from the
/// stored probabilities rather than recorded, so the label cannot drift from
/// `classify` and no row needs a new field to explain itself.
///
/// `Keep` has no reason, because nothing was objected to. An exclusion names the
/// questions that *carried* it — the ones past `review_hi` — and, when none got
/// that far, the ones the band caught, which is what an exclusion made of wobbles
/// honestly looks like: `blur=0.4, screenshot=0.5` has no single clear reason, and
/// the list is the answer.
pub fn reasons(
  decision: Decision,
  a: &Answers,
  c: &Criteria,
) -> Vec<&'static str> {
  match decision {
    Decision::Keep => vec![],
    Decision::Exclude => {
      // Questions the model failed to answer come first: they reach the folder
      // whatever the exclusion list says, and a photo nobody can explain is a
      // photo nobody acts on. A question can satisfy both rules at once, so the
      // ones that follow drop anything already named.
      let mut ids = a.unanswered();
      let judged = c.judged(a);
      // The questions that cleared `review_hi` — and, when none of them did, the
      // ones the band caught instead. Not both: a wobble named beside a confident
      // answer reads as a second reason, when the honest sentence is *"this one,
      // and nothing was clearer than it"*, or *"nothing was clear, and these were
      // the objections"*.
      let clear: Vec<&'static str> = judged
        .iter()
        .filter(|(_, p)| c.out(*p))
        .map(|(id, _)| *id)
        .collect();
      let named: Vec<&'static str> = if clear.is_empty() {
        judged
          .iter()
          .filter(|(_, p)| c.unsure(*p))
          .map(|(id, _)| *id)
          .collect()
      } else {
        clear
      };
      for id in named {
        if !ids.contains(&id) {
          ids.push(id);
        }
      }
      ids
    }
  }
}

/// The decision and the questions behind it, e.g. `exclude(blur)`.
///
/// Derived from the stored probabilities rather than recorded, so the label cannot
/// drift from [`classify`] and no row needs a new field to explain itself. The one
/// sentence is what the `decisions.tsv` export of everything that left the library
/// prints, and it lives here beside [`reasons`] so no second reader can explain one
/// photo another way.
///
/// `None` when there is no decision to explain at all: the size floor wrote a rule
/// where the model did not, and a row a hand moved out of a folder the model never
/// answered for has nothing either. Each caller says which in its own words rather
/// than this function guessing.
///
/// A decision with nothing behind it is *not* `None`; it is the bare word. The two
/// are different facts and the callers act on them apart: `None` is a rule or a hand
/// moving a row the model never answered for, while `Some("exclude")` with no
/// probabilities is still the model's decision and must keep its author. A row a
/// hand moved into a folder by [`crate::manifest::Manifest::set_state`] — which
/// writes a `decision` and cannot write probabilities it does not have — is of the
/// second kind.
pub fn explain(
  decision: Option<&str>,
  answers: Option<&Answers>,
  criteria: &Criteria,
) -> Option<String> {
  let decision = decision?;
  let Some(a) = answers else {
    return Some(decision.to_string());
  };
  // A row from an older question set has probabilities for questions that no longer
  // exist. Its decision still says where the JPEG belongs, which is all there is to
  // honestly show it.
  //
  // Anything that is not `keep` is read as an exclusion, and the word itself is
  // printed verbatim either way: an explanation is derived from the answers, but
  // the decision is whatever the row says it was.
  let d = match decision {
    "keep" => Decision::Keep,
    _ => Decision::Exclude,
  };
  let fired = reasons(d, a, criteria);
  Some(if fired.is_empty() {
    decision.to_string()
  } else {
    format!("{decision}({})", fired.join(","))
  })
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
pub(crate) fn questions() -> Value {
  let mut out = Map::new();
  for q in QUESTIONS {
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
  const HI: f64 = 0.65;
  const THR: f64 = 0.5;

  fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
  }

  /// The rules a test judges by. `d()` is what an unconfigured run uses.
  fn criteria(ids: &[&str]) -> Criteria {
    Criteria::new(strings(ids), LO, HI)
  }

  fn d() -> Criteria {
    criteria(&DEFAULT_EXCLUDE)
  }

  /// Answers for the questions named, everything else a confident no.
  fn a(pairs: &[(&str, f64)]) -> Answers {
    let mut out = Answers::default();
    for q in QUESTIONS {
      let p = pairs
        .iter()
        .find(|(id, _)| *id == q.id)
        .map(|(_, p)| *p)
        .unwrap_or(0.05);
      out.insert(q.id, p);
    }
    out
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
    for q in QUESTIONS {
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
    let err = parse_answers(&resp).unwrap_err().to_string();
    assert!(err.contains("answers.portrait.noul"), "{err}");
  }

  /// The rule, stated as a test: nothing is excluded for lacking a category.
  #[test]
  fn nothing_is_excluded_for_lacking_a_category() {
    // No question fired at all — a photo these sixteen have no word for.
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

  /// At the floor it is out, under it nobody objected — and the band inside which
  /// the model was unsure no longer routes anywhere, because there is nobody left
  /// to hand an unsure answer to.
  #[test]
  fn the_floor_excludes_and_the_band_only_explains() {
    for blur in [0.35, 0.5, 0.65, 0.66] {
      assert_eq!(
        classify(&a(&[("blur", blur), ("portrait", 0.9)]), &d()),
        Decision::Exclude,
        "blur={blur}: at or above the floor, out"
      );
    }
    assert_eq!(
      classify(&a(&[("sensitive", 0.34), ("portrait", 0.9)]), &d()),
      Decision::Keep,
      "under it, nothing was objected to"
    );
  }

  /// `review_hi` does not decide where the photo goes. It decides what is honest
  /// to say about the exclusion: name the question that cleared the bar, and when
  /// none did, name the wobbles that did instead — a photo excluded on `blur=0.4`
  /// has no single clear reason, and `blur,screenshot` is the answer.
  #[test]
  fn a_confident_answer_is_what_reasons_names() {
    let both = a(&[("blur", 0.95), ("screenshot", 0.5)]);
    assert_eq!(reasons(Decision::Exclude, &both, &d()), ["blur"]);
    // The confident question first, whatever the order the answers came in.
    let reversed = a(&[("screenshot", 0.5), ("blur", 0.95)]);
    assert_eq!(
      reasons(Decision::Exclude, &reversed, &d()),
      ["blur"],
      "and the reason does not depend on the order the answers arrived in"
    );
    let wobbling = a(&[("blur", 0.4), ("screenshot", 0.5)]);
    assert_eq!(
      reasons(Decision::Exclude, &wobbling, &d()),
      ["screenshot", "blur"],
      "strongest first, as `judged` orders them"
    );
    assert!(
      reasons(Decision::Keep, &a(&[("blur", 0.2)]), &d()).is_empty(),
      "and a photo nobody objected to has no reason to give"
    );
  }

  /// The categories can wobble as much as they like. A question that is not on
  /// the list cannot reach the decision at all, which is what keeps a dozen
  /// overlapping questions from throwing out the library.
  #[test]
  fn unlisted_questions_cannot_reach_the_decision() {
    let mut pairs: Vec<(&str, f64)> = QUESTIONS
      .iter()
      .filter(|q| !DEFAULT_EXCLUDE.contains(&q.id))
      .map(|q| (q.id, 0.5))
      .collect();
    assert_eq!(pairs.len(), 12, "every question nobody excludes");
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

  /// The exclusion has to still be explainable after the run that produced it is
  /// gone. A dropped non-answer is indistinguishable from never having asked, so
  /// the row would come back with fifteen numbers and nothing to say for itself —
  /// and a photo nobody can explain gets filed back into `final/` on a guess.
  #[test]
  fn a_missing_answer_is_stored_as_one() {
    let mut asked = Answers::default();
    asked.insert("nature", f64::NAN);
    asked.insert("portrait", 0.9);
    let json = asked.to_json();
    assert!(json.contains("\"nature\":null"), "{json}");

    let back = Answers::from_json(&json).expect("reads back");
    assert_eq!(classify(&back, &d()), Decision::Exclude);
    assert_eq!(
      reasons(Decision::Exclude, &back, &d()),
      ["nature"],
      "and not a bare `exclude` with no question behind it"
    );
    assert_eq!(
      explain(Some("exclude"), Some(&back), &d()).as_deref(),
      Some("exclude(nature)"),
      "`portrait=0.9` was never the reason this is out"
    );
  }

  /// A `blur` the model never answered still goes out — there is nobody left to ask
  /// — but it is named first, and once: not once for the gap and once for the band
  /// it cannot possibly be in.
  #[test]
  fn a_missing_answer_is_named_as_the_reason() {
    let a = a(&[("blur", f64::NAN), ("portrait", 0.9)]);
    assert_eq!(classify(&a, &d()), Decision::Exclude);
    assert_eq!(reasons(Decision::Exclude, &a, &d()), ["blur"]);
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
    assert!(reasons(Decision::Exclude, &older, &d()).is_empty());
  }

  #[test]
  fn reasons_name_the_questions_that_decided_it() {
    let blurry = a(&[("portrait", 0.9), ("blur", 0.8)]);
    assert_eq!(classify(&blurry, &d()), Decision::Exclude);
    assert_eq!(reasons(Decision::Exclude, &blurry, &d()), ["blur"]);

    let sharp = a(&[("portrait", 0.9)]);
    assert_eq!(classify(&sharp, &d()), Decision::Keep);
    assert!(reasons(Decision::Keep, &sharp, &d()).is_empty());
  }

  /// The two kinds of "nothing to read" are different facts, and one of them keeps
  /// its author. No decision at all is a rule or a hand; a decision with no
  /// probabilities beside it — handed a folder by `set_state`, which writes a
  /// decision and cannot write answers it does not have — is still the model's
  /// answer. Collapsing the second into the first is what let the export append
  /// `by hand` to a decision no hand made.
  #[test]
  fn a_decision_without_probabilities_is_still_a_decision() {
    assert_eq!(explain(None, None, &d()), None);
    assert_eq!(
      explain(Some("exclude"), None, &d()).as_deref(),
      Some("exclude")
    );

    // With probabilities the same word carries the questions behind it.
    let blurry = a(&[("blur", 0.8)]);
    assert_eq!(
      explain(Some("exclude"), Some(&blurry), &d()).as_deref(),
      Some("exclude(blur)")
    );
  }

  /// All of them, strongest first. A photo can be objected to three times over
  /// and the count is the honest answer: the person deciding whether to move it
  /// back wants to know everything the model minded about, not just the loudest.
  #[test]
  fn an_exclusion_names_everything_that_objected() {
    let shot = a(&[("screenshot", 0.9)]);
    assert_eq!(classify(&shot, &d()), Decision::Exclude);
    assert_eq!(
      reasons(Decision::Exclude, &shot, &d()),
      ["screenshot"]
    );

    let both = a(&[("document", 0.9), ("sensitive", 0.8)]);
    assert_eq!(
      reasons(Decision::Exclude, &both, &d()),
      ["document", "sensitive"]
    );

    // A question that is not on the list is not a reason, however sure its
    // answer was.
    let sure_of_many = a(&[("document", 0.95), ("nature", 0.9)]);
    assert_eq!(
      reasons(
        Decision::Exclude,
        &sure_of_many,
        &criteria(&["document"])
      ),
      ["document"]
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
  /// joined `nature`, `travel` became `urban`, `event` became `occasion` — and a
  /// row asked under an older set must age into the new one quietly: read for
  /// what it still has, silent about the rest, never re-decided on numbers the
  /// current questions would not have produced.
  #[test]
  fn retired_questions_are_read_for_nothing() {
    let older = Answers::from_json(
      r#"{"person":0.95,"group":0.8,"wildlife":0.7,"travel":0.9,"event":0.6,"child":0.9,"blur":0.02}"#,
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
