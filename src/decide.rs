use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::fmt::Display;
use std::time::Duration;
use ureq::Error as UreqError;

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
            "instructions": "Is the photo blurry or distorted because of an accidental mistake, not an artistic choice?",
            "criteria": {
                "true": "a mistake: out of focus, camera shake, lens smudge",
                "false": "sharp, or the blur or distortion looks intentional or artistic"
            }
        }
    })
}

/// Turn probabilities into a decision. Any probability inside the review band
/// means "ask a human"; otherwise each question is decided at `threshold`.
pub fn classify(p: Probabilities, review_lo: f64, review_hi: f64, threshold: f64) -> Decision {
    let vals = [p.keep, p.sensitive, p.blur];
    if vals
        .iter()
        .any(|v| v.is_nan() || (*v >= review_lo && *v <= review_hi))
    {
        return Decision::Review;
    }
    if p.keep >= threshold && p.sensitive < threshold && p.blur < threshold {
        Decision::Keep
    } else {
        Decision::Exclude
    }
}

/// How many times to ask about one photo before giving up on it.
const ATTEMPTS: u32 = 3;

/// The HTTP status if the server answered at all; `None` means the request never
/// got an answer (name lookup, reset, timeout).
fn status_of(err: &UreqError) -> Option<u16> {
    match err {
        UreqError::StatusCode(code) => Some(*code),
        _ => None,
    }
}

/// One request is a single forward pass, so a retry is cheap and a dropped
/// photo is not. A 4xx is our payload's fault and will fail identically, so
/// only trouble (`None`), 429 and 5xx are worth another go.
fn retryable(status: Option<u16>) -> bool {
    match status {
        None => true,
        Some(429) => true,
        Some(status) => (500..600).contains(&status),
    }
}

fn retry_now(err: &impl Display, attempt: u32) {
    eprintln!("model request failed (attempt {attempt}/{ATTEMPTS}): {err}; retrying");
    std::thread::sleep(Duration::from_secs(u64::from(attempt)));
}

/// Ask the decision model about one JPEG. One forward pass, zero output
/// tokens, three probabilities back.
pub fn ask(agent: &ureq::Agent, url: &str, jpeg: &[u8]) -> Result<Probabilities> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let b64 = STANDARD.encode(jpeg);
    let body = json!({
        "state": null,
        "images": [format!("data:image/jpeg;base64,{b64}")],
        "questions": questions(),
    });
    let endpoint = format!("{}/v1/systemone", url.trim_end_matches('/'));
    let mut attempt = 1u32;
    let resp: Value = loop {
        match agent.post(endpoint.as_str()).send_json(&body) {
            Ok(mut sent) => match sent.body_mut().read_json::<Value>() {
                Ok(v) => break v,
                // Only a 2xx body reaches `read_json`, so a failure here is a
                // truncated read rather than a rejected request.
                Err(e) if attempt < ATTEMPTS => {
                    retry_now(&e, attempt);
                    attempt += 1;
                }
                Err(e) => {
                    return Err(anyhow!(e).context(format!("reading response from {endpoint}")))
                }
            },
            Err(e) if attempt < ATTEMPTS && retryable(status_of(&e)) => {
                retry_now(&e, attempt);
                attempt += 1;
            }
            Err(e) => return Err(anyhow!(e).context(format!("POST {endpoint}"))),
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
    fn decision_strings() {
        assert_eq!(Decision::Keep.as_str(), "keep");
        assert_eq!(Decision::Review.as_str(), "review");
        assert_eq!(Decision::Exclude.as_str(), "exclude");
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
