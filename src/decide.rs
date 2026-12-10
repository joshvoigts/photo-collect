use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::time::Duration;

/// Calibrated P(true) for each of the three questions.
#[derive(Debug, Clone, Copy)]
pub struct Probabilities {
    pub keep: f64,
    pub sensitive: f64,
    pub blur: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Keep,
    Review,
    Exclude,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Keep => "keep",
            Decision::Review => "review",
            Decision::Exclude => "exclude",
        }
    }
}

/// The three questions asked of every unique photo. `noul` questions return
/// P(true); the criteria pin down what yes/no mean for a small model.
fn questions() -> Value {
    json!({
        "keep": {
            "type": "noul",
            "instructions": "Is this an intentionally taken photograph of people, nature, wildlife, or art?",
            "criteria": {
                "true": "a keeper: people, nature, wildlife, or an artsy/compositional photograph",
                "false": "not a photograph (screenshot, scan, receipt, document, meme) or not of people, nature, wildlife, or art"
            }
        },
        "sensitive": {
            "type": "noul",
            "instructions": "Does the photo contain nudity, an embarrassing candid, or visible private information?",
            "criteria": {
                "true": "nudity, underwear or bathroom candid, embarrassing pose or clothing, or readable PII: license plate, document, screen with text, address numbers",
                "false": "none of the above"
            }
        },
        "blur": {
            "type": "noul",
            "instructions": "Is this photo ruined by accidental blur, to the point that what it shows is no longer recognizable?",
            "criteria": {
                "true": "a wasted shot: motion blur, badly missed focus, or a smeared lens that leaves the subject or scene unrecognizable",
                "false": "the subject and the scene are recognizable, however soft, grainy, or otherwise imperfect the photo is"
            }
        }
    })
}

/// The questions in the order `Probabilities` stores them.
const QUESTIONS: [&str; 3] = ["keep", "sensitive", "blur"];

fn vals(p: Probabilities) -> [f64; 3] {
    [p.keep, p.sensitive, p.blur]
}

/// A probability no answer can resolve is as uncertain as one in the band, so
/// both mean "ask a human". One definition, used by `classify` and `reasons`.
fn in_band(v: f64, lo: f64, hi: f64) -> bool {
    v.is_nan() || (v >= lo && v <= hi)
}

/// Turn probabilities into a decision. Any probability inside the review band
/// means "ask a human"; otherwise each question is decided at `threshold`.
pub fn classify(p: Probabilities, review_lo: f64, review_hi: f64, threshold: f64) -> Decision {
    if vals(p).iter().any(|v| in_band(*v, review_lo, review_hi)) {
        return Decision::Review;
    }
    if p.keep >= threshold && p.sensitive < threshold && p.blur < threshold {
        Decision::Keep
    } else {
        Decision::Exclude
    }
}

/// Which question put a photo where it is, as question names. Derived from the
/// stored probabilities rather than recorded, so the label cannot drift from
/// `classify` and no row needs a new field to explain itself.
///
/// A `Review` is explained by the questions sitting in the band; an `Exclude`
/// by the ones that failed the threshold. Both are reported in full, because a
/// photo can be excluded twice over and the count is the honest answer.
pub fn reasons(
    decision: Decision,
    p: Probabilities,
    review_lo: f64,
    review_hi: f64,
    threshold: f64,
) -> Vec<&'static str> {
    let vals = vals(p);
    let fired = |i: usize| match decision {
        Decision::Keep => false,
        Decision::Review => in_band(vals[i], review_lo, review_hi),
        // keep has to be true; sensitive and blur have to be false.
        Decision::Exclude => {
            if i == 0 {
                vals[0] < threshold
            } else {
                vals[i] >= threshold
            }
        }
    };
    QUESTIONS
        .iter()
        .enumerate()
        .filter(|(i, _)| fired(*i))
        .map(|(_, q)| *q)
        .collect()
}

/// How many times to ask about one photo before giving up on it.
const ATTEMPTS: u32 = 3;

/// A failed attempt: what to show the operator, and whether asking again could
/// plausibly help.
struct Failure {
    message: String,
    worth_retrying: bool,
}

/// One request is a single forward pass, so a retry is cheap and a dropped
/// photo is not. A 4xx is our payload's fault and will fail identically, so
/// only trouble (no answer at all), 429 and 5xx are worth another go.
fn retryable(status: Option<u16>) -> bool {
    match status {
        None => true,
        Some(429) => true,
        Some(status) => (500..600).contains(&status),
    }
}

fn retry_now(err: &str, attempt: u32) {
    eprintln!("model request failed (attempt {attempt}/{ATTEMPTS}): {err}; retrying");
    std::thread::sleep(Duration::from_secs(u64::from(attempt)));
}

/// The status is read here rather than by ureq's `http_status_as_error`, which
/// reports the bare code: when the server rejects a photo it says why in the
/// body ("image too large", "unknown question"), and that sentence is the only
/// thing that makes a per-photo error actionable.
fn post(agent: &ureq::Agent, endpoint: &str, body: &Value) -> Result<Value, Failure> {
    let transport = |e: ureq::Error| Failure {
        message: e.to_string(),
        worth_retrying: retryable(None),
    };
    let mut resp = agent.post(endpoint).send_json(body).map_err(transport)?;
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

/// `[model].url` is the server's base URL, but pasting llama-server's
/// OpenAI-compatible `/v1` prefix along with it is an easy mistake and a costly
/// one: every photo in the run comes back 404, because the path we build is
/// `{base}/v1/systemone`. Accepting both spellings costs three lines.
fn systemone_endpoint(url: &str) -> String {
    let mut base = url.trim_end_matches('/');
    while let Some(stripped) = base.strip_suffix("/v1") {
        base = stripped;
    }
    format!("{base}/v1/systemone")
}

/// Ask the decision model about one JPEG. One forward pass, zero output
/// tokens, three probabilities back.
pub fn ask(agent: &ureq::Agent, url: &str, model: &str, jpeg: &[u8]) -> Result<Probabilities> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let b64 = STANDARD.encode(jpeg);
    let body = json!({
        // Required by llama-server's OpenAI-compatible layer, which rejects a
        // request without it even though the value is never used.
        "model": model,
        "state": null,
        "images": [format!("data:image/jpeg;base64,{b64}")],
        "questions": questions(),
    });
    let endpoint = systemone_endpoint(url);
    let mut attempt = 1u32;
    let resp: Value = loop {
        match post(agent, &endpoint, &body) {
            Ok(v) => break v,
            Err(f) if attempt < ATTEMPTS && f.worth_retrying => {
                retry_now(&f.message, attempt);
                attempt += 1;
            }
            Err(f) => return Err(anyhow!(f.message).context(format!("POST {endpoint}"))),
        }
    };
    let noul = |key: &str| -> Result<f64> {
        resp["answers"][key]["noul"]
            .as_f64()
            .with_context(|| format!("response missing answers.{key}.noul: {resp}"))
    };
    Ok(Probabilities {
        keep: noul("keep")?,
        sensitive: noul("sensitive")?,
        blur: noul("blur")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LO: f64 = 0.35;
    const HI: f64 = 0.65;
    const THR: f64 = 0.5;

    fn p(keep: f64, sensitive: f64, blur: f64) -> Probabilities {
        Probabilities {
            keep,
            sensitive,
            blur,
        }
    }

    #[test]
    fn confident_keep() {
        assert_eq!(classify(p(0.9, 0.05, 0.02), LO, HI, THR), Decision::Keep);
    }

    #[test]
    fn confident_exclude_sensitive() {
        assert_eq!(classify(p(0.9, 0.8, 0.1), LO, HI, THR), Decision::Exclude);
    }

    #[test]
    fn confident_exclude_genre() {
        assert_eq!(classify(p(0.2, 0.05, 0.05), LO, HI, THR), Decision::Exclude);
    }

    #[test]
    fn uncertain_band_goes_to_review() {
        assert_eq!(classify(p(0.5, 0.1, 0.1), LO, HI, THR), Decision::Review);
        assert_eq!(classify(p(0.9, 0.5, 0.1), LO, HI, THR), Decision::Review);
        assert_eq!(classify(p(0.9, 0.05, 0.64), LO, HI, THR), Decision::Review);
        // Band edges are inclusive.
        assert_eq!(classify(p(0.35, 0.05, 0.05), LO, HI, THR), Decision::Review);
        assert_eq!(classify(p(0.65, 0.05, 0.05), LO, HI, THR), Decision::Review);
        // Just outside the band: resolved by the threshold, not reviewed.
        assert_eq!(
            classify(p(0.34, 0.05, 0.05), LO, HI, THR),
            Decision::Exclude
        );
        assert_eq!(classify(p(0.3, 0.05, 0.05), LO, HI, THR), Decision::Exclude);
    }

    #[test]
    fn nan_goes_to_review() {
        assert_eq!(
            classify(p(f64::NAN, 0.1, 0.1), LO, HI, THR),
            Decision::Review
        );
    }

    #[test]
    fn reasons_name_the_question_that_disagreed() {
        // The burst from the field data: a keeper the model thought was blurry.
        let blurry = p(0.99, 0.01, 0.87);
        assert_eq!(classify(blurry, LO, HI, THR), Decision::Exclude);
        assert_eq!(
            reasons(Decision::Exclude, blurry, LO, HI, THR),
            vec!["blur"]
        );
        // Same photo, but the blur answer landed in the band.
        let unsure = p(0.99, 0.07, 0.41);
        assert_eq!(classify(unsure, LO, HI, THR), Decision::Review);
        assert_eq!(reasons(Decision::Review, unsure, LO, HI, THR), vec!["blur"]);
        // More than one question can fire, and both are worth showing.
        let double = p(0.2, 0.8, 0.9);
        assert_eq!(classify(double, LO, HI, THR), Decision::Exclude);
        assert_eq!(
            reasons(Decision::Exclude, double, LO, HI, THR),
            vec!["keep", "sensitive", "blur"]
        );
        // A keeper needs no explanation.
        let sharp = p(0.9, 0.05, 0.02);
        assert_eq!(classify(sharp, LO, HI, THR), Decision::Keep);
        assert!(reasons(Decision::Keep, sharp, LO, HI, THR).is_empty());
        // A probability that is not a number explains itself the same way.
        let broken = p(f64::NAN, 0.1, 0.1);
        assert_eq!(classify(broken, LO, HI, THR), Decision::Review);
        assert_eq!(reasons(Decision::Review, broken, LO, HI, THR), vec!["keep"]);
    }

    #[test]
    fn decision_strings() {
        assert_eq!(Decision::Keep.as_str(), "keep");
        assert_eq!(Decision::Review.as_str(), "review");
        assert_eq!(Decision::Exclude.as_str(), "exclude");
    }

    #[test]
    fn server_url_may_carry_the_v1_prefix() {
        for url in [
            "http://192.0.2.50:8080",
            "http://192.0.2.50:8080/",
            "http://192.0.2.50:8080/v1",
            "http://192.0.2.50:8080/v1/",
        ] {
            assert_eq!(
                systemone_endpoint(url),
                "http://192.0.2.50:8080/v1/systemone",
                "{url} should reach the same endpoint"
            );
        }
        // A path prefix that is part of the deployment is kept.
        assert_eq!(
            systemone_endpoint("http://host:8080/llama"),
            "http://host:8080/llama/v1/systemone"
        );
    }

    #[test]
    fn only_transient_model_failures_are_retried() {
        assert!(retryable(None), "a reset or timeout is worth another try");
        assert!(retryable(Some(429)));
        assert!(retryable(Some(503)));
        assert!(
            !retryable(Some(400)),
            "a bad payload fails the same way twice"
        );
        assert!(!retryable(Some(404)));
    }
}
