//! The run: a queue of sources, a pool of workers, and the passes that follow.
//!
//! The only module here with a side effect: read the sources, decode, dedupe, ask,
//! place. Where the folders are is [`crate::dirs`]; what the folders say is
//! [`crate::rebuild`]; what a model is allowed to see is [`crate::model`]. [`run`]
//! turns config and flags into the two models a run may speak to, and [`ingest`] is
//! the seam they come in through — so where a photo lands is testable.
//!
//! Why the after-run passes stay in this file rather than each getting a module:
//! [docs/internals.md](../docs/internals.md#pipeline).

use crate::cluster;
use crate::config::{Config, NearPolicy};
use crate::decide::{self, Answers, Criteria, Decision};
use crate::decode;
use crate::decode::Format;
use crate::describe;
use crate::dirs::{canonical, Dirs, Folder};
use crate::manifest::{
  HashIndex, Manifest, Record, Status, CAPTION_PROMPT, CRITERIA,
};
#[cfg(test)]
use crate::model::FakeJudge;
use crate::model::{Http, Judge, Prompt, Writer};
use crate::naming;
use crate::occasion;
use crate::phash;
use crate::provenance;
use crate::rebuild::{Move, Recon};
use crate::thumbs::{self, Sink};
use crate::walk::{self, Found};
use anyhow::{anyhow, bail, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy)]
pub struct Options {
  pub dry_run: bool,
}

/// Which keepers a run describes, if any.
///
/// Nobody asks for this any more: `[describe].enabled` says whether captions are
/// written at all, and [`manifest::CAPTION_PROMPT`] says whether the ones already
/// written were written under the prompt now in the binary. [`captions`] reads the
/// two and answers; the third variant is what a changed prompt produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Captions {
  /// `[describe].enabled` is off. The default.
  Off,
  /// Keepers whose `photos.alt` is NULL. The column is its own resume marker, so
  /// this is both the overnight pass and the one that continues it.
  Missing,
  /// Every keeper: the prompt in this binary is not the one the library's captions
  /// were written under, so every sentence on record is an answer to a different
  /// question.
  All,
}

#[derive(Debug, Default)]
pub struct Summary {
  /// Source files the walk found under every root it searched. Every other count
  /// here is a subset of this one; [`Summary::untouched`] is the remainder.
  pub scanned: usize,
  /// Photos the run decided it owed something to: the queue.
  ///
  /// Named `queued` because that is the word every other pass in this tool already
  /// uses for "a piece of work this run has taken on" (`captions: N keepers
  /// queued`, `names: N occasions queued`), and because the same number was spelled
  /// three ways until now — `todo` in the field, `queued` on the line, `to process`
  /// on a dry run.
  ///
  /// It is *not* a promise to convert anything. A queued photo is one whose row or
  /// folder asked a question; the content hash then answers most of them, and the
  /// `queued:` line printed at the front says how many of each kind there were.
  pub queued: usize,
  /// Photos this run handed to the *decision* model.
  ///
  /// The one number on the line that measures money rather than files, and the only
  /// one that answers the question a re-run always raises: the queue holds 25,000
  /// photos, and how many of them cost a request? `wrote` cannot answer it, because
  /// a JPEG re-rendered out of its own row and a JPEG bought with sixteen new
  /// answers are the same `wrote`. This counts photos handed over, not replies that
  /// came back, so a run against a dead endpoint still reports what it spent — which
  /// is also why the word is `asked` and not `decided`: an unanswered request was
  /// still asked, and decided nothing.
  ///
  /// It is a floor on the request count rather than the request count: the client
  /// retries one ask up to three times on transport trouble and 429/5xx, so a flaky
  /// endpoint costs more calls than this says. Counting attempts instead would make
  /// the number move with the retry policy rather than with the library.
  ///
  /// The decision endpoint only. Captions and occasion names are slow in wall-clock
  /// terms and report their own counts at the end of a run.
  pub asked: usize,
  pub gone: usize,
  /// Source roots this run did not fully scan: missing ones, and ones the
  /// walk found no photos under. Their rows are left alone.
  pub skipped_roots: usize,
  /// JPEGs this run wrote, into either folder.
  ///
  /// `wrote`, and not the word the status column uses. `placed` means "standing in
  /// `final/`" everywhere else in this tool — in `Status::Placed`, in `stats`, in
  /// `occasions` — and this count never meant that: it counts exclusions too, so
  /// one word was carrying two meanings, and `placed 588 (exclude 12)` argued with
  /// itself. What happened to the photo is `wrote`; where it landed is the
  /// `final`/`exclude` split beside it; what it cost is `asked`.
  ///
  /// Duplicates are not in here (they own no file), and neither is a photo this
  /// build cannot decode. `keepers + exclusions + too_small = wrote`, which
  /// [`Summary::line`] spells as one parenthesised group so the arithmetic is
  /// visible.
  pub wrote: usize,
  pub dup_exact: usize,
  pub dup_near: usize,
  /// Of the photos this run wrote, the ones that landed in `final/`.
  ///
  /// A *folder* count, not a `decision` count: see [`Summary::exclusions`] for the
  /// one case where the two part company.
  pub keepers: usize,
  /// Of the photos this run wrote, the ones that landed in `exclude/`, less those
  /// counted under [`Summary::too_small`].
  ///
  /// Both halves of the folder split count folders rather than the `decision`
  /// column, because the folders are the record: a refill of a hand's veto carries
  /// `decision = keep` and goes out, and a line that reported it under `final`
  /// would disagree with the directory the operator can `ls`.
  pub exclusions: usize,
  /// Photos excluded by the size floor, before the model was asked.
  ///
  /// Carved out of the `exclude/` count on purpose: the floor and the answers
  /// answer different questions — what your `[output].min_long_side` did, and what
  /// the model said — and one number cannot report both.
  pub too_small: usize,
  /// Photos this build cannot decode at all: a HEIC without `heic`, a RAW
  /// without `raw`. The number exists because the alternative is a run that
  /// prints `errors 0` about three thousand files it never opened, and because
  /// what they are waiting for is a different binary — which no flag of ours
  /// supplies, so an operator has to be the one to go and build it.
  ///
  /// Per-run, like every other number on this line, so tomorrow's run records
  /// nothing new and prints zero. The standing count — how many rows are still
  /// waiting, whatever this run did — is read off the rows instead: `stats`
  /// under `unsupported:`, and the tail [`Summary::idle`] grows on the run that
  /// has nothing else to report, which is the run where a zero here would be
  /// most easily read as "all done".
  pub unsupported: usize,
  pub errors: usize,
  /// Rows the cascade moved to a new path: the same photo, renamed parent,
  /// restored copy. A rename asks the model nothing and, for a row that already has
  /// its JPEG, encodes nothing either. A row that was still owed a photo keeps that
  /// debt and this run pays it, so a rename can show up under `wrote` as well — and
  /// a run that only moved rows shows `renamed` with no `wrote` at all.
  pub renamed: usize,
  /// Rows whose `(size, mtime)` was refreshed because the content hash said these
  /// are the bytes the row already had. What a touched tree costs instead of a
  /// re-ingest, which is the number that says rule 1 and rule 2 did their job.
  ///
  /// One stem at every layer now — `rekeyed` in the counter, `rekeyed` here, and
  /// `re-keyed` on the `cascade:` line, hyphenated because a person is reading a
  /// sentence rather than a field name. It used to be `touched` in the worker,
  /// which read like the opposite of [`Summary::untouched`] while counting
  /// something quite different.
  pub rekeyed: usize,
  /// Keepers whose packet was rewritten to name the path their source moved to.
  /// The only files the cascade writes, and the only thing a rename costs a library
  /// that has already been stamped: one full read and one full write each, which is
  /// why a renamed share is worth knowing about even when nothing was re-encoded.
  pub restamped: usize,
  /// What the folders said that the rows did not, as this run read them at the front:
  /// the same list `rebuild --dry-run` prints, from the same function, at the run's
  /// cheaper cost — one `stat` per row and one packet per file whose name no row
  /// claims.
  ///
  /// It rides on the summary rather than being printed and dropped because it is the
  /// only way to hold the two readers to one reading of the library, which is what
  /// `rebuild` absorbing `check` promised: a run that settled a drift the report never
  /// mentioned, or a report that named one no run would act on, are both invisible
  /// without it. The moves among it are applied before this run queues anything, so
  /// what is here is what it found, not what it left.
  pub folders: Recon,
  /// The run stopped with this many photos still in the queue: `None` for every
  /// run that did what it meant to, *and* for a streak that arrived after the queue
  /// had drained.
  ///
  /// Two streaks can set it — eight photos in a row the decision model did not
  /// answer, or eight in a row whose sources could not be read — and
  /// [`Summary::stop_by_source`] says which one this was.
  ///
  /// A state rather than a count, which is why it is an option and not a number:
  /// `Some(0)` would be a stop that left nothing behind, and the sentence it feeds
  /// — how many are owed, and that the captions were skipped for it — would be
  /// describing a hole the run did not make. It rides on the summary because the
  /// command needs it too: a stopped run did not do its job, and a nightly ingest
  /// nobody reads is a nightly ingest that has to say so with its exit status.
  ///
  /// The photos left behind are not marked. They were never opened, so their rows
  /// are exactly what yesterday's run wrote — which is what makes an early stop as
  /// cheap to recover from as restarting the server and running again.
  pub stopped: Option<usize>,
  /// Which streak set [`Summary::stopped`]: `true` when source reads stopped the
  /// run, `false` when the decision model did.
  ///
  /// Read only by [`Summary::stopped_line`], which is the one place the reason is
  /// put into words. A plain flag rather than an enum because there are two
  /// streaks and both are already modelled by their own health counter — the
  /// summary is a report, not a third place for the rule to live.
  pub stop_by_source: bool,
}

impl Summary {
  /// The line an ingest prints: every number the run has, in the order the run
  /// earns them — the walk, the queue, the spend, the writes, the dedup, the
  /// failures, the retirements.
  ///
  /// It lives with the struct because it is the one place the run's own numbers
  /// are read: spelled out in `main` instead, a counter added to `Summary` would
  /// print nothing, and a summary line that quietly leaves a number out is a
  /// summary line that lies. The cascade's three are [`Summary::cascade`]'s, and
  /// the walk's are shared with [`Summary::preview`] and [`Summary::idle`].
  ///
  /// Read left to right it is also the run's whole story in four questions: how
  /// much did you look at (`scanned`), how much did you need to do (`untouched`,
  /// `queued`), what did it cost (`asked`), and what is different on disk now
  /// (`wrote` and where it landed).
  pub fn line(&self) -> String {
    format!(
      "scanned {} · untouched {} · queued {} · asked {} · wrote {} {} · {} · unsupported {} · errors {} · gone {}{}",
      self.scanned,
      self.untouched(),
      self.queued,
      self.asked,
      self.wrote,
      self.landed(),
      self.dup(),
      self.unsupported,
      self.errors,
      self.gone,
      self.skipped()
    )
  }

  /// The photos the walk found and the queue had no use for: their rows matched
  /// their files and their folders, so they were never opened.
  ///
  /// This subtraction is the whole "a re-run is cheap" claim, and until now it was
  /// the one number on the page an operator had to work out — `scanned 42279 ·
  /// queued 25159` says 17120 only to somebody holding a calculator.
  ///
  /// Called *untouched* rather than *unchanged* because it is a claim about this
  /// run, not about the bytes: every file in here was left unopened, which is what
  /// the cache key bought, and a row whose status this build cannot read sits in
  /// here too — left alone, not verified as the same photo.
  ///
  /// A stopped run under-reports it on purpose: the photos still in its queue were
  /// never opened either, and [`Summary::stopped_line`] counts them where they
  /// belong, beside the reason.
  pub fn untouched(&self) -> usize {
    self.scanned.saturating_sub(self.queued)
  }

  /// Where the run's writes landed, in the folders' own words: `(final 576 ·
  /// exclude 12 · small 0)`.
  ///
  /// Printed as one group beside `wrote`, and always printed, because `wrote` on
  /// its own is the ambiguous word it was: the split is what makes it mean "files
  /// written" rather than "keepers".
  fn landed(&self) -> String {
    format!(
      "(final {} · exclude {} · small {})",
      self.keepers, self.exclusions, self.too_small
    )
  }

  /// `dup 46 (exact 10 · near 36)`, or just `dup 0`.
  ///
  /// The total is the number the line has to carry; the split is detail, and a
  /// line with two permanent numbers for one idea is a line where both get
  /// sannmed. Unlike [`Summary::landed`], then, the paren comes and goes — which
  /// is right for a different reason: nobody ever misread what `dup` meant.
  fn dup(&self) -> String {
    let both = self.dup_exact + self.dup_near;
    if both == 0 {
      "dup 0".to_string()
    } else {
      format!(
        "dup {both} (exact {} · near {})",
        self.dup_exact, self.dup_near
      )
    }
  }

  /// What a `--dry-run` prints: what the walk found and what a real run would
  /// queue, in the same words the real run uses, and nothing about decisions it
  /// never made.
  pub fn preview(&self) -> String {
    let tail = self.skipped();
    format!(
      "scanned {} photos · {} untouched · {} queued{}",
      self.scanned,
      self.untouched(),
      self.queued,
      tail
    )
  }

  /// What a run with nothing queued prints: the queue's own word, and how many
  /// photos it therefore left unopened. The library's size belongs on this line
  /// because this is the line a nightly ingest prints, and "nothing queued" about
  /// a share that did not mount is exactly the reassurance nobody asked for.
  ///
  /// The retirements ride at the end because they are the only thing such a run can
  /// report having done, and a source tree that went quiet is news precisely when
  /// nothing else is.
  ///
  /// `unreadable` is handed in rather than taken from `self`, and that is the
  /// point of it: it is the one number on this line the run did not earn. It
  /// counts the rows waiting on a decoder this binary was not built with, which
  /// is a fact about the library and the reader together, while
  /// [`Summary::unsupported`] counts what *this* run recorded — and a run with
  /// nothing queued recorded nothing, so reading the second number off the first
  /// would have this line tell someone with three thousand RAWs on a share that
  /// there is nothing left to do. That is the one thing it must never say, and it
  /// costs one indexed count on the one run with nothing else to spend.
  pub fn idle(&self, unreadable: usize) -> String {
    let gone = if self.gone > 0 {
      format!(" · {} recorded gone", self.gone)
    } else {
      String::new()
    };
    // Phrased about the build, not the photos, because that is what the reader
    // has to go and change.
    let waiting = if unreadable > 0 {
      format!(" · {unreadable} rows this build cannot read")
    } else {
      String::new()
    };
    format!(
      "nothing queued · {} photos untouched{}{}{}",
      self.untouched(),
      self.skipped(),
      gone,
      waiting
    )
  }

  /// The tail an ingest's summary grows when the cascade moved rows: printed
  /// only when it did, because a line that prints on every run is a line that
  /// stops being read, and because `renamed 0` next to `gone 0` would read like
  /// two things that nearly happened rather than one that did not need to.
  ///
  /// `re-stamped` rides along only when packets were rewritten, which is the run
  /// where the library's files changed as well as its rows — the one an operator
  /// comparing a backup against last night's would otherwise have no way to
  /// account for.
  pub fn cascade(&self) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (count, word) in [
      (self.renamed, "renamed"),
      (self.rekeyed, "re-keyed"),
      (self.restamped, "re-stamped"),
    ] {
      if count > 0 {
        parts.push(format!("{count} {word}"));
      }
    }
    parts.join(" · ")
  }

  /// The line a stopped run prints under its summary, and nothing at all when the
  /// run did what it meant to.
  ///
  /// This `Option` is also what the command exits non-zero on, so the sentence and
  /// the status are one decision rather than two that have to be kept in step.
  ///
  /// Phrased about the thing to go and check rather than about the photos, because
  /// that is what has to be fixed — a photo essentially cannot refuse a model
  /// request, and a readable file does not become unreadable by itself, so eight
  /// in a row is a fact about what holds the photos: `[model].url` for an answered
  /// streak, the mounts behind `[paths].sources` for a read one. The individual
  /// reasons are *not* repeated here: the worker printed each one beside its own
  /// path as it failed, and a stop is a claim about the pattern rather than about
  /// any one photo.
  ///
  /// The photos left in the queue are named as owed rather than lost, because that
  /// is what they are: a stopped run wrote nothing for them, so restarting the
  /// server (or the share) and running again is the whole recovery.
  pub fn stopped_line(&self) -> Option<String> {
    let left = self.stopped?;
    if self.stop_by_source {
      return Some(format!(
        "stopped: {} photos in a row could not be read from their sources, so \
         the other {left} wait for the next run — as do the captions and the \
         occasion names · check that every root in [paths].sources is mounted; \
         each reason is printed above, beside its own path",
        SOURCE_ABORT_AFTER
      ));
    }
    Some(format!(
      "stopped: {} photos in a row got no answer from the decision model, so \
       the other {left} wait for the next run — as do the captions and the \
       occasion names · check [model].url and [model].name; each reason is \
       printed above, beside its own path",
      describe::ABORT_AFTER
    ))
  }

  /// Fold a set of counts into the numbers the walk produced.
  ///
  /// `ingest` knows the queue's half of a summary before the workers start and the
  /// counters' half only once they finish, and this is where the two meet. Every
  /// field adds, because every field counts something a run did once: the walk's
  /// numbers are empty in what the workers hand back and the counters' are empty in
  /// what they were handed, so no field has to be named as an exception — which is
  /// the point. A counter added to `Summary` needs no third thought here.
  fn absorb(&mut self, counts: Summary) {
    self.scanned += counts.scanned;
    self.queued += counts.queued;
    self.asked += counts.asked;
    self.gone += counts.gone;
    self.skipped_roots += counts.skipped_roots;
    self.wrote += counts.wrote;
    self.dup_exact += counts.dup_exact;
    self.dup_near += counts.dup_near;
    self.keepers += counts.keepers;
    self.exclusions += counts.exclusions;
    self.too_small += counts.too_small;
    self.unsupported += counts.unsupported;
    self.errors += counts.errors;
    self.renamed += counts.renamed;
    self.rekeyed += counts.rekeyed;
    self.restamped += counts.restamped;
    // The two fields that are not counts, and so the two that do not add: they
    // describe the run rather than a number of things it did, and `ingest` writes
    // them once the workers are in. They are merged anyway because `snapshot`
    // always hands back the empty answer, and a field silently missing from here
    // is the failure this function exists to prevent.
    self.stopped = self.stopped.or(counts.stopped);
    self.stop_by_source |= counts.stop_by_source;
  }

  /// The tail a line gets when the run could not scan every root. Empty when it
  /// could, so a normal run does not grow a zero.
  fn skipped(&self) -> String {
    if self.skipped_roots == 0 {
      String::new()
    } else {
      format!(" · sources skipped {}", self.skipped_roots)
    }
  }
}

#[derive(Default)]
struct Counters {
  /// JPEGs written, either folder. See [`Summary::wrote`].
  wrote: AtomicUsize,
  /// Requests made of the decision model. See [`Summary::asked`].
  asked: AtomicUsize,
  dup_exact: AtomicUsize,
  dup_near: AtomicUsize,
  /// Of this run's writes, the ones into `final/`.
  keepers: AtomicUsize,
  /// Of this run's writes, the ones into `exclude/`, less [`Self::too_small`].
  exclusions: AtomicUsize,
  too_small: AtomicUsize,
  /// Photos whose format this build cannot decode. Not `errors`: nothing
  /// failed, the decoder was simply never compiled in.
  unsupported: AtomicUsize,
  errors: AtomicUsize,
  /// Rows the cascade moved to a new source path.
  renamed: AtomicUsize,
  /// Rows whose cache key was refreshed and nothing else happened.
  rekeyed: AtomicUsize,
  /// Keepers whose packet was rewritten to name a source that moved.
  restamped: AtomicUsize,
}

impl Counters {
  /// What the workers counted, as a [`Summary`] whose walk fields are zero.
  ///
  /// The one place each atomic is read, and the one place the two lists of numbers
  /// stand beside each other, so that a counter and the number an operator reads
  /// are one word apiece rather than three: `rekeyed` here, `rekeyed` there,
  /// `re-keyed` on the line. The day they are wired up apart is the day a re-keyed
  /// library prints as a restamped one.
  ///
  /// The walk's four fields are written out rather than left to `..Default::default()`
  /// on purpose. A fifth one added to `Summary` then fails to compile here, where
  /// somebody has to decide which half of a run owns it, instead of arriving as a
  /// zero that [`Summary::line`] prints as a fact — which is the exact lie this
  /// function was written to stop.
  fn snapshot(&self) -> Summary {
    let read = |n: &AtomicUsize| n.load(Ordering::Relaxed);
    Summary {
      // The walk's, not the workers'. `ingest` folds these in, and `absorb` is
      // where the two halves meet.
      scanned: 0,
      queued: 0,
      gone: 0,
      skipped_roots: 0,
      asked: read(&self.asked),
      wrote: read(&self.wrote),
      dup_exact: read(&self.dup_exact),
      dup_near: read(&self.dup_near),
      keepers: read(&self.keepers),
      exclusions: read(&self.exclusions),
      too_small: read(&self.too_small),
      unsupported: read(&self.unsupported),
      errors: read(&self.errors),
      renamed: read(&self.renamed),
      rekeyed: read(&self.rekeyed),
      restamped: read(&self.restamped),
      // The run's own read of the folders, folded in by `ingest`: nothing a worker
      // does belongs in it, and nothing in it belongs to the workers' half.
      folders: Recon::default(),
      // Likewise the streaks that can stop the queue, which the workers only
      // *report* — both numbers are shared, read and written by `ingest`'s own
      // queue loop.
      stopped: None,
      stop_by_source: false,
    }
  }
}

/// The decision model's health as the workers see it: one number, the photos in a
/// row that got no answer.
///
/// **Consecutive rather than total**, and the reason is which failure this exists to
/// catch. A server misconfigured from the first photo is discovered by the first
/// eight whatever the rule says, and costs eight requests. The expensive one is the
/// endpoint that dies at photo twenty thousand — an OOM, a rebooted box, a share
/// that went to sleep under the model — and a counter that any early success
/// disarms can never see it, so the remaining ten thousand photos each pay three
/// attempts and the sleeps, and the operator finds out two days later. Since a
/// photo here essentially cannot refuse (it arrives decoded, resized and oriented,
/// and the request carries no path), a run of failures is a statement about the
/// endpoint, however healthy its first hour was.
///
/// A consequence worth having: the rule *re-arms*. An endpoint that comes back
/// resets the count, and one that dies again later trips it again.
///
/// Only the model's own answer moves it. A photo that never reached a model — under
/// the size floor, answered by its content hash, re-rendered out of its own row —
/// leaves the count alone, and that is the whole difference between this counter and
/// a tally of the queue: eight undecodable files are a fact about eight files, and
/// a queue of refills must never be read as an endpoint that has started answering.
#[derive(Default)]
struct ModelHealth(AtomicUsize);

impl ModelHealth {
  /// A photo got no answer, after [`crate::model`]'s own retries.
  ///
  /// Nothing is kept about *why*: the worker printed the reason beside the photo's
  /// path when it failed, and this is a rule about a pattern, not a report about a
  /// photo.
  fn went_unanswered(&self) {
    self.0.fetch_add(1, Ordering::Relaxed);
  }

  /// An answer came, so the streak is over.
  ///
  /// Unless the threshold has already been reached, when the count is left standing:
  /// the run stops on this number, and a worker that was mid-file when it stopped
  /// must not un-stop it and set the remaining queue loose.
  fn answered(&self) {
    let _ = self.0.fetch_update(
      Ordering::Relaxed,
      Ordering::Relaxed,
      |n| (n < describe::ABORT_AFTER).then_some(0),
    );
  }

  /// Whether the queue should stop handing out photos.
  ///
  /// Overshoot is expected and harmless: `workers` can be between a check and a
  /// photo, so a stopped run may have asked about as many as `ABORT_AFTER +
  /// workers - 1` — bounded, and one more reason the count is a rule rather than an
  /// accounting.
  fn stopped(&self) -> bool {
    self.0.load(Ordering::Relaxed) >= describe::ABORT_AFTER
  }
}

/// How many source reads in a row may fail before the queue stops.
///
/// Eight, the same number and the same argument as [`describe::ABORT_AFTER`] for
/// the decision model: one file that cannot be read can be a hand deleting it
/// between the walk and the read, while eight in a row is a fact about the mount.
const SOURCE_ABORT_AFTER: usize = 8;

/// The sources' health as the workers see it: one number, the photos in a row whose
/// source bytes could not be read.
///
/// **The same rule as [`ModelHealth`] and for the same reason.** An SMB share that
/// goes away mid-run answers every following `std::fs::read` with the same error;
/// without a breaker the run would walk the rest of the queue recording an `error`
/// row for every photo left on it and printing a line for each — work that buys
/// nothing and turns one fact about a mount into thousands of facts about photos.
/// A failed read is a failed read because of the share or because of that one file,
/// and only a streak can tell the two apart.
///
/// It counts only the source read itself, exactly as [`ModelHealth`] counts only the
/// model's own answer. A file whose bytes arrived and whose decoder then refused
/// them leaves the count alone: eight undecodable files are a fact about eight files.
///
/// A consequence worth having, the same one the model's rule has: the counter
/// *re-arms*. A share that comes back resets it, and one that drops again later
/// trips it again.
#[derive(Default)]
struct SourceHealth(AtomicUsize);

impl SourceHealth {
  /// Reading the source bytes failed.
  fn read_failed(&self) {
    self.0.fetch_add(1, Ordering::Relaxed);
  }

  /// The source bytes arrived, so the streak is over.
  ///
  /// Unless the threshold has already been reached, when the count is left standing:
  /// a worker mid-file must not un-stop the run it has already stopped.
  fn read_ok(&self) {
    let _ = self.0.fetch_update(
      Ordering::Relaxed,
      Ordering::Relaxed,
      |n| (n < SOURCE_ABORT_AFTER).then_some(0),
    );
  }

  /// Whether the queue should stop handing out photos.
  ///
  /// Overshoot is expected and bounded by one file per worker, for the same reason
  /// [`ModelHealth::stopped`] states.
  fn stopped(&self) -> bool {
    self.0.load(Ordering::Relaxed) >= SOURCE_ABORT_AFTER
  }
}

struct Ctx<'a> {
  cfg: &'a Config,
  manifest: &'a Manifest,
  index: &'a Mutex<HashIndex>,
  /// The decision model. `run` hands a real one to every run but a `--dry-run`,
  /// which is the only case that has no folder to put an undecided photo in any
  /// more; the option is here for the tests that drive [`ingest`] directly and are
  /// about the walk, the dedup or the encoding rather than about deciding.
  judge: Option<&'a dyn Judge>,
  /// The run's view of whether that model is answering at all, shared by every
  /// worker and read by the queue loop. See [`ModelHealth`].
  health: &'a ModelHealth,
  /// The run's view of whether the sources are still readable, shared by every
  /// worker and read by the queue loop. See [`SourceHealth`].
  sources: &'a SourceHealth,
  counters: &'a Counters,
  final_dir: &'a Path,
  exclude_dir: &'a Path,
  /// Where this keeper's thumbnail goes, if it gets one: `None` for a run with
  /// `[thumbs].on` off, a folder that refused to be made, or a dry run.
  ///
  /// One option carrying *whether* and *where*, so the encode cannot check the
  /// setting and write anyway. It is `None`-typed rather than a path plus a flag for
  /// the same reason [`Dirs::thumbs_dir`] is: the two halves must not be able to
  /// disagree.
  thumbs: Option<&'a Sink<'a>>,
  /// Output names handed out this run, so two workers cannot both settle on
  /// the same name and overwrite each other.
  claimed: &'a Mutex<HashSet<String>>,
  /// What the operator considers a bad photo: the excluded question ids and the
  /// thresholds. Borrowed from the one value [`ingest`] builds, because the
  /// reclassification pass above and the workers below have to be reading the same
  /// policy — every `classify` in a run reads this one value.
  criteria: &'a Criteria,
  /// The source roots this run walked *and* found photos under, canonicalized, or
  /// nothing at all when the scan could not be completed.
  ///
  /// The evidence the cascade needs before it calls a missing path a move: silence
  /// from a folder this run never read is not evidence that the folder is empty,
  /// which is the same reason `mark_gone` refuses to retire rows under a root that
  /// is unmounted or bare. Empty is therefore "no source moved this run, as far as
  /// anything can be proved", and every file that needs work gets it.
  scanned: &'a [PathBuf],
}

impl Ctx<'_> {
  /// Where this folder is in this run.
  fn dir_of(&self, folder: Folder) -> &Path {
    match folder {
      Folder::Final => self.final_dir,
      Folder::Exclude => self.exclude_dir,
    }
  }
}

/// The source roots, canonicalized, with any root nested inside another dropped:
/// walking both would hash every file in the inner one twice and then file the
/// second pass as a duplicate of itself.
///
/// Roots that do not exist come back separately rather than aborting the run.
/// An unmounted share must not look like a mass deletion, but it must not stop
/// the drives that are mounted either — the caller skips their gone-marking.
fn roots(cfg: &Config) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
  if cfg.paths.sources.is_empty() {
    bail!(
      "no source directory: set [paths].sources or pass --source"
    );
  }
  let mut existing: Vec<PathBuf> = Vec::new();
  let mut missing: Vec<PathBuf> = Vec::new();
  for configured in &cfg.paths.sources {
    if !configured.exists() {
      missing.push(configured.clone());
      continue;
    }
    // The manifest keys rows by these paths and `mark_gone` matches on the
    // source prefix, so `--source photos` and `--source ./photos` have to
    // mean the same files.
    let root = canonical(configured);
    if !existing.contains(&root) {
      existing.push(root);
    }
  }
  let mut roots = existing.clone();
  roots
    .retain(|r| !existing.iter().any(|o| o != r && r.starts_with(o)));
  Ok((roots, missing))
}

/// What a run says before it has read a single thing, ahead of the first call that can
/// block: the folders and the walk scale with the library, so without this a cold start
/// on a sleeping share is minutes of blank terminal.
///
/// `[paths]` is echoed as configured rather than canonicalized — the point is checking
/// that the run is pointed where the operator meant. Under a library that means the
/// folder it points at: `library` is what was written down, and the two folders are
/// what it means, so printing the key alone would leave the check unfinished.
fn announcement(cfg: &Config, opts: Options) -> String {
  let shown = |p: Option<PathBuf>| {
    p.map(|p| p.display().to_string())
      .unwrap_or_else(|| "(not set)".to_string())
  };
  let (final_dir, exclude_dir) = Dirs::spelled(cfg);
  let sources = if cfg.paths.sources.is_empty() {
    "(not set)".to_string()
  } else {
    cfg
      .paths
      .sources
      .iter()
      .map(|p| p.display().to_string())
      .collect::<Vec<_>>()
      .join(", ")
  };
  format!(
    "{}: {sources} → final {} · exclude {}",
    if opts.dry_run {
      "ingest --dry-run"
    } else {
      "ingest"
    },
    shown(final_dir),
    shown(exclude_dir),
  )
}

/// An ingest, as the operator asked for it: the config and the flags turned into
/// the two models a run is allowed to speak to, and then [`ingest`].
///
/// This is the only place either model's URL is read, which is what makes a
/// worker's ability to ask and the config's saying it may ask one fact rather than
/// two that can disagree.
pub fn run(
  cfg: &Config,
  opts: Options,
  state_path: &Path,
) -> Result<Summary> {
  cfg.validate()?;
  // A judge, or a run that has nowhere honest to put what it converts. A photo is
  // placed by an answer, so a run that cannot ask has no folder that means anything
  // to write it into; the refusal names the one thing to do about it rather than
  // offering a way to skip the question, because pretending otherwise is how a
  // library ends up full of JPEGs whose folder is a guess.
  //
  // `--dry-run` is the exception, and the same one the caption guard below makes:
  // it asks nothing of anybody, so it has nothing to require. Pricing a library
  // before you have a server standing up is the first thing anyone does with it.
  let judge = match (cfg.model.url.as_deref(), opts.dry_run) {
    (Some(url), _) => Some(Http::deciding(url, &cfg.model.name)),
    (None, true) => None,
    (None, false) => bail!(
      "ingest needs a decision model: set [model].url or pass --server. \
       There is no flag that converts a library without one — a run that \
       cannot ask cannot decide, and the folder it would leave the results \
       in is gone"
    ),
  };
  // `[describe].url` being unset is a perfectly normal library — nothing is
  // captioned and no occasion is named unless a setting asks for it — so `validate`
  // does not require it. This does, because a run that means to write words and has
  // no model that can write them is the one configuration where every keeper or
  // every afternoon fails. Better one startup error naming the key than thirty
  // thousand identical ones, and better before the ingest has re-encoded anything
  // than after.
  //
  // Which settings mean that are read off the config alone, and that is the whole
  // point of `[describe].enabled`: whether this run captions the whole library or
  // only the keepers nobody has described turns on a `meta` row, which is not known
  // until the manifest is open, but *whether a writer is needed at all* is known
  // here and now. `--dry-run` is exempt because the guard's own reasoning does not
  // apply to it: a dry run makes no requests and so cannot fail once per photo, and
  // quoting what the pass would cost is the one thing an operator wants *before*
  // they have a server configured.
  let mut words = Vec::new();
  if !opts.dry_run {
    if cfg.describe.enabled {
      words.push("[describe].enabled");
    }
    if cfg.occasions.name {
      words.push("[occasions].name");
    }
  }
  let writer = Http::wanted(&cfg.describe, &words)?;
  // After every refusal that needs no reading to discover: a config that will not run
  // should not get a banner claiming a run that never began.
  println!("{}", announcement(cfg, opts));
  ingest(
    cfg,
    opts,
    state_path,
    judge.as_ref().map(|http| http as &dyn Judge),
    writer.as_ref().map(|http| http as &dyn Writer),
  )
}

/// A run whose model finds every photo worth keeping, for the tests that need a
/// library rather than a decision.
///
/// [`run`] insists on `[model].url`, and a test about the walk, the dedup index or
/// the encoder has no business standing up a server. This is [`ingest`] with a fake
/// where the endpoint would be, answering below the exclusion floor, so what comes
/// out is the shape a library is in when a person starts dragging files about:
/// keepers in `final/`, and `exclude/` empty until someone says no.
#[cfg(test)]
pub(crate) fn keep_everything(
  cfg: &Config,
  opts: Options,
  state_path: &Path,
) -> Result<Summary> {
  ingest(
    cfg,
    opts,
    state_path,
    // A real number rather than a gap: an unanswered question excludes whatever
    // the list says. `complete`, because a fake standing where the decision
    // endpoint stands answers every question — a sparse one would leave every row in
    // the library looking like it predates the question set, which is the one thing
    // that still sends a placed photo back to be asked.
    Some(&FakeJudge(|_: &[u8]| {
      Ok(Answers::complete(&[("blur", 0.02)]))
    })),
    None,
  )
}

/// Everything an ingest does, with the two models handed in rather than read out
/// of `[model]` and `[describe]`.
///
/// This is the seam. [`run`] is what a CLI calls; what a photo *lands in* is
/// settled in here, and so is testable with a judge that answers a table of photos
/// and a writer that names them — which is why it is `pub(crate)` rather than
/// private: [`crate::rebuild`]'s tests need a library, and the honest way to build
/// one is through the same code a run goes through, with a fake standing where the
/// server would be. The alternative is a suite that can ask anything about the
/// folders and nothing about the decision.
pub(crate) fn ingest(
  cfg: &Config,
  opts: Options,
  state_path: &Path,
  judge: Option<&dyn Judge>,
  writer: Option<&dyn Writer>,
) -> Result<Summary> {
  let (roots, missing) = roots(cfg)?;
  for path in &missing {
    eprintln!(
            "warning: source does not exist, skipped: {} (an unmounted SMB share looks like \
             this; its photos are left alone, not recorded as gone)",
            path.display()
        );
  }
  if roots.is_empty() {
    bail!(
            "no source directory exists: set [paths].sources or pass --source (an unmounted \
             SMB share looks like this; refusing to guess)"
        );
  }
  let mut dirs = Dirs::resolve(cfg)?;

  // A run that writes makes the two folders first, then proves they can be written.
  // Both halves belong here, and in this order: `resolve` deliberately creates
  // nothing, so a folder that merely does not exist yet — the state of every library
  // before its first run — would otherwise reach the probe and be reported as one
  // that cannot be written to.
  //
  // `--dry-run` is exempt for the reason every such guard here is: it writes nothing
  // and creates nothing, and pricing a run against a destination that is read-only
  // today is a thing worth being able to do.
  if !opts.dry_run {
    dirs = dirs.prepare()?;
    dirs.probe_writable()?;
  }

  // The run's thumbnails, or nothing at all. Three ways of having nowhere to write
  // come to one option every thumb-shaped decision reads: `[thumbs].on` is off, this
  // is a dry run, or — once it has tried and printed the reason — the folder has
  // refused one. Built *after* [`Dirs::prepare`] so it hangs off the canonical
  // spelling of `final/` rather than the configured one: two spellings of one library's
  // layout is the exact thing [`crate::dirs`] was written to stop.
  //
  // It is not probed beside the other two. A folder that cannot receive a keeper is a
  // run that lost decisions, and the probe exists to catch that in the first second; a
  // folder that cannot receive a thumbnail has lost nothing a later run cannot remake,
  // and [`crate::thumbs::Sink`] gives up on it after one printed line rather than
  // refusing a run that could otherwise go on deciding photos.
  let thumbs = match opts.dry_run {
    true => None,
    false => {
      dirs.thumbs_dir(cfg).map(|dir| Sink::new(dir, &cfg.thumbs))
    }
  };

  let manifest = Manifest::open(state_path)?;
  // Settle what the folders say before working out what needs doing. Otherwise a
  // photo moved into `final/` still looks like a placed row whose file is missing,
  // and gets written a second time into the folder the row still names.
  //
  // The cheap pass, at one `stat` per row and one packet per *unclaimed name*: a run
  // that read every keeper on its way to deciding that nothing had changed would
  // trade the `(path, size, mtime)` skip for the scan that skip exists to avoid. What
  // it does open is the files no row claims by name, because that is where a photo
  // dragged into `exclude/` under a numbered name (`IMG_1 (1).jpg`) hides — and a run
  // that cannot read it writes the photo back into the folder its row named.
  let recon = Recon::reconcile(&dirs, &manifest, cfg.worker_count())?;
  // Copied, because a row's move is looked up through the whole walk while the read
  // itself rides out the run on the summary. A `Move` is three strings and a folder,
  // and there is one per gesture, not one per photo.
  let planned: HashMap<String, Move> = recon.moves.clone();
  let into = |folder: Folder| {
    recon.moves.values().filter(|m| m.folder == folder).count()
  };
  if opts.dry_run {
    if !recon.moves.is_empty() {
      println!(
        "would apply {} folder moves (into final {} · into exclude {})",
        recon.moves.len(),
        into(Folder::Final),
        into(Folder::Exclude),
      );
    }
  } else {
    for mv in recon.moves.values() {
      manifest.set_state(
        &mv.src_path,
        mv.folder.status(),
        mv.decision.as_deref(),
        &mv.out_path,
      )?;
    }
    if !recon.moves.is_empty() {
      println!(
        "folders: into final {} · into exclude {}",
        into(Folder::Final),
        into(Folder::Exclude),
      );
    }
  }

  // The run's one `Criteria`, which the workers borrow too: a reclassified row and
  // the photo a worker places are the same policy's two answers, and must not be read
  // off two builds of it.
  let criteria = cfg.model.criteria();
  // Then the criteria themselves, which may have moved since the rows on disk were
  // read under anything. This is the pass that makes six flags unnecessary: it
  // re-derives a decision from the probabilities already stored, moves the JPEGs that
  // follow from it, and leaves every row a hand touched alone. It runs after the
  // folders have been settled for exactly that reason — a gesture is what a
  // reclassification has to tell itself apart from, and the read is what spells the
  // gesture out.
  if let Some(moved) =
    reclassify(&manifest, &dirs, &criteria, &planned, opts.dry_run)?
  {
    println!("{}", moved.line());
  }

  let walked = walk::walk_roots(&roots);
  if !walked.unreadable.is_empty() {
    // "places", not "directories": the list is both the folders whose listing
    // failed and the individual files that were gone by the time they were
    // stat'd, and this is the number an operator weighs when deciding whether
    // to believe the `gone` count at the end of the line.
    eprintln!(
            "warning: {} places in the sources could not be read (incomplete scan; deletions will not be recorded)",
            walked.unreadable.len()
        );
    // A root we could not read is the one that matters: that is a whole
    // drive, not a corner of one, and it must not hide behind five
    // unreadable subfolders.
    for root in roots.iter().filter(|r| walked.unreadable.contains(r))
    {
      eprintln!("  unreadable source: {}", root.display());
    }
    for d in walked
      .unreadable
      .iter()
      .filter(|d| !roots.contains(d))
      .take(5)
    {
      eprintln!("  unreadable: {}", d.display());
    }
  }
  if !walked.non_utf8.is_empty() {
    eprintln!(
            "warning: {} files have names that are not valid UTF-8 and were skipped (rows are keyed by path text)",
            walked.non_utf8.len()
        );
    for p in walked.non_utf8.iter().take(5) {
      eprintln!("  skipped: {}", p.display());
    }
  }

  // A root that produced no photos is not evidence of a mass deletion: an
  // unmounted mountpoint still exists and still reads as empty, and retiring
  // every row under it would wipe a drive's manifest in one run. Only a root
  // we actually saw photos under may retire rows.
  let populated: Vec<&Path> = roots
    .iter()
    .map(PathBuf::as_path)
    .filter(|root| {
      walked.files.iter().any(|f| f.path.starts_with(root))
    })
    .collect();
  for root in roots.iter().map(PathBuf::as_path) {
    if !populated.contains(&root) {
      eprintln!(
                "warning: no photos found under {} (an unmounted mountpoint looks like this); \
                 its rows are left alone, not recorded as gone",
                root.display()
            );
    }
  }

  let mut queue: Vec<(Found, Cause)> = Vec::new();
  let mut mix = QueueMix::default();
  let mut seen: Vec<String> = Vec::with_capacity(walked.files.len());
  // Which rows this build cannot read, settled once, before the queue is built —
  // and it has to be settled here rather than discovered one photo at a time,
  // because reading such a row *fails*, and propagating that would take the run
  // down with it: thirty thousand healthy photos abandoned because one holds a
  // status a build since retired wrote, or a hand typed. So the file is counted as
  // seen — the walk must not mistake a row nobody can parse for a source that
  // vanished — and is never queued, so nothing overwrites a value nobody can
  // name. `photo-collect rebuild --dry-run` is where such a row gets
  // reported.
  let unreadable: HashSet<String> = manifest
    .unreadable_rows()?
    .into_iter()
    .map(|row| row.src_path)
    .collect();
  if !unreadable.is_empty() {
    eprintln!(
      "warning: {} rows hold a status this build has no name for; they are \
       left alone, not read, not moved, not retired — \
       `photo-collect rebuild --dry-run` lists them",
      unreadable.len()
    );
  }
  // Move files out of the walk: cloning a &Found clones the reference, which
  // would borrow walked.files into the 'static worker closures.
  for f in walked.files {
    let key = f.path.to_string_lossy().into_owned();
    if unreadable.contains(key.as_str()) {
      seen.push(key);
      continue;
    }
    let mut row = manifest.get(&key)?;
    // Judge the photo by where its file actually is, not by what the row
    // said before this run settled the folders. A dry run applies nothing, so
    // the plan is folded in here instead.
    if let (Some(r), Some(mv)) =
      (row.as_mut(), planned.get(key.as_str()))
    {
      mv.apply_to(r);
    }
    // The reason a file is queued travels with it: rule 2 is allowed to answer a
    // file that is here because its row's cache key moved, and never one that is
    // here because the operator asked for something.
    let why = cause(row.as_ref(), &f);
    seen.push(key);
    if why != Cause::Skip {
      if let Some(reason) = Reason::of(row.as_ref(), why) {
        mix.bump(reason);
      }
      queue.push((f, why));
    }
  }

  let mut summary = Summary {
    scanned: seen.len(),
    queued: queue.len(),
    skipped_roots: missing.len() + roots.len() - populated.len(),
    folders: recon,
    ..Default::default()
  };

  // What the queue is made of, before the first file is opened. A run over a
  // library it has seen before prints `cache key moved` and `missing JPEG` and
  // nothing else, and that is the whole cheap-re-run claim readable at a glance.
  //
  // It deliberately does not try to say which of its own words will turn out to
  // have been cheap. `no row` is the honest ceiling on what a path with no row
  // amounts to, and a renamed tree prints it in volume precisely because rule 2 has
  // not had its turn yet — hashing the queue to tell a renamed photo from a new one
  // is the pass this run is trying to avoid. So the front line is a forecast and the
  // `cascade:` line under the summary is the invoice; see `Reason::New` for why the
  // wording was changed rather than improved.
  //
  // Printed at the front rather than folded into the summary, because a run that
  // is stopped twenty thousand photos in has no summary, and because the question
  // it answers — should I let this finish, or is the config wrong? — gets asked in
  // the first ten seconds. One site serves the dry run too, which puts the detail
  // above `preview`'s headline: the queue count is repeated right below it, so the
  // two stay legible in either order.
  if !queue.is_empty() {
    println!("{}", mix.line(queue.len()));
  }

  if opts.dry_run {
    println!("{}", summary.preview());
    preview_captions(&manifest, cfg)?;
    // Priced like every other pass, which is the only way an operator learns that
    // turning `[thumbs].on` on over a settled library is an afternoon of decoding
    // before it is nothing at all.
    thumbs::fill(&dirs, cfg, true)?;
    return Ok(summary);
  }

  // The roots whose silence counts as evidence, which is every root this run read
  // from end to end and found photos under. A file missing from an unmounted share
  // is a share that is away, not a photo that moved, so an incomplete scan takes
  // this away entirely and every file that needs work is simply given it.
  let scanned: Vec<PathBuf> = if walked.unreadable.is_empty() {
    populated.iter().map(|root| root.to_path_buf()).collect()
  } else {
    Vec::new()
  };

  // Retirements happen after the workers, not before them, and the order is the
  // cascade's. A source that turned up under a new path is that row's *own* file
  // arrived at a new name; retiring the old row first would have the run report a
  // photo as lost and found in the same line, and would leave the row `gone` for a
  // file the walk did see.
  let retire = |manifest: &Manifest| -> Result<usize> {
    if !walked.unreadable.is_empty() {
      return Ok(0);
    }
    let mut n = 0;
    for root in &populated {
      n += manifest.mark_gone(&root.to_string_lossy(), &seen)?;
    }
    Ok(n)
  };

  if queue.is_empty() {
    summary.gone = retire(&manifest)?;
    // The standing count rather than this run's, for the reason in
    // [`Summary::idle`]: on the one run that prints nothing else, silence about
    // the photos this build cannot open is the difference between "all done" and
    // "go and build the feature".
    let unreadable = manifest.count_status(Status::Unsupported)?;
    println!("{}", summary.idle(unreadable));
    settle_occasions(&manifest, cfg)?;
    // A cluster is assembled from what the rows say, not from what this run did,
    // so a run with nothing to process still has work for this pass — and the run
    // that first reaches an already-ingested library is exactly such a run.
    stamp_clusters(&manifest, cfg)?;
    // Thumbnails too, on the run that processed no photos: this is the ordinary way a
    // library gets them, because it is the run after the one that set `[thumbs].on`,
    // and it is the run that finds the hole when a hand deletes one.
    thumbs::fill(&dirs, cfg, false)?;
    // A run with nothing to *process* is the common way a caption pass gets
    // started — the library is already ingested, and tonight's job is the
    // captions — so this path runs it too, the same way it refreshes occasions.
    describe_keepers(&manifest, writer, cfg)?;
    name_occasions(&manifest, cfg, writer)?;
    return Ok(summary);
  }

  // The dedup index, out of the manifest's own hash column: one indexed read, which
  // is the whole reason the cache exists. Reading it off the files instead is what
  // `rebuild` is for — it walks every packet anyway to write the rows, and a run that
  // did the same on the way to deciding that nothing had changed would trade the
  // `(path, size, mtime)` skip for the scan that skip exists to avoid.
  let index = manifest.load_hashes()?;
  let index = Arc::new(Mutex::new(index));
  let manifest = Arc::new(manifest);
  let counters = Arc::new(Counters::default());
  let done = Arc::new(AtomicUsize::new(0));
  let claimed = Arc::new(Mutex::new(HashSet::new()));
  let health = Arc::new(ModelHealth::default());
  let sources = Arc::new(SourceHealth::default());

  let workers = cfg.worker_count();
  let total = queue.len();
  // Workers pull the next file from a shared queue. A std mpsc receiver
  // cannot be shared, and dynamic pulling beats static chunking when one
  // worker draws a handful of large RAWs.
  //
  // `pop` takes from the back, so a run works through `walk_roots`' sorted list
  // *backwards*. Nothing in a run's result depends on that — except which member of a
  // cluster becomes its keeper, which is whichever one is seen first and is therefore
  // the last one the walk named. That is an arbitrary choice either way, and the
  // index's own first-write-wins rule makes it stable across runs; a scenario that
  // cares about it, like the one in `tests::scenario`, has to name its copies
  // accordingly and say so.
  let queue = Arc::new(Mutex::new(queue));
  let scanned = Arc::new(scanned);

  // Scoped, so a worker borrows the run's one judge and the run's one `Criteria`
  // instead of each taking its own: neither the model nor the operator's policy is
  // per-thread state. The reference is what makes that work twice over — a `move`
  // closure copies the same `&Criteria`, where the value itself would go to the
  // first thread and leave nothing for the second. Same reason `describe::drain`
  // is scoped: the pool outlives none of what it points at.
  let criteria = &criteria;
  // A shared borrow rather than the `Option<Sink>` itself, for the same reason: the
  // workers each take a `Copy` reference to one sink, and one shared `live` flag is
  // what makes "the folder stopped taking thumbnails" a fact the whole run learns at
  // once instead of one per thread.
  let thumbs = thumbs.as_ref();
  std::thread::scope(|scope| -> Result<()> {
    let mut handles = Vec::new();
    for _ in 0..workers {
      let queue = Arc::clone(&queue);
      let index = Arc::clone(&index);
      let manifest = Arc::clone(&manifest);
      let counters = Arc::clone(&counters);
      let done = Arc::clone(&done);
      let claimed = Arc::clone(&claimed);
      let health = Arc::clone(&health);
      let sources = Arc::clone(&sources);
      let cfg = cfg.clone();
      let final_dir = dirs.final_dir.clone();
      let exclude_dir = dirs.exclude_dir.clone();
      let scanned = Arc::clone(&scanned);
      handles.push(scope.spawn(move || {
        let ctx = Ctx {
          cfg: &cfg,
          manifest: &manifest,
          index: &index,
          judge,
          health: &health,
          sources: &sources,
          counters: &counters,
          final_dir: &final_dir,
          exclude_dir: &exclude_dir,
          thumbs,
          claimed: &claimed,
          criteria,
          scanned: &scanned,
        };
        loop {
          // Before taking the next photo, not after finishing one: the whole point
          // of stopping is the requests that never get sent, and a worker that
          // checked when it put a photo down would still pick up another. Whatever
          // is left in the queue stays there — unopened, and therefore unchanged —
          // which is what makes a stopped run recoverable by restarting the server
          // and running the same command again.
          if health.stopped() || sources.stopped() {
            break;
          }
          let next = queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop();
          let Some((f, why)) = next else { break };
          process_file(&f, &ctx, why);
          let n = done.fetch_add(1, Ordering::Relaxed) + 1;
          if n.is_multiple_of(100) || n == total {
            // The summary's words in the summary's order, so the two lines read
            // as one vocabulary — minus the two numbers a run in progress has no
            // honest answer for: `untouched` until the walk is over the whole
            // queue is unknown, and `gone` is settled only once the retirements
            // run. The `[n/total]` head says what it counts, because `total` is
            // the queue and the walk's number was printed a minute ago.
            let got = |c: &AtomicUsize| c.load(Ordering::Relaxed);
            println!(
                            "[{n}/{total} done] asked {} · wrote {} (final {} · exclude {} · small {}) · dup {} · unsupported {} · errors {}",
                            got(&counters.asked),
                            got(&counters.wrote),
                            got(&counters.keepers),
                            got(&counters.exclusions),
                            got(&counters.too_small),
                            got(&counters.dup_exact)
                              + got(&counters.dup_near),
                            got(&counters.unsupported),
                            got(&counters.errors),
                        );
          }
        }
      }));
    }
    for h in handles {
      // Waiting for every worker is the point: a run that returned while one was
      // mid-file would leave a JPEG on disk and no row describing it. The message
      // below is a formality — `thread::scope` re-raises a panicking worker's own
      // payload as the scope unwinds, so `run` goes down naming the real failure
      // rather than this one.
      h.join().map_err(|_| anyhow!("a worker thread panicked"))?;
    }
    Ok(())
  })?;

  summary.absorb(counters.snapshot());
  // The stop, if there was one, and how much of the queue it left. Read here rather
  // than counted by the workers, because the queue is the only record of what was
  // never started — and by now every worker has finished, so the number is exact,
  // and it is the number that matters: not how many photos failed, but how many are
  // still waiting.
  //
  // An emptied queue is not a stop, though the streak may well have been real. The
  // sentence this line feeds says how many photos are owed and skips the two passes
  // that spend generations because a run that stopped deciding has not finished
  // deciding; with the queue drained both halves are false. Eight failures at the
  // very tail are on the summary line as `errors`, each printed beside its own path
  // as it happened, and the captions run over a library that was decided as far as
  // there was any deciding to do.
  let left = queue.lock().unwrap_or_else(|e| e.into_inner()).len();
  let stopped_model = health.stopped();
  let stopped_source = sources.stopped();
  let stopped = (stopped_model || stopped_source) && left > 0;
  summary.stopped = stopped.then_some(left);
  summary.stop_by_source = stopped && stopped_source;
  // Retirements, now that the cascade has had its say: a row whose source turned up
  // under another name was moved by the pass above and is in `seen` under the new
  // one, so nothing here retires it.
  summary.gone = retire(&manifest)?;
  settle_occasions(&manifest, cfg)?;
  // The cluster before the captions: it is the cheap of the two — one query and a
  // header read per keeper with duplicates — and captions stay last for the reason
  // below, which is that a run should not spend the night describing photos the
  // decision, or a hand tomorrow, is about to throw out.
  stamp_clusters(&manifest, cfg)?;
  // Then the thumbnails the workers did not make: a keeper rescued out of `exclude/`
  // was never encoded this run, and a hole left by a hand or by a folder that refused
  // one is filled here rather than never. After the placements so the keepers written
  // this run are already counted as done, and outside `stopped` below because this is
  // a local pass that asks nothing of a server — a run whose model went away is still
  // a run that can finish the wall.
  thumbs::fill(&dirs, cfg, false)?;
  // Captions last of the two slow passes: they are the slow one by a wide margin,
  // they read the JPEGs the workers just placed, and a run that has not finished
  // deciding should not spend the night describing photos that the decision (or a
  // human moving the file tomorrow) is about to throw out.
  //
  // A run that stopped asking has *by definition* not finished deciding, so the two
  // passes that spend generations are skipped rather than run over a library that is
  // mid-decision. Both of them write caches that the next run rebuilds — `alt` and
  // the occasion labels are their own resume markers — so skipping costs nothing but
  // the hours, which is precisely what the stop was for. The cheap passes above
  // still run: they are row arithmetic, and they are what leaves the library
  // coherent for the run after the one that failed.
  if !stopped {
    describe_keepers(&manifest, writer, cfg)?;
    // …and the names after them, which is the only order that can be right: an
    // occasion's label is made of the captions under it, so a pass that ran first
    // would spend a thin label on every afternoon of a library it was about to be
    // given the words for. A name is never re-derived once it stands, so a label
    // named off two category names because the captions arrived after it is a
    // label that stays thin — which is the one ordering mistake this pass could
    // make, and the reason the cheap-looking order is not a free one.
    // [`a_label_is_named_off_the_captions_of_its_own_run`] reads back the brief it
    // was actually handed.
    name_occasions(&manifest, cfg, writer)?;
  }
  Ok(summary)
}

/// Which keepers this run describes, if any: the one reading of `[describe].enabled`
/// and of the prompt the library's captions were written under.
///
/// `[describe].enabled` is the switch, because the pass is the only part of a run
/// measured in hours and nobody can say in advance what it will cost. The `meta` row
/// is why nothing has to be passed beside it: a caption is an answer to a particular
/// question, and when the question in this binary is not the one on record, every
/// sentence in the library is a reply to something nobody is asking. Reading that off
/// the library rather than off a flag is what makes a prompt change reach a captioned
/// library without anybody remembering to say so — and what makes it happen exactly
/// once.
///
/// An absent row is *never captioned*, which is `Missing` and not `All`: there is no
/// prompt on record to have moved, and paying for thirty thousand generations on the
/// strength of a missing row is the expensive direction to guess. A `rebuild` is how a
/// library gets there — it recovers captions out of the JPEGs, which carry the
/// sentences but not the prompt that asked for them, and the files being readable is
/// exactly what makes re-paying for them the wrong guess.
fn captions(manifest: &Manifest, cfg: &Config) -> Result<Captions> {
  if !cfg.describe.enabled {
    return Ok(Captions::Off);
  }
  let written = manifest.meta(CAPTION_PROMPT)?;
  Ok(match written.as_deref() {
    Some(prompt) if prompt != describe::PROMPT => Captions::All,
    _ => Captions::Missing,
  })
}

/// What a caption pass would spend, quoted without spending it.
///
/// Two reads against an already-open manifest: no inference, no writes. The queue is
/// keepers as the manifest has them *now*. A dry run applies no folder moves, so a
/// rescue dragged out of `exclude/` would add to this number — hence "as recorded"
/// rather than a promise about the run that follows.
fn preview_captions(manifest: &Manifest, cfg: &Config) -> Result<()> {
  let want = captions(manifest, cfg)?;
  if want == Captions::Off {
    return Ok(());
  }
  let queued = manifest.caption_targets(want == Captions::All)?.len();
  let counts = manifest.caption_counts()?;
  println!(
    "captions: {queued} keepers queued · {} of {} have alt text (keepers as \
     recorded; a dry run applies no folder moves, so rescuing photos out of \
     exclude/ adds to it)",
    counts.described, counts.keepers
  );
  Ok(())
}

/// Write alt text over the keepers, if `[describe].enabled` says to.
///
/// After placement and after the folders have been settled, so what gets a
/// caption is what is actually in `final/` right now — including keepers placed
/// by this very run, and excluding anything a hand move just demoted. It writes
/// `alt` and `landmark` on rows that are already where they will stay; placement
/// is not in this pass's remit, and never will be.
fn describe_keepers(
  manifest: &Manifest,
  writer: Option<&dyn Writer>,
  cfg: &Config,
) -> Result<()> {
  let want = captions(manifest, cfg)?;
  if want == Captions::Off {
    return Ok(());
  }
  // Asking for captions with no model that can write them is refused by [`run`],
  // before a photo is touched, in the CLI's own words about `[describe].url`.
  // Getting here anyway means a caller drove `ingest` directly and handed it a
  // pass it had no way to run, which is not the operator's mistake to be told
  // about — so this says what is missing in the seam's terms rather than
  // restating a startup guard nobody reached. A run that quietly captioned
  // nothing is the failure this refuses to be.
  let Some(writer) = writer else {
    bail!(
      "the caption pass was asked for with no writer: `ingest` takes one \
       whenever `[describe].enabled` is on"
    );
  };
  let pass = describe::run(
    manifest,
    writer,
    &cfg.describe,
    want == Captions::All,
  )?;
  // The prompt this library's captions were written under, recorded only once the
  // pass has finished: it is the whole of "has the prompt moved", and recording it
  // before the work would turn one interrupted night into captions that are never
  // revisited. A pass that gave up bails above and leaves the old value standing, so
  // the next run queues the same keepers again.
  manifest.set_meta(CAPTION_PROMPT, describe::PROMPT)?;
  println!("{}", pass.line());
  Ok(())
}

/// Whether the criteria in this config are the ones the library's rows were read
/// under, and if not, what to do about it.
///
/// The whole reason no flag reopens old work. The probabilities are on every row that
/// was ever asked, so applying a changed exclusion list or a moved floor to thirty
/// thousand photos is arithmetic — one indexed read, one `classify` each, and a rename
/// for the ones that change folder. No model is called, and no library has to be
/// deleted to change one's mind.
///
/// # The guard
///
/// The row's `decision` cannot say who wrote it, and `decision` disagreeing with the
/// answers behind it is what *both* a moved threshold and a hand look like. The
/// recorded criteria break the tie, and that is why `meta` holds them spelled out
/// rather than hashed ([`crate::decide::Criteria::fingerprint`]): the folder a row
/// stands in is compared against the folder the **recorded** criteria would have put
/// it in. Agree, and nothing but a config change explains the difference the *new*
/// criteria now make, so the row moves. Disagree, and a person moved that JPEG —
/// because the only thing that rewrites a `decision` away from what the criteria of
/// the day produced is the folder read — so it is left exactly where they put it.
///
/// That is the folder rule applied honestly rather than a heuristic about it, and it
/// is what turns `--re-ask`'s old "this will overwrite your decisions" prompt into a
/// count printed afterwards: the run cannot overwrite a hand's work, so there is
/// nothing to warn about, only something to report.
///
/// # The two states that decline
///
/// No recorded criteria means nothing has been read under anything yet, and an
/// unparseable one means the value is not this build's. Both record the current
/// criteria and change no row. A `rebuild` is the common way to arrive at the first,
/// and it is the right answer for it: a rebuilt row's `decision` is what its *folder*
/// said, which is precisely the record a reclassification must not second-guess. What
/// that costs is any drift that predates the lost database, and it is a debt to the
/// folders either way — a rebuild is not allowed to move a photo out of the folder it
/// was just read out of.
///
/// # What a moved row's JPEG does
///
/// A row whose file is live is renamed into the other folder: the folder is the
/// record, so leaving the file behind would be a decision the next `rebuild` unmade.
/// A row whose file is not live keeps the path it has and takes the new status, and
/// the run's own queue then re-places it — `output_missing` makes it work, and
/// `process_one` renders into whatever folder the row's status now names. Both arms
/// end with the file and the folder agreeing, which is the only thing this pass is
/// for.
#[derive(Debug, PartialEq)]
struct Reclassified {
  /// Rows moved into the other folder.
  moved: usize,
  /// Rows left where a hand put them.
  hands: usize,
}

impl Reclassified {
  /// The line the pass prints: the number that proves the guard ran, and the number
  /// that says how many times it held.
  fn line(&self) -> String {
    format!(
      "criteria: {} rows reclassified · {} left alone (a hand decided \
       them, and the folder keeps their word)",
      self.moved, self.hands
    )
  }
}

/// The pass, or `None` when it has nothing to report: no criteria recorded yet, a
/// recorded value that is not this build's, or criteria that moved without moving a
/// row and without meeting a gesture. All three leave the current criteria recorded;
/// the first two change no row, which is the right answer for a fresh library and for
/// a rebuilt one, and none of the three has a count worth printing.
fn reclassify(
  manifest: &Manifest,
  dirs: &Dirs,
  criteria: &Criteria,
  planned: &HashMap<String, Move>,
  dry_run: bool,
) -> Result<Option<Reclassified>> {
  let today = criteria.fingerprint();
  let recorded = manifest.meta(CRITERIA)?;
  if recorded.as_deref() == Some(today.as_str()) {
    return Ok(None);
  }
  let Some(before) =
    recorded.as_deref().and_then(Criteria::from_fingerprint)
  else {
    if !dry_run {
      manifest.set_meta(CRITERIA, &today)?;
    }
    return Ok(None);
  };
  let mut out = Reclassified { moved: 0, hands: 0 };
  for r in manifest.folder_rows()? {
    let Some(answers) =
      r.answers.as_deref().and_then(Answers::from_json)
    else {
      continue;
    };
    // Where the row stands. On a dry run nothing has been applied yet, so a photo a
    // hand moved this very run still looks finished to its row — the planned move is
    // folded in here for the same reason the queue folds it in.
    let here = planned
      .get(r.src_path.as_str())
      .map(|mv| mv.folder)
      .or_else(|| Folder::of_status(r.status));
    let Some(here) = here else { continue };
    if place_for(decide::classify(&answers, &before)) != here {
      out.hands += 1;
      continue;
    }
    let now = decide::classify(&answers, criteria);
    let into = place_for(now);
    if into == here {
      continue;
    }
    out.moved += 1;
    if dry_run {
      continue;
    }
    // The name travels with the photo, and the row has to follow it to wherever it
    // landed: [`rename_into`] only numbers a name when the destination already holds
    // that name for somebody else, so writing the unnumbered one back would leave
    // this row pointing at another photo's JPEG — and believing it, since the path
    // it names really does exist — while the file that actually moved stands
    // unclaimed for a rebuild to find.
    let dest = match r.out_path.as_deref() {
      Some(old) if Path::new(old).exists() => {
        rename_into(Path::new(old), dirs.dir_of(into))?
      }
      // The file is gone: the path still moves, so the row claims the folder it now
      // belongs to and the queue below finds the JPEG missing and writes it there.
      Some(old) => dirs
        .dir_of(into)
        .join(Path::new(old).file_name().unwrap_or_default()),
      // A folder row that names no file keeps naming none. `output_missing` reads an
      // empty path as a photo owed a JPEG, which is exactly what this is; the
      // alternative is a path under the new folder that nothing wrote.
      None => PathBuf::new(),
    };
    manifest.set_state(
      &r.src_path,
      into.status(),
      Some(now.as_str()),
      &dest.to_string_lossy(),
    )?;
  }
  if !dry_run {
    manifest.set_meta(CRITERIA, &today)?;
  }
  // A pass with nothing to report prints nothing: both numbers are zero, and the
  // tail of the line goes on about a hand that decided them. The criteria are
  // recorded above either way, which is all such a run owed — a nudged `review_lo`
  // that moved no row and met no gesture is not news, and printing it would make
  // the next real criteria change one line more to scroll past.
  Ok((out.moved + out.hands > 0).then_some(out))
}

/// Rename `from` into `dir` under a name nothing else in it holds, and return the
/// path it landed under.
///
/// The name a photo already has is the name it keeps — a reclassification is not a
/// reason for a JPEG to be unfindable by the filename somebody last saw. Only a
/// collision in the destination forces a number onto it, which is the same
/// [`naming::variant`] rule a fresh placement follows.
///
/// The return value is the answer to "where is this photo's file", and the only
/// such answer: a caller that recomputes the plain name instead describes a file
/// that belongs to whatever else was standing there.
///
/// `from` is always a name this tool wrote — `claim_output_name` hands out
/// [`naming::variant`], which is `<stem>.jpg` and nothing else — so `file_stem`
/// is exactly the stem `variant` wants back. There is no case of a name that
/// already ends in `.jpg` after the stem has been taken off, and no arm here for
/// one: a photo arriving under a doubled extension would be a bug upstream of
/// this function, not a shape it is supposed to tolerate.
fn rename_into(from: &Path, dir: &Path) -> Result<PathBuf> {
  let stem = from
    .file_stem()
    .map(|s| s.to_string_lossy().into_owned())
    .unwrap_or_default();
  let mut n = 1u32;
  loop {
    let path = dir.join(naming::variant(&stem, n));
    if !path.exists() {
      std::fs::rename(from, &path).with_context(|| {
        format!("moving {} to {}", from.display(), path.display())
      })?;
      return Ok(path);
    }
    n += 1;
  }
}

/// Settle the occasions on the way out of every run that could have changed the
/// manifest. A photo placed today joins the afternoon it was taken in, and one
/// dragged into `exclude/` leaves it; the pass is one read of `taken_at` and a
/// write of whatever moved, which is milliseconds at library size — cheap enough
/// not to work out what changed.
///
/// It writes an id and nothing else. Placement stays the folders' business.
fn settle_occasions(manifest: &Manifest, cfg: &Config) -> Result<()> {
  let r = occasion::refresh(manifest, &cfg.occasions)?;
  // A regroup can cost a label, and with `[occasions].name` on the pass running
  // seconds from now is what pays for it — which is why this only says the count
  // and leaves the re-derivation to the `names:` line under it.
  let labels =
    occasion::label_note(r.dropped_labels, cfg.occasions.name);
  // Quiet when the library already looked like this: a line that prints on
  // every run is a line that stops being read. The label clause is on the
  // condition too because a number nobody has to be told twice about is still a
  // number nobody has to be told about *never* — an id going missing without a
  // row moving cannot happen today, and a line that depended on that would be a
  // line that goes quiet the day it matters.
  if r.changed > 0 || !labels.is_empty() {
    println!(
      "occasions: {} over {} photos · {} rows changed{}{}",
      r.occasions,
      r.photos,
      r.changed,
      occasion::offset_note(r.offset, r.agreed),
      labels
    );
  }
  Ok(())
}

/// Label the occasions this library has none for, if `[occasions].name` says to.
///
/// Runs after the folders have settled and after the captions, because both are what
/// a label is made of: an afternoon a hand just moved into `exclude/` is a different
/// afternoon, and a caption written this run is a sentence the label gets to quote.
///
/// Silent on the ordinary run, which is one query returning nothing. What it prints
/// is the pass that *did* work and the pass that failed, because a run that spent
/// eight requests and stored no names has to say so out loud: the alternative —
/// `[occasions].name` on, `[describe].url` unreachable, every afternoon still
/// nameless next morning — looks exactly like a library with nothing to name.
fn name_occasions(
  manifest: &Manifest,
  cfg: &Config,
  writer: Option<&dyn Writer>,
) -> Result<()> {
  if !cfg.occasions.name {
    return Ok(());
  }
  // Refused by [`run`], before a photo is touched, naming `[describe].url`. Getting
  // here anyway means a caller drove `ingest` directly and handed it a pass it had no
  // way to run — the same shape as the caption pass above, for the same reason: a run
  // that quietly named nothing is the failure this refuses to be.
  let Some(writer) = writer else {
    bail!(
      "[occasions].name is on with no writer: `ingest` takes one whenever \
       that key is on"
    );
  };
  let pass =
    occasion::name(manifest, writer, cfg.model.category_min)?;
  if !pass.is_quiet() {
    println!("{}", pass.line());
  }
  Ok(())
}

/// Write every duplicate's name into the JPEG that stands in for it.
///
/// After placement and after the folders have been settled, because a cluster is
/// assembled from what the rows and the folders say *now*: a keeper a hand dragged
/// into `exclude/` this morning still owns its duplicates, and one whose file went
/// missing owns nothing until a later run re-creates it. Cheap enough to run on
/// every run — one query, and one 64 KiB read per keeper that has duplicates at
/// all, compared against what the file already says before a byte is written — which
/// is what makes it a pass rather than a command somebody has to remember.
///
/// It writes names into files and nothing else. Placement stays the folders'
/// business, and no photo is a duplicate of anything because of what this pass
/// wrote; it is written the other way round.
fn stamp_clusters(manifest: &Manifest, cfg: &Config) -> Result<()> {
  let pass = cluster::refresh(manifest, cfg.output.identity)?;
  if !pass.is_quiet() {
    println!("{}", pass.line());
  }
  Ok(())
}

/// Why a found file is on the list at all.
///
/// Two of these are today's answers and the third is the cascade's whole
/// position: `Cache` means the only thing that disagrees is the row's *cache key*
/// — `(size, mtime)`, a pair of numbers about the container rather than the photo —
/// so the cheap question ("have these bytes been seen?") is worth asking before the
/// expensive one. `Work` means an operator or a missing JPEG asked for something a
/// matching hash cannot answer, and it is never talked out of it.
///
/// `Reask` exists because one kind of work is not like the others. Every other
/// reason a file is queued can be answered out of the row: its probabilities, its
/// folder, the hash that says these are still the bytes it was written for. `Reask`
/// is the one case where the record is the thing in doubt — a keeper asked under a
/// question set that has since grown — so it is the one `Cause` that throws a stored
/// answer away. It is read off the row now, not off a flag: `Answers::covers_current`
/// is what "this answer predates the questions" means, and a row that owes a question
/// owes it to every run until somebody answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
  /// Nothing to do: the row's cache key matches the file and its state is terminal.
  Skip,
  /// No row, or a row whose `(size, mtime)` is not the file's. Same photo, new
  /// container, and new content are indistinguishable from here — which is what
  /// the content hash is for.
  Cache,
  /// A retry, or a JPEG that is not there: real work, none of it a new question.
  Work,
  /// The row's answers predate the questions it is being asked. The one reason a
  /// stored answer does not settle the matter.
  Reask,
}

/// Whether a row was answered under the questions asked now.
///
/// The test that replaces `--re-ask`, and it needs no config: the row's own
/// probabilities are keyed by question id, so a build that added a question can see
/// which rows never answered it. Only a row that *has* answers is asked; a row with
/// none was never a candidate for the question set at all — the size floor excludes
/// without asking, and a rebuilt packet that ran out of room dropped its `ans=` — so
/// reading a gap there as a debt would queue every thumbnail on earth, forever, for an
/// answer it can never be given.
fn owes_answers(r: &Record) -> bool {
  r.answers
    .as_deref()
    .and_then(Answers::from_json)
    .is_some_and(|a| !a.covers_current())
}

/// Decide whether a found file needs (re)processing, given its manifest row, and
/// say *why* it does.
///
/// No flag reaches this function, and that is the point of step 7: every reason a
/// file is on the list is read out of the row and the disk, so an ordinary run applies
/// the config it was given to the library it was pointed at.
fn cause(row: Option<&Record>, f: &Found) -> Cause {
  let Some(r) = row else {
    // Never seen: new, or the same photo turned up under a name the manifest has
    // not heard. Rule 2 gets the first look at either.
    return Cause::Cache;
  };
  let owed = match r.status {
    // `gone` is the one status whose whole meaning is a claim about the
    // *source* — it is not here — so a source that is here again is the
    // cascade's case rather than the model's: the only question left is
    // whether the bytes came back the same, and a hash answers that for one
    // read. It leaves the match rather than answering `owed` because the
    // answer does not wait on the cache key: a JPEG that survived is re-keyed,
    // and one that went missing with the source is owed a re-encode whatever
    // `(size, mtime)` says.
    Status::Gone => {
      return if output_present(r) {
        Cause::Cache
      } else {
        Cause::Work
      }
    }
    // A failure is a missing target, which is what `rsync` does with one: asked
    // again on every run, no flag, no ceremony. There is nothing on the row to
    // retry *from* — no folder, no decision, no answers — so the only question is
    // whether the model answers this time, and a library whose server was down for a
    // week should not need somebody to remember that. What a failure must not do is
    // keep its claim on the dedup index, and `process_file` has always given that
    // back; that is the whole of the danger this rule used to be warned about.
    Status::Error => true,
    // A build that could not decode this file recorded it as unsupported. What
    // repays the row is a different *binary* rather than a different run, so it
    // is owed another attempt exactly when this build can read what the row
    // says it found — read off the row's own `format`, because RAW is just as
    // growable a format as HEIC and the day a third one joins, this is the
    // place that does not need telling.
    //
    // Anything the row cannot answer with a format name is owed a try too, and
    // both of the ways that happens end the same way. A NULL predates the
    // column being written for this status; a name this build cannot parse came
    // from a newer one, whose spelling of the same format may not be this one's.
    // Neither can be a format this build has never heard *of*: the walk only
    // queues an extension it can classify (`walk::walk_roots`), so the file here
    // has a name this build knows, and `process_one` will write that name down.
    //
    // Which is also why the try is cheap enough to owe without proof. The
    // short-circuit at the top of `process_one` runs before the file is read, so
    // a retry this build cannot finish costs one `stat` and one row — the same
    // thing skipping it costs — and it leaves the row better informed. The one
    // thing it must not do is touch a row that already has a JPEG, and
    // `process_one`'s `previous` guard is what keeps that promise.
    Status::Unsupported => {
      match r.format.as_deref().and_then(Format::parse) {
        Some(f) => f.supported(),
        None => true,
      }
    }
    // A placed row is finished unless the operator asked again or its JPEG has
    // gone: outputs get moved or deleted by hand, and the manifest has no other
    // way to notice, since `placed` is otherwise terminal.
    //
    // A missing `decision` is deliberately not a third reason. Every photo that
    // reaches a folder was asked on the way in, and the one rule that excludes
    // without asking — the size floor — writes an exclusion, not a placement. So
    // there is no converted-but-undecided photo for a later run to finish, and
    // `a_placed_row_with_no_decision_is_not_work` is what keeps that arm from
    // coming back to chase one that cannot exist.
    Status::Placed => {
      // A row whose answers do not cover the current questions leaves under a
      // `Cause` of its own, because it is the one reason a row's stored answer is
      // not the answer wanted. Every other way out of here re-renders what the row
      // already decided; see [`crate::decide`] and the re-render in `process_one`.
      //
      // Note which rows are *not* reopened. A threshold or exclusion list that moved
      // is not here at all — that is the reclassification pass, arithmetic over the
      // answers, and it never reaches a model. Only a question that was never asked
      // can send a placed photo back, because only then is there no answer to read.
      if owes_answers(r) {
        return Cause::Reask;
      }
      output_missing(r)
    }
    // An exclusion is terminal — no flag reopens the decision — but it is still
    // owed a JPEG. `exclude/` is the record of what is out, so a folder that has
    // lost one has lost a target and not a to-do item, and the row holds
    // everything needed to write it again: the probabilities, the word, and the
    // hash that says these are still the bytes it was written for. Re-creating it
    // therefore asks nobody anything, which is a claim about the *row* and needs
    // `process_one` to be holding the right one — see `Moved::Renamed`.
    //
    // It is also why a new question does not reach an exclusion, when a placed row
    // gets asked one: a photo that is out may be out because a person put it there,
    // and no question is evidence against that. Moving an exclusion back into the
    // library is what a *folder* says, by dragging the JPEG into `final/`.
    Status::Excluded => output_missing(r),
    // Nothing left is owed anything: these are the terminal statuses, and a
    // duplicate has no file of its own to be missing. The assertion is what keeps
    // this arm from quietly becoming the new default the day an eighth status
    // joins the type: it would land here, read as terminal, and never be
    // processed again. `gone`, `unsupported`, `placed` and `excluded` each answer
    // above and never reach it, which is the same thing the table below says by
    // having a row apiece.
    other => {
      debug_assert!(
        other.is_terminal(),
        "`cause` has no arm for {other}, and it is not terminal"
      );
      false
    }
  };
  if owed {
    return Cause::Work;
  }
  // Size or mtime changed. The photo may not have: a restore, a `cp -p` that
  // preserved nothing, and a share that re-exported a folder all move one number
  // and leave the pixels alone.
  if r.size != f.size || r.mtime_ns != f.mtime_ns {
    Cause::Cache
  } else {
    Cause::Skip
  }
}

/// Whether a found file needs (re)processing at all: [`cause`] with the reason
/// flattened away. The queue asks for the reason; the tests below ask for the
/// bool, and this is where the two questions meet.
#[cfg(test)]
fn needs_processing(row: Option<&Record>, f: &Found) -> bool {
  cause(row, f) != Cause::Skip
}

/// Why the queue holds a file, spelled for the operator rather than for the
/// cascade.
///
/// [`Cause`] is the machine's answer and is deliberately coarse: `Work` covers a
/// failed row, an `unsupported` row, a folder row that lost its JPEG and a retired
/// row whose source came back — four things that cost wildly different amounts of
/// time, and four the operator has to tell apart to answer the one question a big
/// run always raises: *is this work I already paid for?* A queue of 25,000 with
/// `asked` climbing at 1.0 is a library being decided; the same queue with `asked`
/// flat is a folder of JPEGs being re-made out of rows that were never in doubt.
///
/// So this is [`Cause`] read once more, together with the row the queue had
/// already fetched, and nothing else: no new state on the row, no flag, no
/// second opinion about what needs doing. It agrees or disagrees with `cause` in
/// the same breath, which is the only reason the line can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
  /// No row at this path — the one reason that does *not* mean the photo is new,
  /// which is why the word printed here is about the path and not about the photo.
  ///
  /// A renamed or restored tree is exactly this shape: no row at the new key, so
  /// `cause` answers `Cache`, rule 2 then follows the row by content hash, and the
  /// run pays nothing. Read as "genuinely new" at twenty thousand photos that is
  /// the worst available headline — it looks like a first ingest, so the operator
  /// stops the run that was about to move the library for one `UPDATE` each. Both
  /// cases really do arrive at paths nobody has read, and what tells them apart is
  /// `renamed` and `asked` at the end of the run, which is where the cost is.
  New,
  /// A row, and only its `(size, mtime)` moved. The content hash is asked first,
  /// and when it matches the whole cost is one `UPDATE` — printed as `re-keyed`
  /// on the `cascade:` line at the end.
  CacheKey,
  /// A folder row — `placed` or `excluded` — whose JPEG is not where the row says
  /// it is. Re-rendered out of the row's own answers, so an encode but no
  /// request. The ordinary shape of a library whose `exclude/` was tidied up.
  Refill,
  /// The row's answers predate the questions it is being asked. The one reason
  /// that reopens a photo a model has already answered, and the one that should
  /// make a person read the build's changelog before letting the run finish.
  Reask,
  /// An open row — a failure, or a format this build cannot decode — owed
  /// another attempt.
  Retry,
  /// A `gone` row's source turned up again. Whether its JPEG survived the trip is
  /// the only question left, and `cause` answers it: a JPEG still standing is
  /// re-met by hash and costs one `UPDATE`, and one that went missing with the
  /// source is owed a photo — and a retired row names no folder, so there is no
  /// decision to re-render and that one goes back to the model.
  Returned,
}

impl Reason {
  /// Every reason, in the order [`QueueMix::line`] prints them.
  const ALL: [Reason; 6] = [
    Reason::New,
    Reason::CacheKey,
    Reason::Refill,
    Reason::Reask,
    Reason::Retry,
    Reason::Returned,
  ];

  /// The word the operator reads. Each one states what the run *found*, never what
  /// it guesses: `no row` rather than `new`, because a rename is a path nobody has
  /// read and a first ingest is a path nobody has read, and only the run's end
  /// knows which of the two this was.
  fn label(self) -> &'static str {
    match self {
      Reason::New => "no row",
      Reason::CacheKey => "cache key moved",
      Reason::Refill => "missing JPEG",
      Reason::Reask => "new question",
      Reason::Retry => "retry",
      Reason::Returned => "source returned",
    }
  }

  /// The reason a queued file is queued, or `None` for a file the queue has no
  /// use for — which is [`Cause::Skip`], and a file that skips is never in the
  /// queue to be asked.
  fn of(row: Option<&Record>, why: Cause) -> Option<Reason> {
    let Some(r) = row else {
      // `cause` answers `Cache` for a file with no row, and "the cache key moved"
      // would be a lie about a photo nobody has met: there is no key to have
      // moved. It is new, or it is the same photo under a name the manifest has
      // not heard, and rule 2 gets the first look at either.
      return (why != Cause::Skip).then_some(Reason::New);
    };
    match why {
      Cause::Skip => None,
      Cause::Reask => Some(Reason::Reask),
      // Checked ahead of the cause, because a retired row's news is about the
      // *source* rather than about the container: `cause` already answers for it
      // before it ever looks at `(size, mtime)`, and "the source is back" is the
      // fact worth printing whether or not the key also moved.
      _ if r.status == Status::Gone => Some(Reason::Returned),
      Cause::Cache => Some(Reason::CacheKey),
      Cause::Work => Some(match r.status {
        Status::Error | Status::Unsupported => Reason::Retry,
        status => {
          debug_assert!(
            Folder::of_status(status).is_some(),
            "`cause` returned Work for a {status} row, and `Reason` has \
             no arm for a status that names no folder"
          );
          Reason::Refill
        }
      }),
    }
  }
}

/// The reasons a run's queue holds what it holds, counted.
#[derive(Debug, Default)]
struct QueueMix(Vec<(Reason, usize)>);

impl QueueMix {
  fn bump(&mut self, why: Reason) {
    match self.0.iter_mut().find(|(r, _)| *r == why) {
      Some((_, n)) => *n += 1,
      None => self.0.push((why, 1)),
    }
  }

  /// How many files the queue holds for this reason. Zero for one it never saw,
  /// which is what lets [`Self::line`] print in a fixed order while the tally
  /// fills in whatever order the walk happened to find things.
  fn count(&self, why: Reason) -> usize {
    self
      .0
      .iter()
      .find(|(r, _)| *r == why)
      .map(|(_, n)| *n)
      .unwrap_or(0)
  }

  /// The line a run prints once it has built its queue: what is waiting, and what
  /// each kind of waiting costs. `queued` is repeated from the summary rather than
  /// left to the sum of the parts, so a `Reason` that no arm of [`Reason::of`]
  /// answers for shows up as the parts not adding up.
  fn line(&self, queued: usize) -> String {
    let parts: Vec<String> = Reason::ALL
      .iter()
      .filter(|r| self.count(**r) > 0)
      .map(|r| format!("{} {}", self.count(*r), r.label()))
      .collect();
    format!("queued {queued}: {}", parts.join(" · "))
  }
}

/// Whether a JPEG is standing where `path` says: a file that exists *and has
/// bytes in it*.
///
/// A zero-length file is not a JPEG, whatever its name and its row say. It is the
/// shape a write leaves when its data never reached the disk — an unclean shutdown,
/// a drive pulled, a filesystem replaying a rename whose blocks were never flushed —
/// and the manifest still carries the row that saw the encoder's `out_bytes`, so
/// nothing about the row can tell it from a keeper except the `stat` it would take
/// anyway. Counting zero bytes as gone is what lets the ordinary refill path re-encode
/// the photo over the empty name instead of treating the row as settled forever.
pub(crate) fn output_stands(path: &Path) -> bool {
  std::fs::metadata(path).is_ok_and(|md| md.len() > 0)
}

/// Whether a row claims a JPEG and no usable JPEG is standing there. Statting each
/// placed row on every run is the price of trusting the disk over the database, and
/// it is a cheap price.
///
/// `false` when the row names no file at all — which is *not* the same answer as
/// [`output_present`]'s `false`, and that third state is why there are two
/// functions here rather than one with a `!` on it. A row that names nothing is
/// neither claiming a file nor holding one, and the two callers want different
/// things from that case: a folder's row asks only "has the file I was told to
/// guard gone missing", and a `gone` row asks "is there a JPEG here to be re-met
/// by hash", with no opinion for the empty case.
fn output_missing(r: &Record) -> bool {
  r.out_path
    .as_deref()
    .is_some_and(|p| !output_stands(Path::new(p)))
}

/// The other question, not the negation: a row that claims a JPEG *and* one
/// standing where the row says it is. See [`output_missing`] for the case where
/// the two part company.
fn output_present(r: &Record) -> bool {
  r.out_path
    .as_deref()
    .is_some_and(|p| output_stands(Path::new(p)))
}

/// Rule 2 of the cascade: a row exists somewhere under a path this walk did not
/// find — so move it rather than filing a duplicate of a ghost.
///
/// Returns what it did, which is the whole point of the pass: a renamed parent
/// directory used to be a silent loss. The source arrived at a new path with the
/// same bytes, the dedup index answered to the row under the *old* path, and the
/// photo was filed `dup_exact` of a row that `mark_gone` then retired — leaving the
/// JPEG in `final/` owned by a `gone` row, invisible to `stats`, `occasions` and
/// `grep`, and beyond every later run — a duplicate row is terminal, so nothing
/// would have looked at it again. One read and one `UPDATE` is the whole cost of not
/// losing it.
///
/// Two things have to be true, and each one is a way this could otherwise be
/// wrong:
///
/// **The old path has to be gone, and gone somewhere we looked.** A source that
/// exists in two places is a duplicate, which is the next rule's business; only an
/// old path this run *searched and did not find* is evidence of a move. That is the
/// same evidence `mark_gone` demands — a root that is unmounted, or exists with
/// nothing mounted on it, is not a folder the photos left. A row whose key is a
/// [`provenance::pending`] placeholder is exempt: it says outright that it does not
/// know where its source is, which is why a real path is always an improvement.
///
/// **The name breaks the tie.** A content hash is not an identity: a keeper and the
/// copies folded into it carry the same sha, so asking the hash alone hands the
/// row — and the JPEG standing behind it — to whichever of them the walk happened to
/// reach first. Renaming a folder is what this rule exists for, and a folder's
/// rename changes every directory and nobody's file name, so the row that ends in
/// the same name is the row the file left. A photo renamed *as a file* still moves:
/// with nothing sharing its name the sha is the only evidence, and it is enough.
///
/// What the row already owes is deliberately *not* one of the conditions. An earlier
/// version of this rule only moved a row that was finished — one holding its JPEG, or
/// one whose status never has a file — and that left a hole exactly as wide as the one
/// this pass exists to close: a photo whose only row was a failure with no file moved
/// its folder, declined the rename for want of something to show, fell through to the
/// dedup index, and was filed `dup_exact` of that very row a moment before
/// `mark_gone` retired it. So a provable move is always taken, and the row's state
/// decides only what happens *next*: whether the rename is the whole answer
/// ([`Moved::Done`]) or just the part that keeps the row from being lost while rule 3
/// writes the file it owes ([`Moved::Renamed`]).
///
/// And when a row does move, only the row moves. Nothing is re-decided by this pass,
/// and the row's hashes, caption and occasion travel with it — which is the other
/// reason to move rather than re-derive: filing the source `dup_exact` of a keeper
/// throws away a caption to save a re-encode.
fn relocate(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  sha: &str,
  mine: Option<&Record>,
) -> Result<Moved> {
  /// A row that owns no JPEG by design, so its having none is not a hole to fill.
  /// A folder's row — `placed`, `excluded` — is the opposite case: it lost a
  /// target, and the pass carries on and writes it.
  fn owns_no_output(status: Status) -> bool {
    matches!(
      status,
      Status::DupExact | Status::DupNear | Status::Unsupported
    )
  }

  let rows = ctx.manifest.rows_for_sha(sha)?;
  if rows.is_empty() {
    return Ok(Moved::No);
  }
  let output_of = claimed_output;
  // Whether the rename is the end of the story for this row: it either stands behind
  // a JPEG that is on disk, or its status never has a file. Anything else is a row
  // that owes a photo, and follows its source only so that the pass below writes it
  // against the right row instead of losing the old one.
  let settled = |r: &Record, out: &Option<PathBuf>| {
    out.is_some() || owns_no_output(r.status)
  };

  // The row keyed by this very path is the photo's own, and only its cache key went
  // stale. Refresh it and stop: this is what a touched tree costs. When the row is
  // *not* settled nothing is refreshed — it is about to be written whole by the pass
  // below, which owns the fresh `(size, mtime)`, and counting a re-key the run did not
  // end up needing would put the same photo under `re-keyed` and `wrote` at once.
  if let Some(row) = rows.iter().find(|r| r.src_path == key) {
    let out = output_of(row);
    if !settled(row, &out) {
      return Ok(Moved::No);
    }
    ctx.manifest.relocate(key, key, f.size, f.mtime_ns)?;
    ctx.counters.rekeyed.fetch_add(1, Ordering::Relaxed);
    return Ok(Moved::Done(out));
  }

  let name = Path::new(key).file_name();
  // How much a row says "I am the one that moved", best first: it was called the
  // same thing here, and it has a JPEG or a status that never does.
  let claim = |r: &Record| -> u8 {
    let same =
      usize::from(Path::new(&r.src_path).file_name() == name);
    let file = usize::from(output_of(r).is_some());
    (same * 2 + file) as u8
  };
  let owner = rows
    .iter()
    .filter(|r| {
      provenance::is_pending(&r.src_path)
        || (ctx
          .scanned
          .iter()
          .any(|root| Path::new(&r.src_path).starts_with(root))
          && !Path::new(&r.src_path).exists())
    })
    .max_by_key(|r| claim(r));

  let Some(owner) = owner else {
    // Nothing provable moved one row at a time. There is one shape left where a
    // move is still provable, and it needs both rows at once: the two files
    // traded places, so every path a row might follow is occupied by the other.
    return traded_places(f, ctx, key, sha, mine, &rows);
  };
  let from = owner.src_path.as_str();
  let out = output_of(owner);
  if !ctx.manifest.relocate(from, key, f.size, f.mtime_ns)? {
    // Lost the race to another copy of the same photo. It goes on to rule 3,
    // where the index — read after the first rename — files it as the duplicate
    // it is, against a row that exists.
    return Ok(Moved::No);
  }
  {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    let phash = owner
      .phash
      .as_deref()
      .and_then(|h| u64::from_str_radix(h, 16).ok());
    idx.repoint(from, key, sha, phash);
  }
  ctx.counters.renamed.fetch_add(1, Ordering::Relaxed);
  if let Some(out) = &out {
    restamp(out, key, from, ctx);
  }
  Ok(if settled(owner, &out) {
    Moved::Done(out)
  } else {
    Moved::Renamed(Box::new(owner.clone()))
  })
}

/// The JPEG a row claims, and only while it is standing: `out_path` is the claim
/// and the file on disk is the fact. The same standing-rule the queue uses — a
/// zero-byte file is not a JPEG — so a row whose bytes were lost is treated as
/// owning nothing by the passes that reason about what the row still has.
fn claimed_output(r: &Record) -> Option<PathBuf> {
  r.out_path
    .as_deref()
    .filter(|p| !p.is_empty())
    .map(Path::new)
    .filter(|p| output_stands(p))
    .map(Path::to_path_buf)
}

/// A file's `(size, mtime_ns)` — the cache key the queue is built on — read off the
/// disk in the one spelling [`crate::walk`] gives every other file.
fn cache_key_of(path: &Path) -> Option<(i64, i64)> {
  let md = std::fs::metadata(path).ok()?;
  let ns = md
    .modified()
    .ok()
    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    .map(|d| d.as_nanos() as i64)?;
  Some((md.len() as i64, ns))
}

/// Rewrite what a finished JPEG says about where it came from, after its source
/// moved.
///
/// Split out of [`relocate`] because a pair move retitles two files at once. The
/// packet names the source it came from, and that just changed. Its own form
/// decides whether it says anything at all, so a move never quietly loosens a
/// library written in `none`; a keeper that carries no packet at all is left alone,
/// since a pass starting from a finished JPEG has no sha to put in one.
fn restamp(out: &Path, key: &str, from: &str, ctx: &Ctx<'_>) {
  match provenance::retitle(out, key) {
    Ok(renamed) => {
      if renamed.wrote {
        ctx.counters.restamped.fetch_add(1, Ordering::Relaxed);
        // A longer path makes a longer packet, and the row's `out_bytes` is a
        // claim about the size of this exact file — handed over by the writer
        // rather than statted back, as in every other pass that rewrites one.
        if let Some(bytes) = renamed.bytes {
          if let Err(error) = ctx.manifest.set_out_bytes(key, bytes) {
            eprintln!(
              "restamped {} for {key} but could not record its \
               size: {error:#}",
              out.display()
            );
          }
        }
      }
      // A longer path can push fields out of the packet, and a keeper that lost
      // its `alt=` to a rename is a caption paid for and thrown away.
      if !renamed.dropped.is_empty() {
        eprintln!(
          "retitled {} to {key} and left out {}; the file will not \
           match the manifest until it is re-encoded",
          out.display(),
          provenance::omitted(&renamed.dropped)
        );
      }
    }
    Err(error) => eprintln!(
      "renamed {from} to {key} but could not rewrite what {} says \
       about it: {error:#}; `rebuild --dry-run` will report it as \
       disagreeing until it is re-encoded",
      out.display()
    ),
  }
}

/// The one move rule 2 cannot make one row at a time, and the proof that lets it
/// be made anyway: two sources that traded places.
///
/// A row follows its bytes only when the path it left is *gone*, because a photo
/// in two places is a duplicate rather than a move. Two files that swap leave both
/// paths occupied, so neither row can follow and nothing is provable one row at a
/// time. What used to happen then is what the cascade exists to erase: rule 1
/// answered each file's bytes with the *other* row, both keepers were filed a
/// duplicate of each other, both JPEGs were deleted as stale, and `final/` came
/// out empty above two terminal rows no later run would read again.
///
/// Ask about the pair instead, and it is as provable as a rename. Three things
/// have to hold, and together they say "these two names are the wrong way round"
/// rather than guessing which way is right:
///
/// - **This row contradicts the file it is keyed by.** It owns a JPEG and its own
///   `sha256` is not these bytes, so the photo it stands for is somewhere else. A
///   row with no recorded hash has nothing to contradict and no claim to move.
/// - **The row claiming these bytes is still standing on its own path, inside a root
///   this run scanned, and owns a JPEG too.** The occupied path is the whole reason
///   the single rename was refused, and a file at both ends is what makes the pair
///   worth exchanging: two rows that each owe a photo are a better question for rule
///   3, which is allowed to ask one. The scanned root is the warrant
///   [`relocate`] asks for under its own name — a run restructures the trees it
///   looked at, and no more — because `rows_for_sha` answers from the whole library,
///   including rows under a root that is not in `sources` today or whose scan failed.
///   Trading one of those in or out would move a photo somewhere this run cannot
///   check afterwards, the retirement pass included.
/// - **The file over there is this row's own bytes**, by content hash — the same
///   evidence every other move here rests on. Names, times and which file looks
///   likelier to have moved are not asked and cannot answer.
///
/// Then both rows move in one transaction, each taking the cache key of the file it
/// lands on, and the run's own dedup index and both packets follow. A fix that
/// leaves the index naming the paths the rows have left has only moved the problem
/// into the rest of this run, and a JPEG still stamped with the source it no longer
/// has is the finding `rebuild` would report back.
///
/// `Ok(Moved::No)` is the answer every time one of the three fails to hold, which
/// leaves the file where it would otherwise have been: at rule 1, refusing to be
/// filed a duplicate of a keeper that is standing in plain sight. The one exception
/// is the write itself refusing, which is read back rather than assumed — see
/// [`already_traded`] — because the common reason for it is that a second worker on
/// the other half of this pair already took the trade, and trading twice would trade
/// it back. That is why the hashes travel with the write: this proof is read over a
/// file read and three queries, and nothing holds the library still across them.
fn traded_places(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  sha: &str,
  mine: Option<&Record>,
  rows: &[Record],
) -> Result<Moved> {
  // (a) The row keyed by this path is contradicted by the file standing on it.
  let (Some(mine), Some(stored)) =
    (mine, mine.and_then(|r| r.sha256.as_deref()))
  else {
    return Ok(Moved::No);
  };
  if stored == sha {
    return Ok(Moved::No);
  }
  let Some(mine_out) = claimed_output(mine) else {
    return Ok(Moved::No);
  };

  // (b) The other claimant, still on its own path with a JPEG of its own.
  // `rows_for_sha` already answers with the rows that have something to show
  // first, so the first match is the deterministic one.
  //
  // It has to be a path inside a root this run scanned, which is the same
  // warrant the single-row rename asks for and for the same reason: a run only
  // restructures the trees it looked at. `rows_for_sha` reads every row in the
  // library, including the ones from a source that is not in `sources` today and
  // the ones under a root whose scan failed, and trading a row into or out of one
  // of those would move it somewhere this run cannot check up on afterwards —
  // including out of reach of the retirement pass, which only works under the
  // roots it scanned. The bytes prove these two names are the wrong way round;
  // the scan proves both names belong to the library being run.
  let Some(other) = rows.iter().find(|r| {
    let p = Path::new(&r.src_path);
    r.src_path != key
      && ctx.scanned.iter().any(|root| p.starts_with(root))
      && p.exists()
      && claimed_output(r).is_some()
  }) else {
    return Ok(Moved::No);
  };
  let other_path = Path::new(&other.src_path);

  // (c) The read that makes it a proof rather than a guess: the bytes over there
  // have to be the ones this row's JPEG was written from. One file, and only on
  // this branch — the branch that would otherwise stop at an error, and a branch
  // `Cause::Work` never reaches at all. A file that cannot be read proves nothing,
  // so it is `No` rather than a failure: the photo keeps its JPEG and its row
  // either way, which is the whole point.
  let Ok(bytes) = std::fs::read(other_path) else {
    return Ok(Moved::No);
  };
  if provenance::hex(&Sha256::digest(&bytes)) != stored {
    return Ok(Moved::No);
  }
  let Some((other_size, other_mtime)) = cache_key_of(other_path)
  else {
    return Ok(Moved::No);
  };

  // Both hashes go with the write, which re-checks them inside its own
  // transaction: everything above is read some time before, and a second worker
  // on the other half of this same pair may already have traded both rows. Trading
  // them a second time trades them back, so the write is only taken against the
  // state this proof was made from.
  if !ctx.manifest.exchange(
    key,
    &other.src_path,
    (f.size, f.mtime_ns),
    (other_size, other_mtime),
    stored,
    sha,
  )? {
    return already_traded(ctx, key, sha);
  }

  // The index is what files the next copy of these bytes, and both rows just
  // changed hands in it: the one that left `key` owned `stored`, and the one that
  // left `other` owns the bytes standing here.
  let hash = |h: Option<&String>| {
    h.and_then(|h| u64::from_str_radix(h, 16).ok())
  };
  {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    idx.swap_paths(
      key,
      &other.src_path,
      stored,
      hash(mine.phash.as_ref()),
      sha,
      hash(other.phash.as_ref()),
    );
  }
  ctx.counters.renamed.fetch_add(2, Ordering::Relaxed);
  // Both packets name a source that has just moved, and each names the *other*
  // one's now.
  restamp(&mine_out, &other.src_path, key, ctx);
  if let Some(other_out) = claimed_output(other) {
    restamp(&other_out, key, &other.src_path, ctx);
  }
  Ok(Moved::Exchanged)
}

/// What to make of a pair move that was refused, which is either "no such pair" or
/// "somebody already did this", and the row says which.
///
/// [`Manifest::exchange`] turns away a trade whose rows no longer hold the hashes it
/// was proved on, and the ordinary reason is the one thing here that is not a problem:
/// another worker drew the other half of this pair and traded both rows while this
/// proof was being read. The library is then already in the state this branch exists
/// to reach, so the answer is to read it rather than to argue with it. A row keyed by
/// this path that records these very bytes and owns a JPEG is a settled photo: nothing
/// to write, nothing to ask, and nothing counted a second time — the worker that took
/// the trade counted both rows and re-titled both packets.
///
/// The JPEG this photo *was* standing behind when the run read its row is not deleted
/// on the way out either. It belongs to the other source now, and `try_process` asks
/// the manifest before removing a file for exactly that reason.
///
/// Everything else is the honest `No`: no such pair, or a pair the hashes do not
/// explain, which is rule 1's question — and rule 1 refuses to file a keeper the
/// duplicate of a photo standing in plain sight.
fn already_traded(
  ctx: &Ctx<'_>,
  key: &str,
  sha: &str,
) -> Result<Moved> {
  let now = ctx.manifest.get(key)?;
  let settled = now
    .as_ref()
    .filter(|r| r.sha256.as_deref() == Some(sha))
    .and_then(claimed_output);
  Ok(match settled {
    Some(out) => Moved::Done(Some(out)),
    None => Moved::No,
  })
}

/// What rule 2 did with a file.
enum Moved {
  /// Nothing provable moved: the file needs the work it was queued for.
  No,
  /// A row followed the file here, and that is the whole answer. `Some` is the JPEG
  /// it owns, which must not be deleted; `None` is a row that owns no JPEG by
  /// design — a duplicate's row that followed its folder. Both are finished, which
  /// is why they need nothing written and no model asked.
  Done(Option<PathBuf>),
  /// Both files moved and neither left: two sources traded places, each now
  /// standing on the path the *other* row is keyed by, so no single rename can be
  /// proved and rule 3 would file each keeper the duplicate of the other. The pair
  /// move is proved instead (see [`relocate`]), which takes two rows, their two
  /// cache keys and the JPEG claims of both in one transaction — and answers
  /// nothing, encodes nothing, and deletes nothing. Nothing to hand back, which is
  /// precisely the point: the JPEG this photo was standing behind before the run
  /// read its row belongs to the other source now.
  Exchanged,
  /// A row followed the file here and still owes a JPEG: an errored photo whose
  /// failure left no file behind, or a keeper or exclusion whose JPEG a hand deleted
  /// alongside its source. The row is safe now — keyed by this path, answered for in
  /// the index, and still holding its decision, its hashes and its caption — so the
  /// pass goes on and rule 3 writes the photo against the row it belongs to rather
  /// than filing a duplicate of a row about to be retired.
  ///
  /// Carries that row, because it is the answer to "what does this photo already
  /// know about itself" and the row read before the rename is not it: the file
  /// arrived under a path the manifest had never seen, so its own row was empty.
  /// Re-rendering from the empty one instead asks the model about a photo whose
  /// folder already settled — which, for a hand's veto, moves the photo out of the
  /// folder the hand put it in. Only the folder, the word and the probabilities are
  /// read back out of it, all of which `relocate` moved untouched; its `src_path`
  /// still names the path the row has left. Boxed because a row is ten times the
  /// size of the JPEG path the other arm carries.
  Renamed(Box<Record>),
}

fn process_file(f: &Found, ctx: &Ctx<'_>, cause: Cause) {
  let key = f.path.to_string_lossy().into_owned();
  if let Err(error) = try_process(f, ctx, &key, cause) {
    ctx.counters.errors.fetch_add(1, Ordering::Relaxed);
    // Give back the place this photo reserved in the dedup index. Leaving
    // it there means every later copy is recorded as a duplicate of a file
    // that was never placed — and "duplicate" is terminal, so one inference
    // error would lose a whole burst for good.
    //
    // Only what *this attempt* reserved, and only what a file still backs. The
    // row's own `sha256` and `phash` are the manifest's claim about this path, and
    // `mark_error` below keeps them, so erasing those too means the copy of this
    // photo further along the same queue is a duplicate of nothing and gets placed
    // as a keeper of its own — which is exactly the refusal this photo may have
    // arrived at.
    //
    // But a claim is only worth keeping while the JPEG it stands for is on disk,
    // which is the whole reason this cleanup exists: a row that never got a file —
    // a first failure, a keeper whose JPEG a hand deleted — records bytes and owns
    // nothing, and filing a later copy the duplicate of *that* is the very bug the
    // paragraph above was written about. So the row's hashes go back into the index
    // when the row has a live output to point at and stay out when it has not, and
    // the copy gets asked about, which costs one request and keeps a photo.
    {
      let kept = ctx
        .manifest
        .get(&key)
        .ok()
        .flatten()
        .filter(|r| claimed_output(r).is_some());
      let mut idx =
        ctx.index.lock().unwrap_or_else(|e| e.into_inner());
      idx.sha.retain(|_, path| *path != key);
      idx.near.retain(|(_, path)| *path != key);
      if let Some(r) = kept {
        if let Some(sha) = r.sha256 {
          // Only if nothing else took the claim in the meantime: first write
          // wins here too, which is what makes a sha answer with the row that
          // has something to show for it.
          idx.sha.entry(sha).or_insert_with(|| key.clone());
        }
        if let Some(hex) = r
          .phash
          .as_deref()
          .and_then(|h| u64::from_str_radix(h, 16).ok())
        {
          idx.near.push((hex, key.clone()));
        }
      }
    }
    // A failure writes no file, so the row moves nothing but its own state:
    // `mark_error` keeps the output path an earlier success left, and with it
    // the JPEG that is still standing and still owned.
    let rec = Record {
      src_path: key.clone(),
      size: f.size,
      mtime_ns: f.mtime_ns,
      status: Status::Error,
      error: Some(format!("{:#}", error)),
      ..Default::default()
    };
    if let Err(me) = ctx.manifest.mark_error(&rec) {
      eprintln!(
        "manifest write failed for {}: {me:#}",
        f.path.display()
      );
    }
    eprintln!("error processing {}: {:#}", f.path.display(), error);
  }
}

/// One file, start to finish. The output from a previous ingest is removed only
/// after this attempt succeeds; deleting it up front would mean a transient
/// failure (a share that blinked, a server that is down) costs us a photo we
/// already had.
fn try_process(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  cause: Cause,
) -> Result<Option<PathBuf>> {
  let row = ctx.manifest.get(key)?;
  // Take the row's output path only if the file is still there. A path whose
  // file is gone is why this photo is being processed again at all, and
  // treating it as a live output would leave the new JPEG unreachable. A
  // zero-byte file is kept here rather than filtered out: it is not a photo, but
  // its name is the one the row claims, and holding onto it is what lets the
  // refill write back over that name instead of pushing the photo to a `-2`.
  let previous = row
    .as_ref()
    .and_then(|r| r.out_path.clone())
    .filter(|p| Path::new(p).exists());
  let placed = process_one(
    f,
    ctx,
    key,
    previous.as_deref(),
    row.as_ref(),
    cause,
  )?;
  if let Some(old) = &previous {
    let stale = match &placed {
      // A different file now stands for this photo, so this one is a stale
      // output of it and ours to remove.
      Placed::Ours(out) => out.as_path() != Path::new(old),
      // A duplicate, or a format that never produced a file: same answer.
      Placed::Nothing => true,
      // The row that wrote this JPEG left for another source during this very
      // attempt, so the file answers for *that* photo now and this run has no
      // claim on it at all. See [`Placed::NotOurs`].
      Placed::NotOurs => false,
    };
    // And even a stale one goes only while nobody else is standing on it.
    // `Placed::NotOurs` already covers the case this run can see — the row moved
    // out from under this photo, and this photo knows it — but a *second worker*
    // reading the same pair mid-exchange cannot: it took `previous` from the row
    // before the rows traded, so from where it sits a keeper it never wrote looks
    // like a stale output of its own. Deleting what a row still names is the one
    // way this tool takes a photo out of `final/` with no verdict behind it, so the
    // check is made against the manifest rather than against this worker's memory.
    //
    // Asked only once a file is actually on its way out, which is the rare answer:
    // a re-render reuses the name it already owns, so most reprocessed photos get
    // here with `stale` false and need no question asked of anything.
    if stale {
      let claimed = ctx
        .manifest
        .output_claimed(old, key)
        // A database this run cannot read is not a licence to delete: a file left
        // standing beside a row that stopped naming it is a `rebuild` finding, and
        // a file deleted on a guess is a photo gone.
        .unwrap_or(true);
      if !claimed {
        let _ = std::fs::remove_file(old);
      }
    }
  }
  Ok(match placed {
    Placed::Ours(out) => Some(out),
    Placed::Nothing | Placed::NotOurs => None,
  })
}

/// What an attempt left in the output folders, which is all [`try_process`] needs
/// in order to decide whether the JPEG an earlier run wrote for this photo is
/// still its own to remove.
///
/// Three answers rather than an `Option` because "this attempt produced nothing"
/// and "this attempt produced nothing *and that old file is not ours*" are
/// different, and only one of them is a reason to delete.
enum Placed {
  /// This photo has this JPEG — written now, or handed back because this build
  /// cannot improve on what is already standing.
  Ours(PathBuf),
  /// No file: a duplicate, or a format this build never could read. Anything this
  /// row was standing behind is a stale output of it.
  Nothing,
  /// No file, and the JPEG this row was standing behind belongs to another photo
  /// now: its row followed its own bytes to a different source during this run,
  /// taking its claim with it. Placed by *that* row, and not ours to touch.
  NotOurs,
}

/// `previous` is a live output an earlier run placed for this photo, if any; it
/// is ours to reuse as an output name, and ours to hand back when this attempt
/// cannot improve on it. `cause` is why this file is here at all, which decides
/// whether a content hash is allowed to answer for it — see [`relocate`].
/// Returns the path written — or `previous`, for a format this build cannot read
/// and a photo it already has — or [`Placed::Nothing`] when the file produced no
/// output at all (a duplicate, or a format this build cannot read and never could).
///
/// `row` is the manifest's row for this source, which is where a re-render takes
/// its answer from rather than asking the model again — see the decision below. Rule 2
/// can replace it mid-function, with the row it moved onto this path.
fn process_one(
  f: &Found,
  ctx: &Ctx<'_>,
  key: &str,
  previous: Option<&str>,
  row: Option<&Record>,
  cause: Cause,
) -> Result<Placed> {
  let format = decode::format_for_ext(&f.path)
    .context("unrecognized photo format")?;

  // A format this build cannot decode — HEIC without `heic`, any RAW without
  // `raw`: record it and move on, before reading and hashing a file we are
  // about to skip. The `format` column is what makes the row answerable later:
  // it says *which* decoder was missing, so a different binary knows whether
  // this photo is owed another attempt (see [`cause`]).
  if !format.supported() {
    // Unless the row already holds a photo. `previous` is a JPEG this library
    // has and the row points at, and this run only reached here because the row
    // owed something — an answer that predates the questions, a copy that went
    // missing — and an owed photo is looked at again, not taken back. Recording
    // `unsupported` would overwrite the decision, the capture time and the
    // hashes, since `upsert` replaces every column an ingest
    // owns, and answering `None` would have [`try_process`] delete the JPEG along
    // with them.
    //
    // So a placement outranks the note about this binary: it is the one thing
    // here a rebuild cannot re-derive, and "the reader grew smaller" is a fact
    // about the reader. Handing the path back is also what keeps the JPEG
    // standing, because `try_process` deletes `previous` only when this
    // attempt produced something else. The row goes on saying `placed`, and the
    // photo stays where the folder put it until a build that can read it turns
    // up — which is the same deal [`cause`] offers its row, from the other side.
    //
    // A row that already stands behind a JPEG is left exactly as it is, and a
    // zero-byte file counts: this build cannot re-render what it cannot decode,
    // so writing the note about the missing decoder would erase the decision, the
    // answers and the caption from the one place they still are, and handing
    // `try_process` no output would delete the name the row claims. What is owed
    // here is a build with the decoder, not a hole this run can fill.
    if let Some(previous) = previous {
      return Ok(Placed::Ours(previous.into()));
    }
    let rec = Record {
      src_path: key.into(),
      size: f.size,
      mtime_ns: f.mtime_ns,
      format: Some(format.as_str().into()),
      status: Status::Unsupported,
      ..Default::default()
    };
    ctx.manifest.upsert(&rec)?;
    ctx.counters.unsupported.fetch_add(1, Ordering::Relaxed);
    return Ok(Placed::Nothing);
  }

  let bytes = match std::fs::read(&f.path) {
    Ok(bytes) => {
      ctx.sources.read_ok();
      bytes
    }
    Err(error) => {
      ctx.sources.read_failed();
      return Err(error)
        .with_context(|| format!("reading {}", f.path.display()));
    }
  };
  let sha = provenance::hex(&Sha256::digest(&bytes));

  // Rule 2 of the cascade, and the only thing allowed to answer a file without
  // decoding, encoding or asking anything. See [`relocate`].
  let renamed = if cause == Cause::Cache {
    match relocate(f, ctx, key, &sha, row)? {
      Moved::Done(out) => {
        return Ok(match out {
          Some(out) => Placed::Ours(out),
          None => Placed::Nothing,
        })
      }
      // The two files traded places and each row followed its own bytes, so the
      // JPEG this photo was standing behind when the run read its row answers
      // for the *other* source now. Nothing is written here, and — the point of
      // the variant — nothing is deleted either.
      Moved::Exchanged => return Ok(Placed::NotOurs),
      // `Renamed` falls through on purpose: the row is no longer in danger, but
      // the photo it stands for still has no JPEG, and writing it is rule 3.
      Moved::Renamed(r) => Some(r),
      Moved::No => None,
    }
  } else {
    None
  };
  // The row this photo's answer lives on: the one keyed by this path, or — when rule
  // 2 moved a row onto it — the row rule 2 moved. The two are different rows exactly
  // when the file turned up somewhere the manifest had not seen it, which is when the
  // first is empty, and the only time getting this wrong costs a hand its answer.
  let answering = renamed.as_deref().or(row);

  // A duplicate verdict is the only verdict that writes no file, which makes it the
  // only one that can take a photo *away*: `try_process` deletes the JPEG a row
  // stood behind as soon as this attempt produces something else, and `upsert`
  // replaces that row's decision, its probabilities and its caption with a note
  // that it is a copy of something. For a row owning no file — which is every row a
  // duplicate verdict is written for — that is the whole cost of it.
  //
  // It is not nothing for a row standing behind a JPEG, and that pair is not a
  // duplicate either. The row records the bytes its JPEG was made from, and these
  // are not them, so two files disagree about this name: the photo that belongs
  // here has moved somewhere rule 2 could not follow, because the path the row left
  // is *occupied* — which is the one thing that rule reads as "not a move". The
  // common shape of that is a pair of files that traded places, and rule 2 proves
  // and takes it before this point ([`traded_places`]), so what reaches here is the
  // residue: a disagreement the hashes do not explain. What an earlier build did
  // with it was measured, on the swap and on shapes beside it: it filed each of two
  // keepers the duplicate of the other, deleted both JPEGs, and left `final/` empty
  // above two terminal rows no later run would look at again.
  //
  // So it is refused as a failure, the state this tool already has for "the run
  // could not finish this": `mark_error` keeps the hashes, the answer, the caption
  // and the row's claim to its JPEG; the reason is printed now and read back by
  // `stats` later; and `error` is owed another attempt on sight, so the run that
  // finds the disagreement settled takes the photo without being asked. Nothing is
  // asked *of* anybody: this tool does not move source files and does not suggest
  // that a person should, and the message says what was declined rather than
  // pointing at `rebuild`, which reads the same packet this row was keyed by and
  // would write the same disagreement back.
  //
  // `None` for a row with no `sha256` at all: nothing this row says contradicts the
  // file, and a duplicate verdict about a photo whose bytes were never recorded is
  // not a claim this pass can refute.
  //
  // Only the exact verdict below is refused with it, which leaves one honest hole:
  // a *near*-duplicate verdict retires a JPEG the same way, on a row whose recorded
  // bytes say just as plainly that these are not its own. It is left alone because
  // the judgement behind it is about pixels rather than bytes, and a photo edited in
  // place changes its hash and legitimately meets a burst-mate — refusing that
  // would strand a keeper in `error` over a dedup of the picture that is now really
  // standing there. The asymmetry is a decision, not an oversight: bytes can prove a
  // lie, pixels cannot.
  let not_my_bytes: Option<&str> =
    match (previous, row.and_then(|r| r.sha256.as_deref())) {
      (Some(old), Some(stored)) if stored != sha => Some(old),
      _ => None,
    };

  // Exact-duplicate check. The hash is reserved under the lock so two
  // workers can never both claim the same bytes. The index has an entry for
  // this photo too — being seen before is why it is being reprocessed — so a
  // photo must not be reported as a duplicate of itself. (A row that rule 2 just
  // followed here is covered by the same guard: `repoint` left this path behind
  // the hash, so the entry answers with `key` and is filtered away.)
  let exact_of = {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    idx
      .sha
      .insert(sha.clone(), key.to_string())
      .filter(|other| other != key)
  };
  if let Some(other) = exact_of {
    if let Some(old) = not_my_bytes {
      bail!(
        "{key} holds the bytes the manifest keys at {other}, while its own row \
         still stands behind {old}: two files disagree about that name and this \
         run will not guess which photo owns it. Nothing was moved or deleted — \
         both keep their JPEGs, their answers and their rows — and every run \
         says so until the file standing at one of the two names is the one its \
         row was written from. `stats` lists it with this reason; `rebuild` \
         cannot settle it either, because a rebuilt row takes its path out of \
         that same packet."
      );
    }
    let rec = Record {
      src_path: key.into(),
      size: f.size,
      mtime_ns: f.mtime_ns,
      sha256: Some(sha),
      status: Status::DupExact,
      near_of: Some(other),
      ..Default::default()
    };
    ctx.manifest.upsert(&rec)?;
    ctx.counters.dup_exact.fetch_add(1, Ordering::Relaxed);
    return Ok(Placed::Nothing);
  }

  let decoded =
    decode::decode(&f.path, &bytes, ctx.cfg.output.long_side)?;
  // Judged on the original, before the resize, so shrinking a photo to fit
  // `long_side` never makes it look small. Panos and tall scans pass: the
  // long side is the measure of whether there is enough picture left.
  let (w, h_px) = decoded.size;
  // One call owns both the rule and its sentence, because the recovery that reads
  // this photo's file later has to print the same words from the same test.
  let floor_note = ctx.cfg.output.floor_note(w, h_px);
  let too_small = floor_note.is_some();

  let img = decoded.image;
  let h = phash::phash(&img);
  let phash_hex = format!("{h:016x}");

  // Near-duplicate check, atomic with inserting ourselves. An undersized
  // photo stays out of the index: a full-size copy of the same shot must not
  // be filed as a duplicate of something that was never kept.
  let near = if too_small {
    None
  } else {
    let mut idx = ctx.index.lock().unwrap_or_else(|e| e.into_inner());
    let best = idx
      .near
      .iter()
      .filter(|(_, other)| other != key)
      .map(|(p, s)| (phash::hamming(h, *p), s.clone()))
      .min_by_key(|(d, _)| *d);
    // Replace this photo's own entry rather than adding another one: a
    // reprocess would otherwise grow the index by one hash per run.
    idx.near.retain(|(_, other)| other != key);
    idx.near.push((h, key.to_string()));
    let near = best.filter(|(d, _)| {
      (*d as u64) <= ctx.cfg.dedup.near_threshold as u64
    });
    drop(idx);
    if let Some((dist, src)) = &near {
      if ctx.cfg.dedup.near == NearPolicy::Skip {
        let rec = Record {
          src_path: key.into(),
          size: f.size,
          mtime_ns: f.mtime_ns,
          sha256: Some(sha),
          phash: Some(phash_hex),
          format: Some(format.as_str().into()),
          taken_at: None,
          status: Status::DupNear,
          decision: None,
          answers: None,
          near_of: Some(src.clone()),
          near_dist: Some(*dist as i64),
          out_path: None,
          out_bytes: 0,
          error: None,
          ..Default::default()
        };
        ctx.manifest.upsert(&rec)?;
        ctx.counters.dup_near.fetch_add(1, Ordering::Relaxed);
        return Ok(Placed::Nothing);
      }
      // NearPolicy::Keep falls through; the near-duplicate is placed like
      // any other photo and flagged in its row.
    }
    near
  };

  let jpeg = encode_jpeg(&img, ctx.cfg.output.quality)?;
  // The thumbnail is made here, where the pixels are produced, and not on the way to
  // disk — which is the whole difference between a feature and a tax.
  // [`crate::provenance::write_stamped`] also runs for a caption, for a folded-in
  // duplicate list and for a backfilled category, and a thumbnail hung off it would
  // re-encode forty thousand small JPEGs because a sentence got longer.
  //
  // Held as encoded bytes rather than as the picture, and resized before anybody
  // knows where the photo is going: keeping `img` alive to the decision below would
  // hold nine megabytes per worker across a model request, which is a worse trade than
  // one cheap resize spent on the minority of photos that end up excluded. Every photo
  // gets one, in whichever folder it lands in: a photo the size floor throws out is no
  // exception, and its keeper is small anyway, so the resize costs it nothing.
  //
  // And a failure here is printed, not returned: nothing about a derived cache is
  // allowed to cost a photograph, which is the same bargain [`stamped`] strikes with
  // the packet. The hole is what [`crate::thumbs::fill`] looks for next run.
  let thumb = match ctx.thumbs {
    Some(sink) if sink.live() => {
      match thumbs::encode(img, &ctx.cfg.thumbs) {
        Ok(small) => Some(small),
        Err(error) => {
          eprintln!("no thumbnail for {key}: {error:#}");
          None
        }
      }
    }
    _ => None,
  };

  let stamp = naming::stamp(
    decoded
      .exif_date
      .as_deref()
      .and_then(naming::normalize_exif),
    f.mtime_ns,
  );
  let stem = naming::output_stem(&stamp, h);
  let taken_at = naming::taken_at(&stamp);

  // What the JPEG will say about where it came from. Everything in it is in hand
  // here; `answers` arrives with the decision below and `alt` and `dup` in later
  // passes, which is the whole reason the packet is spliced on the way to disk
  // instead of handed to the encoder — these same bytes are the request body.
  let mut prov = provenance::Provenance {
    fmt: Some(format.as_str().into()),
    size: Some(f.size),
    mtime_ns: Some(f.mtime_ns),
    // The pixels the floor above was judged on, in the file rather than only in the
    // row: `[output].long_side` has already shrunk `img`, so these are the one record
    // of the measurement, and a rebuild is the reader that needs them.
    width: Some(w as i64),
    height: Some(h_px as i64),
    sha256: Some(sha.clone()),
    // An undersized photo says nothing about its perceptual hash for the same
    // reason its row does not: it is not in the dedup index, and a file claiming
    // a hash the manifest denies is a `rebuild --dry-run` finding waiting to
    // happen.
    phash: if too_small {
      None
    } else {
      Some(phash_hex.clone())
    },
    taken: Some(taken_at.clone()),
    // `[output] identity` says how, and `f.path` is already the canonical spelling
    // `roots()` settled on — the same string the row is keyed by, which is what lets
    // a packet's `src=` and the manifest's key be one claim rather than two that
    // happen to agree.
    identity: ctx.cfg.output.identity.identity(&f.path),
    // A caption travels from the row into the fresh packet, because a re-encode
    // cannot throw one away — that is why `upsert` has no `alt` in its column list
    // — and putting it on the row but not in the file strands the fact twice over:
    // the file, where a rebuild looks, would say nothing, and the column would go
    // on claiming a sentence, which retires the photo from every later caption
    // pass, since that column is the pass's resume marker. It is a second read of
    // the row, and a deliberate one: `row_to_record` leaves `alt` out of
    // every fetch on purpose, so this column is asked for by name or not at all.
    alt: ctx.manifest.caption_of(key)?,
    ..Default::default()
  };

  // The answer for this photo: the folder its JPEG goes in, the word its
  // `decision` column holds, the probabilities behind that word, and the note for
  // the one case where a rule spoke instead of anybody.
  //
  // **A row that claims a folder and has no JPEG in it is owed one, and owed it in
  // the folder it claims.** Such a run re-renders a decision rather than making
  // one, and the row already holds every part of it: the folder its status names,
  // the word, and the answers behind the word. That is what lets `exclude/` keep a
  // JPEG for every exclusion for the price of a decode and an encode, and it is
  // also what keeps a hand's answer where the hand left it — a veto's row carries
  // `keep` under an `excluded` status, and re-deriving the word from the
  // probabilities behind it would read the person back out of the record.
  //
  // The content hash is what makes the reuse honest: a source whose bytes moved is
  // a different photo, and the old answers describe the old one. A row whose
  // answers predate the questions is the other way in, and the only reason a run
  // treats the *record* rather than the file as the thing in doubt — which is why
  // it alone takes the re-rendered answer away (`Cause::Reask`).
  let re_render: Option<(&Record, Folder)> = match cause {
    Cause::Reask => None,
    _ => answering
      .filter(|r| r.sha256.as_deref() == Some(sha.as_str()))
      .and_then(|r| Folder::of_status(r.status).map(|f| (r, f))),
  };
  let (folder, decision, answers, note) = if too_small {
    // Out on a rule rather than on an answer, so there is no word, and the floor
    // writes its own reason every time it speaks.
    (Folder::Exclude, None, None, floor_note)
  } else if let Some((r, folder)) = re_render {
    (
      folder,
      r.decision.clone(),
      r.answers.as_deref().and_then(Answers::from_json),
      None,
    )
  } else if let Some(judge) = ctx.judge {
    // The one place a photo is handed to a model — and so the one place the run can
    // learn that its endpoint has stopped answering. `Prompt` takes the provenance
    // off in its constructor, so this is also the one place a source path could
    // have left the machine, and cannot.
    let prompt = Prompt::photo(&jpeg)
      .context("asking the model about a photo")?;
    // Counted here, at the one place a photo leaves this machine, and counted
    // before the reply: [`Summary::asked`] is a record of what was spent, so a
    // request that timed out costs exactly what it cost.
    ctx.counters.asked.fetch_add(1, Ordering::Relaxed);
    let a = match judge.ask(&prompt) {
      Ok(a) => {
        ctx.health.answered();
        a
      }
      // Reported, then handed up unchanged: the failure is recorded on the row by
      // the caller exactly as it always was, and this is only the run noticing that
      // it has now happened to eight photos in a row.
      Err(e) => {
        ctx.health.went_unanswered();
        return Err(e);
      }
    };
    let d = decide::classify(&a, ctx.criteria);
    (place_for(d), Some(d.as_str().to_string()), Some(a), None)
  } else {
    // Nobody to ask. `run` builds a judge-less ingest for a `--dry-run` alone, and a
    // dry run returns before a photo is ever processed, so this arm is reached from
    // the seam only. The answer it gives is still worth pinning: a photo no model
    // vouched for is excluded, not kept on the strength of having been read.
    (Folder::Exclude, None, None, None)
  };
  // The second of the two moments a payload is written: the answers did not exist
  // when the JPEG did.
  prov.answers = answers.as_ref().map(|a| a.to_json());

  let on_disk = stamped(&jpeg, &prov, &f.path);
  // The name is claimed and the bytes are staged in a `.part` file — a name the
  // folders do not list and the next run sweeps. Nothing stands under a `.jpg`
  // name yet, because the row that names it has not been written.
  let (out_path, tmp) = stage_output(
    ctx.dir_of(folder),
    previous,
    &stem,
    &on_disk,
    ctx.claimed,
  )?;
  let out_bytes = on_disk.len() as i64;

  let rec = Record {
    src_path: key.into(),
    size: f.size,
    mtime_ns: f.mtime_ns,
    sha256: Some(sha),
    // An undersized photo stores no perceptual hash: the dedup index is
    // built from every row that has one, and it would then turn away the
    // full-size copy of the same shot as a duplicate of this.
    phash: if too_small { None } else { Some(phash_hex) },
    format: Some(format.as_str().into()),
    taken_at: Some(taken_at),
    status: folder.status(),
    decision: decision.clone(),
    answers: answers.map(|a| a.to_json()),
    near_of: near.as_ref().map(|(_, s)| s.clone()),
    near_dist: near.as_ref().map(|(d, _)| *d as i64),
    out_path: Some(out_path.to_string_lossy().into_owned()),
    out_bytes,
    error: note,
    // `alt` is never written here: a re-encode keeps the caption the row already
    // has, which is the asymmetry `upsert`'s column list is built to express.
    ..Default::default()
  };
  // The row names the JPEG *before* the JPEG takes its name, and the order is the
  // protection. A run killed in the other order could leave a finished-looking
  // file no row claimed — the next run would see its name taken, push the photo
  // to `-2`, and leave the first one behind as an orphan the thumbnails pass then
  // failed to decode on every run. This way an interruption leaves either a
  // `.part` (swept next run, as before) or a row that owes a file, and a row that
  // owes a file is the one state the run after always heals out of the row itself.
  ctx.manifest.upsert(&rec)?;
  place_output(&tmp, &out_path)?;

  // A thumbnail belongs to a photograph, in whichever folder it landed: an exclusion
  // gets one like any other photo, and whether a display may draw it is the reader's
  // question, not this one's. The write comes *after* the keeper's own, so a thumbnail
  // is never the only proof that a photograph exists.
  //
  // Its name is the keeper's, taken from the path that actually landed rather than
  // from `stem`, because the name claimed may have pushed this photo to a `-2`: two
  // near-duplicates in one second own two names and their thumbnails have to be
  // findable by the same rule. A thumbnail that cannot be written is printed once by
  // the sink and left a hole; it does not touch the row, the counts or the exit.
  if let (Some(sink), Some(small)) = (ctx.thumbs, thumb.as_deref()) {
    sink.write(&out_path, small);
  }

  ctx.counters.wrote.fetch_add(1, Ordering::Relaxed);
  if too_small {
    ctx.counters.too_small.fetch_add(1, Ordering::Relaxed);
  }
  // Counted off the folder rather than the word, which is what makes
  // `keepers + exclusions + too_small = wrote` true by construction here rather
  // than by arithmetic in [`Summary`]. They are the same for everything a model
  // decided, but a re-rendered veto carries `keep` under an `excluded` status, and
  // a run printing `wrote 1 (final 1 · exclude 0 · small 0)` about a photo it
  // filed in `exclude/` would put the one number in the line that argues with the
  // library it describes. `small` stays apart on purpose: a photo the floor threw
  // out is counted by the rule that threw it out and not as an exclusion, because
  // the two numbers answer different questions — what the model said, and what the
  // operator's `[output].min_long_side` did.
  match (folder, too_small) {
    (Folder::Final, _) => {
      ctx.counters.keepers.fetch_add(1, Ordering::Relaxed);
    }
    (Folder::Exclude, false) => {
      ctx.counters.exclusions.fetch_add(1, Ordering::Relaxed);
    }
    (Folder::Exclude, true) => {}
  }
  Ok(Placed::Ours(out_path))
}

/// Which folder an answer puts a photo in.
///
/// Two folders because there are two answers, and no third place a photo can
/// wait: an unsure one goes out with the confident ones, carrying the probabilities
/// that failed to clear the bar in its own packet, which is what lets a moved
/// threshold re-decide it without asking the model again.
fn place_for(decision: Decision) -> Folder {
  match decision {
    Decision::Keep => Folder::Final,
    Decision::Exclude => Folder::Exclude,
  }
}

/// Encode `img` as a JPEG at `quality`.
///
/// By reference, because the same pixels are encoded twice over in one photo's life:
/// once at `[output].quality` for the keeper and once, fitted down, at
/// `[thumbs].quality` for its thumbnail. Taking the image by value would make the
/// second of those cost a copy of it.
pub(crate) fn encode_jpeg(
  img: &RgbImage,
  quality: u8,
) -> Result<Vec<u8>> {
  let mut buf = Vec::new();
  let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
  enc.encode_image(img).context("JPEG encoding")?;
  Ok(buf)
}

/// The bytes for disk: `jpeg` with `prov` spliced in as an EXIF packet.
///
/// Nothing here is allowed to cost a photo. A payload with too much in it has
/// fields dropped and says which; a packet that cannot be built at all, or a file
/// the splicer cannot read, leaves the photo unstamped and says that instead. Both
/// are worth an stderr line and neither is worth an `error` row, because an error
/// out of the stamping path would make provenance decide placement — the one thing
/// this tool promises it never does.
fn stamped(
  jpeg: &[u8],
  prov: &provenance::Provenance,
  src: &Path,
) -> Vec<u8> {
  let block = match prov.to_exif() {
    Ok(block) => block,
    Err(error) => {
      eprintln!(
        "no provenance in {}: {error:#}; writing the photo unstamped",
        src.display()
      );
      return jpeg.to_vec();
    }
  };
  if !block.dropped.is_empty() {
    eprintln!(
      "provenance for {} left out {}",
      src.display(),
      provenance::omitted(&block.dropped)
    );
  }
  match provenance::splice_app1(jpeg, &block.tiff) {
    Ok(stamped) => stamped,
    Err(error) => {
      eprintln!(
        "could not stamp {}: {error:#}; writing the photo unstamped",
        src.display()
      );
      jpeg.to_vec()
    }
  }
}

/// Claim the name `jpeg` will stand under and write the bytes to its `.part`
/// sibling, returning both.
///
/// **Staging and publishing are two functions because a row has to name the file
/// before the file stands under its `.jpg` name.** The `.part` spelling is what
/// keeps the bytes out of `Dirs::jpegs` and out of the thumbnails queue while the
/// row that will own them is being written, and the next run's sweep clears it if
/// this one is killed. The alternative — rename first, row second — leaves a
/// finished-looking JPEG that no row claims when a run dies between the two; the
/// run after that sees the name taken and pushes the photo to `-2`, orphaned.
fn stage_output(
  dir: &Path,
  previous: Option<&str>,
  stem: &str,
  jpeg: &[u8],
  claimed: &Mutex<HashSet<String>>,
) -> Result<(PathBuf, PathBuf)> {
  let out_path = claim_output_name(dir, stem, previous, claimed);
  let tmp = out_path.with_extension("jpg.part");
  std::fs::write(&tmp, jpeg)
    .with_context(|| format!("writing {}", tmp.display()))?;
  Ok((out_path, tmp))
}

/// Put staged bytes under the name the row already claims.
///
/// The one step that makes them visible to the folders, and it runs only after
/// [`Manifest::upsert`] has written the row naming `out_path`. If the process dies
/// before this, what is left is a row owing a JPEG rather than a JPEG no row claims;
/// if it dies after, both sides agree.
fn place_output(tmp: &Path, out_path: &Path) -> Result<()> {
  std::fs::rename(tmp, out_path)
    .with_context(|| format!("placing {}", out_path.display()))?;
  Ok(())
}

/// Pick an output path that nothing else is using.
///
/// The name is the capture second plus 32 bits of perceptual hash, so two
/// near-duplicates photographed in the same second really can want the same
/// name — with `near = "keep"` they would rename over each other and leave two
/// manifest rows pointing at one file. `previous` is the name this source path
/// already owns (it gets reused rather than pushed to `-2`), and `claimed`
/// covers names handed out to other workers in this run.
fn claim_output_name(
  dir: &Path,
  stem: &str,
  previous: Option<&str>,
  claimed: &Mutex<HashSet<String>>,
) -> PathBuf {
  let mut claimed = claimed.lock().unwrap_or_else(|e| e.into_inner());
  let mut n = 1u32;
  loop {
    let name = naming::variant(stem, n);
    let path = dir.join(&name);
    let already_ours =
      previous.is_some_and(|old| old == path.as_os_str());
    if already_ours || (!claimed.contains(&name) && !path.exists()) {
      claimed.insert(name);
      return path;
    }
    n += 1;
  }
}

#[cfg(test)]
mod tests {
  /// Step 3: one library, driven end to end. In its own file because it spans the
  /// whole crate — the walk, the folders, both models and the rebuild that is the
  /// point of all of it — rather than one module.
  mod scenario;

  use super::*;
  use crate::backfill;
  use crate::config::{Paths, Workers};
  use crate::dirs::{Dirs, Folder, THUMBS};
  use crate::manifest::{Listing, Occasion, UnreadableRow};
  use crate::model::{FakeJudge, FakeWriter};
  use crate::provenance::{Identity, IdentityForm};
  use crate::rebuild::{self, Finding};
  use rusqlite::Connection;
  use std::fs::{FileTimes, OpenOptions};
  use std::time::{Duration, SystemTime, UNIX_EPOCH};

  /// Makes one temp dir per call, so no two tests can share a tree.
  static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

  /// The one flag there is now: a run that writes. Every other behaviour step 7 used
  /// to take from a flag comes out of the library and the config instead, so a test
  /// that wants one says so by changing a row or a `[model]` key rather than by
  /// naming an option — which is the whole point of the step, and it means the queue
  /// cannot be driven one way by a flag and another way by the state.
  const OFF: Options = Options { dry_run: false };
  /// The same run, priced and not run: reads everything, writes nothing.
  const DRY: Options = Options { dry_run: true };

  /// `photo-collect rebuild --dry-run`: the folders, the rows and the packets
  /// compared, and nothing written. What the `check` command was, now that one
  /// command reads the library and reports it.
  fn reported(cfg: &Config, db: &Path) -> rebuild::Report {
    rebuild::run(
      cfg,
      db,
      rebuild::Options {
        dry_run: true,
        ..Default::default()
      },
      // A report writes nothing, so it has nothing to name and nobody to ask.
      None,
    )
    .unwrap()
  }

  /// The findings a report made, narrowed to the ones a test is about. Each named
  /// helper below is that one function with a pattern on it: a dry run reports a single
  /// mixed list, and a test about one kind of disagreement wants one kind out of it.
  fn of<T>(
    report: &rebuild::Report,
    pick: impl Fn(&Finding) -> Option<T>,
  ) -> Vec<T> {
    report.findings.iter().filter_map(pick).collect()
  }

  fn moved_of(report: &rebuild::Report) -> Vec<(String, Folder)> {
    of(report, |f| match f {
      Finding::Moved { src, folder, .. } => {
        Some((src.clone(), *folder))
      }
      _ => None,
    })
  }

  fn missing_of(report: &rebuild::Report) -> Vec<String> {
    of(report, |f| match f {
      Finding::Missing { src } => Some(src.clone()),
      _ => None,
    })
  }

  fn orphans_of(report: &rebuild::Report) -> Vec<PathBuf> {
    of(report, |f| match f {
      Finding::Orphan { out } => Some(out.clone()),
      _ => None,
    })
  }

  fn disagrees_of(
    report: &rebuild::Report,
  ) -> Vec<(PathBuf, String, Vec<&'static str>)> {
    of(report, |f| match f {
      Finding::Disagrees { out, src, claims } => {
        Some((out.clone(), src.clone(), claims.clone()))
      }
      _ => None,
    })
  }

  fn unstamped_of(report: &rebuild::Report) -> Vec<PathBuf> {
    of(report, |f| match f {
      Finding::Unstamped { out } => Some(out.clone()),
      _ => None,
    })
  }

  fn unreadable_of(
    report: &rebuild::Report,
  ) -> Vec<(PathBuf, String)> {
    of(report, |f| match f {
      Finding::Unreadable { out, why } => {
        Some((out.clone(), why.clone()))
      }
      _ => None,
    })
  }

  fn unfiled_of(report: &rebuild::Report) -> Vec<(String, Folder)> {
    of(report, |f| match f {
      Finding::Unfiled { src, folder } => {
        Some((src.clone(), *folder))
      }
      _ => None,
    })
  }

  fn unread_rows_of(
    report: &rebuild::Report,
  ) -> Vec<(String, String)> {
    of(report, |f| match f {
      Finding::UnreadRow { src, status } => {
        Some((src.clone(), status.clone()))
      }
      _ => None,
    })
  }

  /// A run whose model finds every photo worth keeping — [`keep_everything`] with no
  /// flags. The tests below are about the walk, the dedup index and the encoder, and
  /// the judge is here because a photo needs an answer before it has a folder to stand
  /// in, and `run` requires a model to ask.
  fn kept(cfg: &Config, state_path: &Path) -> Result<Summary> {
    keep_everything(cfg, OFF, state_path)
  }

  fn found(size: i64, mtime: i64) -> Found {
    Found {
      path: "/x/a.jpg".into(),
      size,
      mtime_ns: mtime,
    }
  }

  fn row(status: Status, size: i64, mtime: i64) -> Record {
    Record {
      src_path: "/x/a.jpg".into(),
      size,
      mtime_ns: mtime,
      status,
      ..Default::default()
    }
  }

  #[test]
  fn new_files_are_processed() {
    assert!(needs_processing(None, &found(1, 1)));
  }

  /// The transition table in one place: every status, and what the queue makes of
  /// the file when its JPEG is there and when it is not.
  ///
  /// The shape *is* the rule, and until now it was only implied — `gone` is the
  /// one row that is never `Skip` (a source that came back is always somebody's
  /// question, and the only question left is whether the bytes did), and the rows
  /// that say `Skip` with their JPEG in place are exactly the terminal ones. That
  /// last sentence is the assertion at the bottom, read out of the table rather than
  /// written beside the enum, which is what makes the type and the machine argue
  /// instead of drift.
  ///
  /// There is no flag axis, and that is the point: an earlier version of this table
  /// had one column per flag that could reopen a decided photo, and every column was
  /// a *choice the operator had to remember to make*. Now `error` is owed in every
  /// row, and the one thing that can still send a placed photo back to the model is a
  /// gap in its own answers — which is a fact about the row rather than a column
  /// here, so it gets a test of its own
  /// (`a_placed_row_whose_answers_predate_the_questions_goes_back`).
  ///
  /// Read `excluded` next to `placed` and the row this plan turns on is visible:
  /// both have their JPEG, both are left alone; both have lost it, both are owed
  /// one. A threshold that moved is not on this table either: that is the
  /// reclassification pass, and it moves rows without the queue ever seeing them.
  #[test]
  fn the_queue_table_answers_every_status() {
    let dir = TempDir::new("cause");
    let present = dir.0.join("a.jpg");
    std::fs::write(&present, b"a jpeg").unwrap();
    let missing = dir.0.join("not-here.jpg");
    // Whether this build can decode what a row recorded as undecodable is a
    // fact about the binary rather than about the library, so the expectation
    // asks the same question `cause` asks — of the row's `format`, below —
    // instead of hard-coding one answer.
    let heic = if Format::Heic.supported() {
      Cause::Work
    } else {
      Cause::Skip
    };
    let table: Vec<(Status, Cause, Cause)> = vec![
      // A keeper that has its JPEG is finished; one that has lost it is not,
      // because outputs get moved and deleted by hand and `placed` has no other
      // way to notice.
      (Status::Placed, Cause::Skip, Cause::Work),
      (Status::DupExact, Cause::Skip, Cause::Skip),
      (Status::DupNear, Cause::Skip, Cause::Skip),
      (Status::Unsupported, heic, heic),
      // A failed target is a missing target: owed on every run, because there is
      // nothing on the row to retry *from* and no flag worth trusting somebody to
      // remember at three in the morning.
      (Status::Error, Cause::Work, Cause::Work),
      // `gone` is the row that answers about the *source*: a JPEG that survived
      // is re-keyed by a hash, and one that went missing with the source is owed
      // a re-encode whatever the cache key says.
      (Status::Gone, Cause::Cache, Cause::Work),
      // Terminal in the sense that its answer stands, and live in the sense that
      // its file is a target: `exclude/` is the record of what is out.
      (Status::Excluded, Cause::Skip, Cause::Work),
    ];

    let at = |status: Status, out: &Path| Record {
      src_path: "/x/a.jpg".into(),
      size: 1,
      mtime_ns: 1,
      status,
      // `unsupported` is the one status whose answer depends on which
      // decoders are in this binary, and the column it asks about is
      // `format`. Every other status leaves it NULL, as the run does.
      format: (status == Status::Unsupported)
        .then(|| Format::Heic.to_string()),
      // Decided, because `placed` is also being tested for the JPEG that is
      // not there, and a row with nothing on either side of it would blur the
      // two. No `answers`, which is the ordinary row's shape for the purposes
      // of this table: nothing was asked of it that it has not already said.
      decision: Some(Decision::Keep.as_str().into()),
      out_path: Some(out.to_string_lossy().into_owned()),
      ..Default::default()
    };
    for (status, with_jpeg, without) in &table {
      for (want, out, said) in [
        (with_jpeg, present.as_path(), "still"),
        (without, missing.as_path(), "no longer"),
      ] {
        let row = at(*status, out);
        assert_eq!(
          cause(Some(&row), &found(1, 1)),
          *want,
          "a {status} row whose jpeg is {said} on disk"
        );
      }
    }

    // The invariant, read out of the table above. `unsupported` is set aside on
    // purpose, and the reason is worth the sentence: in a build without the
    // decoder it skips and is still not terminal, because what repays it is a
    // different binary rather than a different run.
    let mut from_the_table: Vec<&str> = table
      .iter()
      .filter(|(status, with_jpeg, _)| {
        *status != Status::Unsupported && *with_jpeg == Cause::Skip
      })
      .map(|(s, ..)| s.as_str())
      .collect();
    let mut from_the_type: Vec<&str> = Status::ALL
      .iter()
      .filter(|s| s.is_terminal())
      .map(|s| s.as_str())
      .collect();
    // Compared sorted. Terminality is a set property, and a table reordered to read
    // better is not the queue disagreeing with the type — an assertion that fails
    // over the order would report the rule broken when only the prose moved.
    from_the_table.sort_unstable();
    from_the_type.sort_unstable();
    assert_eq!(
      from_the_table, from_the_type,
      "`is_terminal` and the queue have to agree about which photos a run \
       leaves alone: the table says {from_the_table:?}, the type says \
       {from_the_type:?}"
    );
  }

  /// The same queue read a second way: the reason a run prints, rather than the
  /// [`Cause`] its cascade acts on.
  ///
  /// The line a person decides "let it finish, or the config is wrong" from, so the
  /// mapping earns the same table as `cause` — and the table is driven by `cause`
  /// itself rather than by restated expectations, because the two are one decision
  /// read by two readers. The failure this guards is the summary and the front of
  /// the run saying different things about the same photo.
  ///
  /// Every row uses a *stale* cache key (`found(2, 2)` against a size-1, mtime-1
  /// row) so nothing lands on `Skip` and the whole mapping is visible. What each
  /// status owes, JPEG present and JPEG gone, comes from the table above; what is
  /// pinned here is the reading of it an operator gets — that a folder emptied by
  /// hand prints as `missing JPEG` rather than as the `retry` of a library nobody
  /// can finish, and that a retired row's news is `source returned` rather than
  /// `cache key moved`. Which of these actually costs a request is a fact about the
  /// content hash as much as about the reason, so it is pinned where the model is
  /// faked: `touching_a_source_re_keys_it_rather_than_re_encoding_it` and
  /// `a_deleted_exclusion_is_written_and_its_neighbour_left_alone`.
  #[test]
  fn every_queued_file_has_exactly_one_reason() {
    let dir = TempDir::new("reason");
    let present = dir.0.join("a.jpg");
    std::fs::write(&present, b"a jpeg").unwrap();
    let missing = dir.0.join("not-here.jpg");
    let heic = if Format::Heic.supported() {
      Reason::Retry
    } else {
      Reason::CacheKey
    };
    let at = |status: Status, out: &Path| Record {
      src_path: "/x/a.jpg".into(),
      size: 1,
      mtime_ns: 1,
      status,
      format: (status == Status::Unsupported)
        .then(|| Format::Heic.to_string()),
      decision: Some(Decision::Keep.as_str().into()),
      out_path: Some(out.to_string_lossy().into_owned()),
      ..Default::default()
    };
    // `(status, queued-for with its jpeg standing, queued-for with it gone)`.
    let table: Vec<(Status, Reason, Reason)> = vec![
      // A keeper that lost its file is re-rendered out of its own answers, so the
      // run pays for an encode and nothing else. A keeper whose key moved pays for
      // one `UPDATE`.
      (Status::Placed, Reason::CacheKey, Reason::Refill),
      (Status::DupExact, Reason::CacheKey, Reason::CacheKey),
      (Status::DupNear, Reason::CacheKey, Reason::CacheKey),
      (Status::Unsupported, heic, heic),
      // A failure has nothing on the row to retry from, so it is the one shape
      // that is always owed a question.
      (Status::Error, Reason::Retry, Reason::Retry),
      // `gone` reads as the source coming back whether or not its key also moved:
      // that is the news, and it is the reason checked ahead of `Cause::Cache`.
      (Status::Gone, Reason::Returned, Reason::Returned),
      // An exclusion is a folder's row like any other, and a refill reads its own
      // word off itself — a hand's veto included.
      (Status::Excluded, Reason::CacheKey, Reason::Refill),
    ];
    for (status, with, without) in &table {
      for (want, out, said) in [
        (with, present.as_path(), "standing"),
        (without, missing.as_path(), "gone"),
      ] {
        let row = at(*status, out);
        assert_eq!(
          Reason::of(Some(&row), cause(Some(&row), &found(2, 2))),
          Some(*want),
          "a {status} row with its jpeg {said} is queued for one reason"
        );
      }
    }

    // The two shapes the table cannot reach: no row at all, and no work at all.
    assert_eq!(
      Reason::of(None, Cause::Cache),
      Some(Reason::New),
      "a path nobody has read is not one whose cache key moved"
    );
    let settled = at(Status::Placed, present.as_path());
    assert_eq!(
      Reason::of(Some(&settled), cause(Some(&settled), &found(1, 1))),
      None,
      "and a file the queue has no use for has no reason"
    );
  }

  /// The line, what it leaves out, and the one word it is not allowed to overpromise.
  #[test]
  fn the_queue_line_names_only_what_happened() {
    let mut mix = QueueMix::default();
    mix.bump(Reason::New);
    mix.bump(Reason::New);
    mix.bump(Reason::Refill);
    assert_eq!(
      mix.line(3),
      "queued 3: 2 no row · 1 missing JPEG",
      "in declaration order, whatever order the walk found them, and a reason \
       the run never saw is no part of the line"
    );
    // The one label that is load-bearing for a decision somebody makes in the first
    // ten seconds. A renamed tree arrives at paths with no row, so this is the word
    // twenty thousand photos print before rule 2 has had its turn to follow them by
    // content hash — and a queue that reads as a first ingest is a queue an operator
    // stops, discarding the free re-key the cascade bought. So the word has to be
    // about what the run actually knows at that point, which is the manifest's
    // silence about a *path*, and never about whether the photo is new: the old
    // wording ("never seen") was a claim about the photo, and wrong for a rename.
    assert!(
      ["row", "path"]
        .iter()
        .any(|word| Reason::New.label().contains(word)),
      "\"{}\" speaks about the photo, which is more than a queue built before the \
       first hash can know — a renamed source prints this word too",
      Reason::New.label()
    );
    // Every label is used, so a `Reason` added to the enum cannot arrive without
    // one — and the queue size is printed rather than summed, so the parts are
    // free to leave a `Reason::of` arm unanswered and show up as the arithmetic
    // not adding up.
    for r in Reason::ALL {
      assert!(
        !r.label().is_empty(),
        "a reason with no label prints a hole in the line"
      );
    }
  }

  /// The summary line's wording, pinned end to end, and the two rules its numbers
  /// have to satisfy.
  ///
  /// `line()` is the whole interface between a run and the person watching it, and
  /// the wording is now load-bearing in a way it was not when the fields were the
  /// only spelling: `wrote` and `final` mean what the folders mean, `untouched` is
  /// a subtraction, and `dup` folded two numbers into one. A test that prints the
  /// line is the only way to notice when one of those drifts.
  ///
  /// Below the exact string, the rule the loop over the fields checks: *every
  /// number the struct holds is a number the line prints, and prints once*. That is
  /// the failure `line`'s own doc names — a counter added to `Summary` and quietly
  /// never read — with the reverse caught alongside it, since one word per idea is
  /// the line's own rule too. The cascade's three are checked against
  /// [`Summary::cascade`] for the same reason, since they print on a line of their
  /// own.
  #[test]
  fn the_summary_line_prints_every_number_the_run_has() {
    // Every value below is chosen so its digits appear nowhere else on the line,
    // which is what makes the loop under it able to fail: `contains` is satisfied by
    // a substring, so a fixture reading `asked 12 … small 12` lets a `line()` that
    // dropped `asked` pass on the strength of `small`. `exclusions: 0` was the worst
    // of these — zero is on the line whatever the code does. The partition
    // (`final + exclude + small = wrote`) and the subtraction (`scanned - queued`)
    // still hold, so the numbers look odd and the arithmetic they check does not.
    let run = Summary {
      scanned: 40063,
      queued: 971,
      asked: 26,
      gone: 4009,
      wrote: 1455,
      dup_exact: 101,
      dup_near: 3607,
      keepers: 576,
      exclusions: 830,
      too_small: 49,
      unsupported: 19,
      errors: 233,
      renamed: 41,
      rekeyed: 306,
      restamped: 7,
      ..Default::default()
    };
    assert_eq!(
      run.line(),
      "scanned 40063 · untouched 39092 · queued 971 · asked 26 · wrote 1455 \
       (final 576 · exclude 830 · small 49) · dup 3708 (exact 101 · near 3607) · \
       unsupported 19 · errors 233 · gone 4009",
      "the story in four questions: what you looked at, what you needed to \
       do, what it cost, what is different now"
    );
    assert_eq!(
      run.cascade(),
      "41 renamed · 306 re-keyed · 7 re-stamped"
    );

    // Nothing was opened, so nothing was written: the split is a partition of
    // `wrote`, and the walk's remainder is `untouched`. Both are arithmetic the
    // worker upholds by construction (`process_one` bumps the folder with the
    // write) rather than something `line()` gets to invent.
    assert_eq!(
      run.keepers + run.exclusions + run.too_small,
      run.wrote,
      "the parenthesised group is the whole of `wrote`, with nothing \
       counted twice and nothing left out"
    );
    assert_eq!(
      run.untouched(),
      run.scanned - run.queued,
      "`untouched` is the walk minus the queue, which is the only thing \
       that makes it a claim about the cache key rather than a new count"
    );

    // Every number the struct holds is a number the line prints, and prints once:
    // one word per idea is the line's own rule, so a counter printed twice is as
    // much a finding as one printed never. A counter added to `Summary` tomorrow and
    // forgotten in `line()` fails here, rather than arriving as the silence `line`'s
    // doc says it must not.
    let onces =
      |hay: &str, n: usize| hay.matches(&n.to_string()).count();
    let line = run.line();
    for n in [
      run.scanned,
      run.untouched(),
      run.queued,
      run.asked,
      run.wrote,
      run.keepers,
      run.exclusions,
      run.too_small,
      run.dup_exact,
      run.dup_near,
      run.unsupported,
      run.errors,
      run.gone,
    ] {
      assert_eq!(
        onces(&line, n),
        1,
        "{n} is not printed exactly once: {line}"
      );
    }
    let cascade = run.cascade();
    for n in [run.renamed, run.rekeyed, run.restamped] {
      assert_eq!(
        onces(&cascade, n),
        1,
        "{n} is not printed exactly once on the cascade line: {cascade}"
      );
    }

    // The one line that is not a count, and so the one that does not ride on the
    // summary above: an unreadable root has to reach the operator through the
    // same tail on every line the run prints.
    let limped = Summary {
      scanned: 100,
      skipped_roots: 2,
      ..Default::default()
    };
    assert!(
      limped.line().ends_with(" · sources skipped 2"),
      "{}",
      limped.line()
    );
    assert_eq!(
      limped.preview(),
      "scanned 100 photos · 100 untouched · 0 queued · sources skipped 2",
      "a dry run says the same words as the run it prices"
    );
    assert_eq!(
      limped.idle(7),
      "nothing queued · 100 photos untouched · sources skipped 2 · \
       7 rows this build cannot read",
      "and the idle run says how much of the library it left alone, which \
       is the difference between an empty share and a finished one"
    );
  }

  /// Only keepers form occasions, and only two statuses name a folder.
  #[test]
  fn only_placed_rows_are_groupable() {
    assert!(Status::Placed.is_groupable());
    assert_eq!(
      Status::ALL.iter().filter(|s| s.is_groupable()).count(),
      1,
      "an occasion is made of keepers, and of nothing else"
    );
  }

  #[test]
  fn unchanged_terminal_files_are_skipped() {
    for s in [Status::DupExact, Status::DupNear] {
      assert!(!needs_processing(Some(&row(s, 1, 1)), &found(1, 1)));
    }
  }

  /// A failed target is a missing target, which is what `rsync` does with one.
  /// There is no flag on this rule because there is nothing on the row to retry
  /// *from*: no folder, no decision, no answers. The point of asserting it is that
  /// an error row cannot be left in the library looking finished — `stats` prints
  /// the reason off the same row, and the next run asks again.
  #[test]
  fn an_error_row_is_asked_again_on_every_run() {
    assert!(needs_processing(
      Some(&row(Status::Error, 1, 1)),
      &found(1, 1)
    ));
  }

  #[test]
  fn changed_or_reappeared_files_are_reprocessed() {
    assert!(needs_processing(
      Some(&row(Status::Placed, 2, 1)),
      &found(1, 1)
    )); // size changed
    assert!(needs_processing(
      Some(&row(Status::Placed, 1, 2)),
      &found(1, 1)
    )); // mtime changed
    assert!(needs_processing(
      Some(&row(Status::Gone, 1, 1)),
      &found(1, 1)
    )); // reappeared
  }

  /// A `placed` row with no decision is not work — and no such row exists. Every
  /// photo that reaches a folder is asked on the way in, and the size floor
  /// excludes rather than places. This is the guard against re-adding the arm that
  /// read a missing decision as a debt: re-encoding one would write the same JPEG
  /// back over itself in pursuit of a question nobody owes.
  #[test]
  fn a_placed_row_with_no_decision_is_not_work() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = None;
    assert!(
      !needs_processing(Some(&placed), &found(1, 1)),
      "an undecided row is left alone, not churned"
    );
    // A decided photo stays decided, and neither is reopened without a reason
    // written on the row.
    placed.decision = Some("keep".into());
    assert!(!needs_processing(Some(&placed), &found(1, 1)));
  }

  /// The row that replaces `--re-ask`: a keeper whose stored answers do not cover
  /// the questions asked now owes the difference, and an ordinary run asks it.
  ///
  /// The three shapes on the floor of this rule are the ones that matter, and two of
  /// them are *not* work. A row with no answers at all is never queued for a missing
  /// question — the size floor excludes without asking, and a rebuilt packet that ran
  /// out of room dropped its `ans=` — so reading a NULL as "covers nothing" would put
  /// every thumbnail in the library back in the queue on every run, forever, for an
  /// answer it can never be given. And an exclusion is not reopened either: a photo
  /// that is out may be out because a person put it there, and no new question is
  /// evidence against that.
  #[test]
  fn a_placed_row_whose_answers_predate_the_questions_goes_back() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = Some("keep".into());
    // Asked under the current set: nothing is owed.
    let asked_now: String = decide::QUESTIONS
      .iter()
      .map(|q| format!("\"{}\":0.01", q.id))
      .collect::<Vec<_>>()
      .join(",");
    placed.answers = Some(format!("{{{asked_now}}}"));
    assert!(
      !needs_processing(Some(&placed), &found(1, 1)),
      "answers that cover the questions settle the matter"
    );

    // One question short of covering them — the shape a build that added a question
    // leaves every existing row in.
    placed.answers = Some("{\"blur\":0.01}".into());
    assert!(
      needs_processing(Some(&placed), &found(1, 1)),
      "a keeper asked under every question but one owes the one it was never asked"
    );

    // Never asked at all: not a debt, and not queued.
    placed.answers = None;
    assert!(
      !needs_processing(Some(&placed), &found(1, 1)),
      "a photo nobody ever asked is not chased for an answer it cannot be given"
    );

    // An exclusion is terminal even with a gap in its answers, and the reason is
    // the folder: `exclude/` holds a person's veto as well as a model's no, and a
    // new question cannot argue with either.
    let mut excluded = row(Status::Excluded, 1, 1);
    excluded.decision = Some("exclude".into());
    excluded.answers = Some("{\"blur\":0.01}".into());
    assert!(
      !needs_processing(Some(&excluded), &found(1, 1)),
      "an exclusion is not reopened by a question it never answered"
    );
  }

  /// The criteria fingerprint, and the two things it has to be.
  ///
  /// It has to *move* when a knob moves — otherwise a changed `[model]` never reaches
  /// the library, which is the whole feature — and it has to *come back* as the
  /// criteria it was written from, because the reclassification guard works by
  /// re-running yesterday's decision over today's answers. A hash would satisfy the
  /// first and be silent on the second, which is why this asserts the round trip
  /// rather than a length.
  #[test]
  fn the_criteria_are_spelled_so_they_can_be_read_back() {
    let today = Criteria::new(
      decide::DEFAULT_EXCLUDE
        .iter()
        .map(|id| id.to_string())
        .collect(),
      0.35,
    );
    let spelled = today.fingerprint();
    assert_eq!(
      Criteria::from_fingerprint(&spelled)
        .expect("readable")
        .fingerprint(),
      spelled,
      "the spelling round-trips, so a run can re-decide as the old one did"
    );
    // The same list in another order is the same criteria: nobody owes a pass over
    // thirty thousand rows for having typed the four names in a different order.
    let reordered = Criteria::new(
      ["sensitive", "blur", "screenshot", "document"]
        .iter()
        .map(|id| id.to_string())
        .collect(),
      0.35,
    );
    assert_eq!(reordered.fingerprint(), spelled);
    // The two knobs that mean something, and the question set, which is not a knob
    // but changes the answer just the same.
    assert_ne!(
      Criteria::new(vec!["blur".into()], 0.35).fingerprint(),
      spelled
    );
    assert_ne!(
      Criteria::new(today_objects(&spelled), 0.5).fingerprint(),
      spelled
    );
    // Junk is refused rather than guessed at, which is what lets a hand-edited row
    // make the pass decline instead of invent a policy.
    assert!(Criteria::from_fingerprint("exclude=blur").is_none());
    assert!(Criteria::from_fingerprint("nonsense").is_none());
  }

  /// The excluded ids out of a fingerprint, for the assertion above that only the
  /// floor moved. Reading them back rather than retyping them keeps the test about
  /// the number.
  fn today_objects(spelled: &str) -> Vec<String> {
    let field = spelled
      .split_whitespace()
      .find(|f| f.starts_with("exclude="))
      .unwrap_or("exclude=");
    field["exclude=".len()..]
      .split(',')
      .filter(|s| !s.is_empty())
      .map(str::to_string)
      .collect()
  }

  /// The guard, run over a library with every shape a hand can leave behind.
  ///
  /// `moved` is the feature: the criteria loosened, and the photo the model itself
  /// excluded comes back into `final/` for the price of a rename and one `UPDATE`,
  /// with no model called. `hands` is the guard: the rescued photo sits in `final/`
  /// over answers that say otherwise, and the pass leaves it exactly where the person
  /// put it. The two look identical to a rule that only reads `decision` — which is
  /// what the old `--re-ask` warning was, and why it had to warn instead of
  /// promising. Comparing the **folder** against what the *recorded* criteria would
  /// have produced tells them apart, and this is the number the plan asks for.
  #[test]
  fn reclassifying_moves_the_rows_the_criteria_moved_and_not_the_others(
  ) {
    let fx = Fixture::new("reclassify");
    let manifest = Manifest::open(&fx.db).unwrap();
    let dirs = Dirs {
      final_dir: fx.f.clone(),
      exclude_dir: fx.x.clone(),
    };
    // Loosened: an answer of 0.5 used to be an objection and now is not.
    let before = Criteria::new(vec!["blur".into()], 0.3);
    let after = Criteria::new(vec!["blur".into()], 0.6);
    manifest.set_meta(CRITERIA, &before.fingerprint()).unwrap();
    let answers = "{\"blur\":0.5}";

    // The model's own exclusion, sitting where the model put it.
    let moved_out = fx.x.join("20240714-143022_aaaa.jpg");
    std::fs::write(&moved_out, b"a jpeg").unwrap();
    manifest
      .upsert(&Record {
        src_path: "/x/model.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Excluded,
        decision: Some("exclude".into()),
        answers: Some(answers.into()),
        out_path: Some(moved_out.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    // The same answer, rescued by a hand: the folder read wrote `keep` over the
    // probabilities, which never moved.
    let rescued = fx.f.join("20240714-143023_bbbb.jpg");
    std::fs::write(&rescued, b"a jpeg").unwrap();
    manifest
      .upsert(&Record {
        src_path: "/x/rescued.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Placed,
        decision: Some("keep".into()),
        answers: Some(answers.into()),
        out_path: Some(rescued.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    // And the thumbnail: no answers, so nothing to re-read it under.
    manifest
      .upsert(&Record {
        src_path: "/x/thumb.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Excluded,
        decision: None,
        error: Some("too small: 40x40".into()),
        out_path: Some(
          fx.x.join("thumb.jpg").to_string_lossy().into_owned(),
        ),
        ..Default::default()
      })
      .unwrap();

    let pass =
      reclassify(&manifest, &dirs, &after, &HashMap::new(), false)
        .unwrap()
        .expect("the criteria had moved");
    assert_eq!((pass.moved, pass.hands), (1, 1), "{}", pass.line());

    // The file travelled with the row, or the next `rebuild` would have moved the
    // row straight back.
    assert!(!moved_out.exists(), "the exclusion's old path is empty");
    let now = manifest.get("/x/model.jpg").unwrap().unwrap();
    assert_eq!(now.status, Status::Placed);
    assert_eq!(now.decision.as_deref(), Some("keep"));
    assert_eq!(
      now.out_path.as_deref(),
      Some(fx.f.join("20240714-143022_aaaa.jpg").to_string_lossy().as_ref()),
      "same name, other folder: a reclassification is not a reason a file becomes \
       hard to find"
    );

    let kept = manifest.get("/x/rescued.jpg").unwrap().unwrap();
    assert_eq!(kept.status, Status::Placed, "the rescue stands");
    assert!(rescued.exists(), "and so does its file, untouched");
    assert!(
      manifest.get("/x/thumb.jpg").unwrap().is_some(),
      "a row with no answers is left out of it entirely"
    );

    // And the criteria are recorded, so the pass does not run twice — the second one
    // has nothing to report and prints nothing.
    assert_eq!(
      reclassify(&manifest, &dirs, &after, &HashMap::new(), false)
        .unwrap()
        .as_ref(),
      None,
      "the same criteria twice is not a second pass"
    );
  }

  /// The collision [`rename_into`] exists for, and the row following the photo into
  /// the name it actually landed under.
  ///
  /// Two folders holding one name is rare — the name is a capture second plus 32 bits
  /// of perceptual hash — but the destination already holding it is precisely the
  /// case the helper numbers a name to escape, and the row's `out_path` is the only
  /// place that answer is kept. Write the plain name back and three things go wrong
  /// at once: the row points at a JPEG belonging to another photo, it *believes* it
  /// holds its own (the path it names really exists, so `output_missing` calls the
  /// photo finished and no later run corrects it), and the file that really moved is
  /// left for a rebuild to find standing in a folder no row claims.
  #[test]
  fn a_reclassified_photo_takes_the_name_it_landed_under() {
    let fx = Fixture::new("reclassify-collision");
    let manifest = Manifest::open(&fx.db).unwrap();
    let dirs = Dirs {
      final_dir: fx.f.clone(),
      exclude_dir: fx.x.clone(),
    };
    let before = Criteria::new(vec!["blur".into()], 0.3);
    let after = Criteria::new(vec!["blur".into()], 0.6);
    manifest.set_meta(CRITERIA, &before.fingerprint()).unwrap();

    let name = "20240714-143022_aaaa.jpg";
    let excluded = fx.x.join(name);
    std::fs::write(&excluded, b"the excluded jpeg").unwrap();
    // The same name, already standing in the destination, from another photo.
    std::fs::write(fx.f.join(name), b"another photo").unwrap();
    manifest
      .upsert(&Record {
        src_path: "/x/model.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Excluded,
        decision: Some("exclude".into()),
        answers: Some("{\"blur\":0.5}".into()),
        out_path: Some(excluded.to_string_lossy().into_owned()),
        ..Default::default()
      })
      .unwrap();

    reclassify(&manifest, &dirs, &after, &HashMap::new(), false)
      .unwrap()
      .expect("the criteria had moved");

    let row = manifest.get("/x/model.jpg").unwrap().unwrap();
    let dest = PathBuf::from(row.out_path.as_deref().unwrap());
    assert_eq!(dest.parent(), Some(fx.f.as_path()));
    assert_ne!(
      dest.file_name().unwrap().to_string_lossy(),
      name,
      "numbered, because the plain name was somebody else's"
    );
    assert_eq!(
      std::fs::read(&dest).unwrap(),
      b"the excluded jpeg",
      "the row names the file it actually moved"
    );
    assert!(!excluded.exists(), "and the old folder let it go");
    assert_eq!(
      std::fs::read(fx.f.join(name)).unwrap(),
      b"another photo",
      "the photo that was standing there keeps its own file"
    );
  }

  /// A criteria change that moved no row and met no hand prints nothing.
  ///
  /// The easy way to reach it: a library of keepers and a nudged `review_lo`. The
  /// pass runs, and the line it would print ends by attributing rows to a hand that
  /// touched none of them — `criteria: 0 rows reclassified · 0 left alone (a hand
  /// decided them, and the folder keeps their word)`. Recording the criteria is the
  /// whole of what such a run owes, and it does that; the number that proves the
  /// guard ran is only worth printing when there is one.
  #[test]
  fn a_criteria_change_that_moves_nothing_says_nothing() {
    let fx = Fixture::new("criteria-noop");
    let manifest = Manifest::open(&fx.db).unwrap();
    let dirs = Dirs {
      final_dir: fx.f.clone(),
      exclude_dir: fx.x.clone(),
    };
    let stale = Criteria::new(vec!["blur".into()], 0.3);
    manifest.set_meta(CRITERIA, &stale.fingerprint()).unwrap();
    manifest
      .upsert(&Record {
        src_path: "/x/a.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Placed,
        decision: Some("keep".into()),
        answers: Some("{\"blur\":0.1}".into()),
        out_path: Some(
          fx.f.join("a.jpg").to_string_lossy().into_owned(),
        ),
        ..Default::default()
      })
      .unwrap();

    assert_eq!(
      reclassify(
        &manifest,
        &dirs,
        &Criteria::new(vec!["blur".into()], 0.9),
        &HashMap::new(),
        false
      )
      .unwrap()
      .as_ref(),
      None,
      "an answer nobody objected to is not moved by raising the floor"
    );
    assert_eq!(
      manifest.meta(CRITERIA).unwrap().unwrap(),
      Criteria::new(vec!["blur".into()], 0.9).fingerprint(),
      "and the new criteria are on record all the same"
    );
  }

  /// Both halves of the criteria line, and the reason the second one is on it.
  ///
  /// The plan asks for the number that proves the guard ran, and `moved` alone is
  /// the number that would have been printed before the guard existed: `hands` is
  /// the part that says *why* a row stayed, which is what an operator weighing a
  /// threshold change actually wants. `main` prints the line without condition, so
  /// this is the only place its wording is checked.
  #[test]
  fn the_criteria_line_prints_both_halves_of_the_guard() {
    let line = Reclassified {
      moved: 341,
      hands: 12,
    }
    .line();
    assert!(line.contains("341 rows reclassified"), "{line}");
    assert!(line.contains("12 left alone"), "{line}");
    assert!(line.contains("hand"), "{line}");
  }

  /// A run that has never recorded criteria records them and changes nothing —
  /// which is the state a `rebuild` leaves a library in, and the right answer for it
  /// rather than a hole in it. A rebuilt row's `decision` is what its *folder* said,
  /// and the folder is the record a reclassification exists to respect; what the run
  /// gives up is any drift that predates the lost database, which is a debt to the
  /// folders either way.
  #[test]
  fn a_library_with_no_recorded_criteria_is_recorded_and_left_alone()
  {
    let fx = Fixture::new("first-criteria");
    let manifest = Manifest::open(&fx.db).unwrap();
    let dirs = Dirs {
      final_dir: fx.f.clone(),
      exclude_dir: fx.x.clone(),
    };
    manifest
      .upsert(&Record {
        src_path: "/x/a.jpg".into(),
        size: 1,
        mtime_ns: 1,
        status: Status::Excluded,
        decision: Some("exclude".into()),
        answers: Some("{\"blur\":0.5}".into()),
        out_path: Some(
          fx.x.join("a.jpg").to_string_lossy().into_owned(),
        ),
        ..Default::default()
      })
      .unwrap();
    // The loosest criteria imaginable: everything on the row should want to move, if
    // the pass were willing to guess what it was decided under.
    let loose = Criteria::new(vec![], 0.99);
    assert_eq!(
      reclassify(&manifest, &dirs, &loose, &HashMap::new(), false)
        .unwrap()
        .as_ref(),
      None,
      "nothing on record means no reclassification"
    );
    assert_eq!(
      manifest.get("/x/a.jpg").unwrap().unwrap().status,
      Status::Excluded,
      "and the row is exactly where it was"
    );
    assert_eq!(
      manifest.meta(CRITERIA).unwrap().as_deref(),
      Some(loose.fingerprint().as_str()),
      "but the next run has something to compare against"
    );
  }

  /// The line that answers "did this start, and is it pointed where I meant" — so both
  /// halves are in it, including the half where a key was never set.
  #[test]
  fn the_startup_line_names_the_run_and_every_folder() {
    let cfg = Config {
      paths: Paths {
        library: None,
        sources: vec![
          PathBuf::from("/mnt/photos"),
          PathBuf::from("/Volumes/SD card"),
        ],
        final_dir: Some(PathBuf::from("/vol/lib/final")),
        exclude: None,
      },
      ..Default::default()
    };
    assert_eq!(
      announcement(&cfg, OFF),
      "ingest: /mnt/photos, /Volumes/SD card → final /vol/lib/final \
       · exclude (not set)"
    );
    // Spelled as the command was.
    assert_eq!(
      announcement(&cfg, DRY),
      "ingest --dry-run: /mnt/photos, /Volumes/SD card → final \
       /vol/lib/final · exclude (not set)"
    );
  }

  /// A run with no model has nowhere honest to put what it converts: it would
  /// re-encode the library and leave every photo in a folder whose meaning nobody had
  /// settled. There used to be a flag that said otherwise, and a folder to hold the
  /// result; both are gone, so the refusal names the one thing to do about it, and
  /// comes before a row is written.
  #[test]
  fn a_run_without_a_model_is_refused_before_anything_moves() {
    let src = TempDir::new("src");
    let state = TempDir::new("state");
    let s = src.0.join("s");
    std::fs::create_dir_all(&s).unwrap();
    make_jpeg(&s.join("a.jpg"), 0);
    let cfg = Config {
      paths: Paths {
        library: None,
        sources: vec![s.clone()],
        final_dir: Some(s.join("f")),
        exclude: Some(s.join("x")),
      },
      ..Default::default()
    };
    let db = state.0.join("db.sqlite3");
    let err = run(&cfg, OFF, &db).unwrap_err().to_string();
    assert!(err.contains("[model].url"), "{err}");
    assert!(
      !db.exists(),
      "refused before the manifest is opened, not midway through a rewrite"
    );
    // A dry run is the exception, and its own reason: it asks nothing of anybody, so
    // it has nothing to require. Pricing a library before a server is standing up is
    // the first thing anyone does with one.
    let priced = run(&cfg, DRY, &db).unwrap();
    assert_eq!(
      priced.queued, 1,
      "the one photo, quoted and not touched"
    );
  }

  /// Ingest settles the occasions on the way out, so there is no second command
  /// to remember: photos placed in one afternoon become one occasion, and a
  /// duplicate is not a second moment in time.
  #[test]
  fn a_run_groups_the_photos_it_just_placed() {
    let fx = Fixture::new("occasions");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    std::fs::copy(&fx.s.join("a.jpg"), &fx.s.join("a-copy.jpg"))
      .unwrap();
    let mut cfg = fx.config();
    // Two shots are not an occasion under the default rule. The fixture is small
    // on purpose, and the threshold is config rather than a magic number.
    cfg.occasions.min_photos = 2;

    kept(&cfg, &fx.db).unwrap();

    let m = Manifest::open(&fx.db).unwrap();
    let list = m
      .occasions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap();
    assert_eq!(
      (list.placed, list.grouped, list.occasions.len()),
      (2, 2, 1),
      "the two placed photos are one occasion; the exact duplicate has no capture \
       time of its own to group by"
    );
    assert_eq!(list.occasions[0].photos, 2);

    // Dragging one out of the library is a run with nothing to *process*, which
    // is the path most likely to forget the refresh: the folders still changed,
    // and the occasion has to notice.
    move_to(&out_path_of(&fx, "b.jpg"), &fx.x);
    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.queued, 0, "nothing to re-encode here");
    let m = Manifest::open(&fx.db).unwrap();
    let list = m
      .occasions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap();
    assert_eq!(
      (list.placed, list.grouped, list.occasions.len()),
      (1, 0, 0),
      "the vetoed photo left its occasion, and one photo is not an occasion"
    );
  }

  /// `[describe].enabled` needs the model that writes, which is not the one that
  /// decides: d1-2B reads a probability off one token and has no generative head to
  /// answer with. Refused at startup, before a single photo is touched, because the
  /// alternative is one failure per keeper at the end of a long run.
  #[test]
  fn describing_without_a_description_model_is_refused_up_front() {
    let fx = Fixture::new("no-describe-model");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config(); // `[describe].url` unset, as it is by default
    cfg.describe.enabled = true;
    // A model to decide with, so this is the caption guard being reached rather
    // than the one above it. Nothing is asked: the refusal happens first.
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let err = run(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[describe].url"), "{err}");
    assert!(
      !fx.db.exists(),
      "refused before the manifest is opened, not after the work"
    );
    // The same config with the key off gets as far as the work: the refusal above is
    // about the key, not about the library. The model behind that url is not
    // listening, so the one photo comes back an error rather than a placement — which
    // is exactly how far a run with captions off gets.
    cfg.describe.enabled = false;
    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 1, "it reached a worker");
  }

  /// `[occasions].name` is the other setting that asks for a model that can write,
  /// so it is refused the same way and for the same money: a run that spends the
  /// afternoon converting and then fails eight times over the labels has cost the
  /// whole run and still not told anybody which key to edit.
  #[test]
  fn naming_without_a_writing_model_is_refused_up_front() {
    let fx = Fixture::new("no-naming-model");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    // A model to decide with, so what is being reached is this guard and not the one
    // above it. Nothing is asked: the refusal happens first.
    cfg.model.url = Some("http://127.0.0.1:1".into());
    cfg.occasions.name = true;
    let err = run(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[occasions].name"), "{err}");
    assert!(err.contains("[describe].url"), "{err}");
    assert!(
      !fx.db.exists(),
      "refused before the manifest is opened, not after the work"
    );

    // Both settings asking and neither satisfied names both: fixing one does not
    // answer the other, and an error that quotes one key sends a person to the
    // wrong section to find the second still unset.
    cfg.describe.enabled = true;
    let err = run(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[describe].enabled"), "{err}");
    assert!(err.contains("[occasions].name"), "{err}");

    // The dry run gets through, because a report writes no rows and so has no
    // occasions to label: the guard's own reason does not reach it.
    let priced = run(&cfg, DRY, &fx.db).unwrap();
    assert_eq!(
      priced.queued, 1,
      "the one photo, priced and not processed"
    );
  }

  /// The seam refuses too. [`run`] is what guards an operator's config, but a caller
  /// that drives `ingest` directly with the key on and no writer would otherwise end
  /// a run that stored no names and printed nothing about it — the exact failure
  /// this pass exists not to be. Both ways through a run are covered, because both
  /// run the after-passes: the one that worked, and the idle one.
  #[test]
  fn a_run_cannot_name_nothing_quietly() {
    let fx = Fixture::new("names-no-writer");
    for i in 0..3 {
      make_jpeg(&fx.s.join(format!("{i}.jpg")), i);
    }
    let mut cfg = fx.config();
    cfg.occasions.min_photos = 2;
    cfg.occasions.name = true;
    let err =
      keep_everything(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[occasions].name"), "{err}");

    // Same config, same key, nothing left to convert — the idle path bails for the
    // same reason rather than printing `nothing to do` over a pass that could not
    // run. (The photos are already in `final/`: this guard is at the end of a run,
    // and the run above did its placement before reaching it. `run` refuses the
    // combination up front, so an operator never sees that order.)
    let err =
      keep_everything(&cfg, OFF, &fx.db).unwrap_err().to_string();
    assert!(err.contains("[occasions].name"), "{err}");

    // The key off, the library finishes: it has three keepers and one occasion, and
    // a run that wants no names is not missing anything.
    cfg.occasions.name = false;
    let summary = keep_everything(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(
      summary.queued, 0,
      "the work was done by the run above"
    );
    assert_eq!(
      Manifest::open(&fx.db)
        .unwrap()
        .occasions(
          &Listing {
            limit: 30,
            ..Default::default()
          },
          0.5
        )
        .unwrap()
        .occasions_total,
      1,
      "three keepers, one occasion, and no name asked for"
    );
  }

  /// The dry run is how you find out what the overnight pass will cost, so it has to
  /// ask nothing of a model that is not there: no queue worked, no request sent, no
  /// row written. Both URLs below point at a port with nothing behind it on purpose —
  /// in a real run that is fatal, and here it must be invisible.
  #[test]
  fn a_dry_run_prices_the_caption_pass_without_running_it() {
    let fx = Fixture::new("describe-dry-run");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    // One keeper with no caption now, so the pass has real work to skip rather
    // than an empty queue to appear to skip.
    cfg.model.url = Some("http://127.0.0.1:1".into());
    cfg.describe.url = Some("http://127.0.0.1:1".into());
    cfg.describe.enabled = true;

    assert_eq!(run(&cfg, DRY, &fx.db).unwrap().queued, 0);
    let m = Manifest::open(&fx.db).unwrap();
    let counts = m.caption_counts().unwrap();
    assert_eq!(
      (counts.keepers, counts.described),
      (1, 0),
      "the keeper was quoted, not captioned"
    );
    drop(m);

    // Not even a missing model is an error when nothing will be run: the guard
    // exists to spare a library one failure per keeper, and a dry run makes
    // none. Pricing a job before a server exists is the point.
    cfg.model.url = None;
    run(&cfg, DRY, &fx.db).unwrap();
  }

  /// The reason `upsert` writes a list of columns instead of replacing the row,
  /// end to end: a keeper that has paid for a caption, then gets re-encoded
  /// because its source file changed. The caption rides through the rewrite. Which
  /// folder the photo belongs in is a different question, and a much cheaper one.
  #[test]
  fn a_re_encoded_keeper_keeps_its_caption() {
    let fx = Fixture::new("caption-survives");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let m = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      m.caption_counts().unwrap().keepers,
      1,
      "the model's yes is what made it a keeper"
    );
    m.set_caption(
      &key(&fx, "a.jpg"),
      "A gradient fades from blue to a deep grey.",
      None,
    )
    .unwrap();
    drop(m);

    // The source changes, so the row is live again.
    make_jpeg(&fx.s.join("a.jpg"), 1);
    let again = kept(&cfg, &fx.db).unwrap();
    assert_eq!(again.queued, 1, "a changed file is reprocessed");
    assert_eq!(again.wrote, 1);

    // Re-encoded into `final/`, the folder the keeper never needed to leave, and the
    // caption is exactly where it was.
    let m = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      m.caption_counts().unwrap().described,
      1,
      "a re-encode does not cost the generation all over again"
    );
    let (hits, _) = m.captions(&["gradient".into()], 10).unwrap();
    assert_eq!(
      hits.len(),
      1,
      "and it is still findable by what it says"
    );
  }

  /// A placed row whose output is still on disk is done; one whose output has
  /// gone missing is not, whatever the manifest remembers. This is the only thing
  /// a run can notice about a `placed` row on its own, which is why it is not a
  /// flag: outputs get moved and deleted by hand, and a cache that cannot see the
  /// disk is not a cache.
  #[test]
  fn a_placed_row_whose_output_is_gone_is_live_again() {
    let mut placed = row(Status::Placed, 1, 1);
    placed.decision = Some("keep".into());
    placed.out_path = Some(
      "/definitely/not/there/20101031-090053_230e1387.jpg".into(),
    );
    assert!(
      needs_processing(Some(&placed), &found(1, 1)),
      "a missing JPEG is restored, and nothing had to be asked for that"
    );
    // With the file present the same row is left alone.
    placed.out_path = None;
    assert!(!needs_processing(Some(&placed), &found(1, 1)));
  }

  /// An exclusion is terminal as a *decision* and live as a *target*, and the two
  /// halves need spelling out separately because nothing reopens the answer while
  /// everything rewrites the file.
  #[test]
  fn an_exclusion_is_re_written_but_never_re_decided() {
    let dir = TempDir::new("excluded");
    let present = dir.0.join("a.jpg");
    std::fs::write(&present, b"a jpeg").unwrap();
    let absent = dir.0.join("not-here.jpg");
    let excluded = |out: &Path| Record {
      src_path: "/x/a.jpg".into(),
      size: 1,
      mtime_ns: 1,
      status: Status::Excluded,
      decision: Some(Decision::Exclude.as_str().into()),
      out_path: Some(out.to_string_lossy().into_owned()),
      ..Default::default()
    };
    assert_eq!(
      cause(Some(&excluded(&present)), &found(1, 1)),
      Cause::Skip,
      "the folder still has the photo, so there is nothing to do"
    );
    assert_eq!(
      cause(Some(&excluded(&absent)), &found(1, 1)),
      Cause::Work,
      "an exclusion with no JPEG is owed one, and owed it without a question asked"
    );
  }

  /// The one routing rule the folders rest on: two folders, and every answer the
  /// model gives has one to go to.
  #[test]
  fn decisions_route_to_two_folders() {
    assert_eq!(place_for(Decision::Keep), Folder::Final);
    assert_eq!(place_for(Decision::Exclude), Folder::Exclude);
  }

  /// A row recorded as `unsupported` is retried once this build can read what
  /// it says it found, and left alone while it cannot.
  #[test]
  fn unsupported_files_are_retried_only_when_this_build_can_read_them(
  ) {
    let unsupported = |format: Option<&str>| Record {
      src_path: "/x/a.heic".into(),
      size: 1,
      mtime_ns: 1,
      status: Status::Unsupported,
      format: format.map(str::to_string),
      ..Default::default()
    };
    assert_eq!(
      needs_processing(
        Some(&unsupported(Some("heic"))),
        &found(1, 1)
      ),
      Format::Heic.supported()
    );
    // The same rule read off the row rather than assumed about the one feature
    // that happened to exist first: a RAW waits on `raw`, not on `heic`.
    assert_eq!(
      needs_processing(Some(&unsupported(Some("raw"))), &found(1, 1)),
      Format::Raw.supported()
    );
    // A row that predates the column being written for this status is owed a
    // try unconditionally, because the try costs nothing it would not spend
    // skipping it (`process_one` refuses before reading the file) and writes
    // the format down — so the row teaches the next run what it is.
    assert!(
      needs_processing(Some(&unsupported(None)), &found(1, 1)),
      "a row that will not say what it was is retried, not retired"
    );
  }

  /// A binary that grew *smaller* must not reach into what a better-equipped one
  /// already placed.
  ///
  /// This is the state a library is really in, not a contrivance: a build with
  /// the decoder placed a photo, and the binary now in front of it was built
  /// without — which the README tells anyone distributing the tool to do. Every
  /// placed row of that format comes back to `process_one`, JPEG still live in the
  /// folder — here because the row's answers predate the questions, which is the
  /// reason an ordinary run revisits a decided photo at all. Refusing there used to
  /// overwrite the decision, the capture time and the hashes (`upsert` replaces
  /// every column an ingest owns) and delete the JPEG with them, because
  /// returning no output is how `try_process` learns the old one is dead.
  ///
  /// The two builds differ in one column only, and it is the column the decoder
  /// is allowed to write: without the feature the placement is untouched, with
  /// it the junk bytes fail and `mark_error` records that while keeping the
  /// file, the hashes and the sentence. Both keep the photo. What no build is
  /// allowed to do is decide a photo is not a photo because this reader cannot
  /// read it.
  #[test]
  fn a_build_that_grew_smaller_leaves_a_placement_alone() {
    let mut sc = Scenario::tagged("smaller-binary");
    sc.unsupported("scan.cr2");
    let cfg = sc.config();
    let src = sc.fx.s.join("scan.cr2");
    let md = std::fs::metadata(&src).unwrap();
    let keeper = sc.fx.f.join("20240714-143022.jpg");
    make_jpeg(&keeper, 7);
    let key = src.to_string_lossy().into_owned();
    Manifest::open(&sc.fx.db)
      .unwrap()
      .upsert(&Record {
        src_path: key.clone(),
        size: md.len() as i64,
        mtime_ns: md
          .modified()
          .unwrap()
          .duration_since(UNIX_EPOCH)
          .unwrap()
          .as_nanos() as i64,
        sha256: Some("a".repeat(64)),
        phash: Some("ffff0000ffff0000".into()),
        format: Some(Format::Raw.to_string()),
        taken_at: Some("20240714-143022".into()),
        status: Status::Placed,
        decision: Some(Decision::Keep.as_str().into()),
        answers: Some(r#"{"portrait":0.9}"#.into()),
        out_path: Some(keeper.to_string_lossy().into_owned()),
        out_bytes: 1234,
        ..Default::default()
      })
      .unwrap();

    sc.run(&cfg, OFF).unwrap();

    assert!(
      keeper.exists(),
      "the keeper's JPEG outlives a binary that \
                              cannot read its source"
    );
    let row = Manifest::open(&sc.fx.db)
      .unwrap()
      .get(&key)
      .unwrap()
      .expect("the row");
    assert_eq!(
      (row.decision.as_deref(), row.phash.as_deref()),
      (Some(Decision::Keep.as_str()), Some("ffff0000ffff0000"),),
      "and so do the judgement and the hashes beside it"
    );
    assert_eq!(
      row.status,
      if Format::Raw.supported() {
        // Bytes no decoder can read, refused *by* the decoder: a real
        // failure, and the one status that is allowed to say so.
        Status::Error
      } else {
        Status::Placed
      },
      "the only column a smaller binary may not write is the one a decoder \
       earns by trying"
    );

    // The same row with its JPEG truncated to zero bytes: a lost write is a hole
    // in the file, not a reason to erase the row that still knows what the photo
    // was. This binary cannot decode the source either, so the row is the only
    // record left and the empty name it claims survives — a later build with the
    // decoder fills that name back from the row.
    std::fs::write(&keeper, b"").unwrap();
    sc.run(&cfg, OFF).unwrap();
    let row = Manifest::open(&sc.fx.db)
      .unwrap()
      .get(&key)
      .unwrap()
      .expect("the row");
    assert_eq!(
      (row.decision.as_deref(), row.phash.as_deref()),
      (Some(Decision::Keep.as_str()), Some("ffff0000ffff0000")),
      "the decision and the hashes outlive a lost write too"
    );
    assert_eq!(
      row.answers.as_deref(),
      Some(r#"{"portrait":0.9}"#),
      "and so does the model's own answer"
    );
    assert!(
      keeper.exists(),
      "and the empty name the row claims is kept, not deleted"
    );
  }

  /// A photo under the size floor is out without anyone being asked: no
  /// probabilities, the size recorded in `error`, and the JPEG in `exclude/`.
  /// The JPEG matters — it is what a human looks at before emptying the
  /// folder, and emptying it is what confirms the call.
  #[test]
  fn a_photo_under_the_size_floor_is_excluded_without_the_model() {
    let fx = Fixture::new("small");
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 0, 40);
    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    // A dead server: reaching the model for this photo would be an error, so
    // a clean exclusion proves the floor ran first.
    cfg.model.url = Some("http://127.0.0.1:1".into());

    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.too_small, 1);
    assert_eq!(summary.errors, 0, "the floor ran before the model");

    let r = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "tiny.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(r.status, Status::Excluded);
    assert_eq!(r.decision, None, "a rule is not a decision");
    assert_eq!(r.error.as_deref(), Some("too small: 40x40"));
    // No perceptual hash, or the next run's index would turn away the
    // full-size copy of the same shot as a duplicate.
    assert_eq!(r.phash, None);
    let out = PathBuf::from(r.out_path.expect("an output path"));
    assert_eq!(out.parent(), Some(fx.x.as_path()));
    assert!(out.exists());

    // Terminal: a second run does not reconsider it.
    let again = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(again.queued, 0);
    assert_eq!(std::fs::read_dir(&fx.x).unwrap().count(), 1);
  }

  /// The same shot at full size must not be written off as a duplicate of the
  /// thumbnail that was excluded first.
  #[test]
  fn an_excluded_thumbnail_does_not_claim_the_copy_at_full_size() {
    let fx = Fixture::new("tiny-then-big");
    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 0, 40);
    assert_eq!(kept(&cfg, &fx.db).unwrap().too_small, 1);

    make_jpeg_sized(&fx.s.join("big.jpg"), 0, 96);
    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.dup_near, 0, "the thumbnail is not a keeper");
    assert_eq!(summary.wrote, 1);
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
  }

  /// Low-frequency gradients: each mode projects the frame onto one direction, so
  /// distinct modes are distinct photos — and
  /// `fixture_photos_name_themselves_without_tripping_dedup` is the promise the
  /// whole fake-judge apparatus rests on, checked rather than assumed. One entry
  /// per photo a scenario can hold; `copy` spends none, so the count is of
  /// *different* photos, not of files. This list is the binding limit — the green
  /// channel has room for one more — and the panic in `fixture_jpeg` is what says
  /// so when a scenario grows past it.
  const PATTERNS: [(i32, i32); 10] = [
    (1, 0),
    (0, 1),
    (1, 1),
    (1, -1),
    (2, 1),
    (1, 2),
    (3, 1),
    (1, 3),
    (2, -1),
    (3, -2),
  ];

  /// The channel a fixture photo uses to say which photo it is, and the gap
  /// between one number and the next: green rides `GREEN_BASE + GREEN_STEP *
  /// mode`, and nothing else about the frame carries it. Twenty apart, starting
  /// below a JPEG's floor noise, is what leaves [`mode_of`] half a step of slack
  /// to read it back with — which is why the writer and the reader share these
  /// two numbers instead of each holding its own copy of the encoding.
  const GREEN_BASE: i32 = 40;
  const GREEN_STEP: i32 = 20;

  /// A JPEG identifying itself by `mode`, `side` pixels on a side.
  ///
  /// It says which photo it is twice over: in the *shape* of the pixels, which is
  /// what dedup reads, and in a constant offset on the green channel, which is
  /// what a fake judge reads.
  ///
  /// The offset being constant is what makes stamping the number free. `phash`
  /// drops the DCT's DC term, so shifting every pixel's luma by the same amount
  /// changes no photo's hash and no distance between two photos — the fixture's
  /// self-identification is invisible to the one thing about a photo the scenarios
  /// below are not testing.
  ///
  /// And a fake judge needs *some* channel: provenance comes off before a photo
  /// reaches a model, so the picture is the only way a fixture can say which photo
  /// this is. Reading it back is `mode_of`.
  fn make_jpeg(path: &Path, mode: u8) {
    make_jpeg_sized(path, mode, 96);
  }

  fn make_jpeg_sized(path: &Path, mode: u8, side: u32) {
    std::fs::write(path, fixture_jpeg(mode, side)).unwrap();
  }

  /// The bytes `make_jpeg_sized` writes, for the tests that want to assert on a
  /// fixture photo without a library around it.
  fn fixture_jpeg(mode: u8, side: u32) -> Vec<u8> {
    // Indexed, not taken modulo: two photos quietly sharing a pattern would make
    // one a duplicate of the other, and every placement in a scenario would then
    // be decided by a photo that was never asked about.
    let Some(&(a, b)) = PATTERNS.get(usize::from(mode)) else {
      panic!(
        "a scenario holds {} distinct photos and this one wanted {} — add a \
         direction to PATTERNS (green has room for \
         {} of them, so a wider encoding is the other way out) and keep \
         fixture_photos_name_themselves_without_tripping_dedup green",
        PATTERNS.len(),
        usize::from(mode) + 1,
        (255 - GREEN_BASE) / GREEN_STEP + 1,
      )
    };
    let green = GREEN_BASE + GREEN_STEP * i32::from(mode);
    // Normalised over the direction's own range, so a diagonal fills the frame as
    // fully as a horizontal one and the modes differ in shape, not in contrast.
    let (w, h) = (side as i32, side as i32);
    let (lo, hi) =
      (a.min(0) * w + b.min(0) * h, a.max(0) * w + b.max(0) * h);
    let img = RgbImage::from_fn(side, side, |x, y| {
      let v = (a * x as i32 + b * y as i32 - lo) * 255 / (hi - lo);
      image::Rgb([v as u8, green as u8, 200])
    });
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 92);
    enc.encode_image(&img).unwrap();
    buf
  }

  /// The `mode` a fixture photo was written with, read off the bytes a fake model
  /// is actually handed — the resized, re-encoded JPEG, not the file on the source
  /// drive. The other half of `make_jpeg_sized`, and the inverse of the green
  /// channel's encoding rather than a second guess at it.
  ///
  /// The mean of a thousand pixels is why a lossy round trip costs the reading
  /// nothing: one pixel's green is a rough guess at the number and a whole frame's
  /// is an exact one.
  fn mode_of(jpeg: &[u8]) -> u8 {
    let img = image::load_from_memory(jpeg)
      .expect("a model is handed a JPEG")
      .to_rgb8();
    let n = u32::from(img.width()) * u32::from(img.height());
    let mean =
      (img.pixels().map(|p| u32::from(p[1])).sum::<u32>() / n) as i32;
    // The nearest step, not the floor of it: a mean that came back a little low
    // still means the photo it was read off.
    ((mean - GREEN_BASE + GREEN_STEP / 2) / GREEN_STEP).max(0) as u8
  }

  /// What the fake judge says about one photo.
  #[derive(Clone, Copy)]
  enum Verdict {
    /// The questions named, and no others asked. Enough to place a photo:
    /// `classify` reads the excluded questions and the ones with no number.
    Say(&'static [(&'static str, f64)]),
    /// No answer at all — a 500, a stalled box, a body that will not parse. What
    /// happens to the photo then is the most expensive question in the tool:
    /// "duplicate" is terminal, so a failure that keeps its claim on the dedup
    /// index loses a whole burst for good.
    Dead,
  }

  /// A keeper: nothing the default exclusion list objects to.
  const KEEP: &[(&str, f64)] = &[("portrait", 0.9)];
  /// Inside the default band, so a human has to look.
  const UNSURE: &[(&str, f64)] = &[("blur", 0.5)];
  /// Past the band, and on the default list, so the photo is out.
  const BLUR: &[(&str, f64)] = &[("blur", 0.95)];
  const RECEIPT: &[(&str, f64)] = &[("document", 0.99)];
  /// Asked, and no probability came back. Not an unsure answer about this photo —
  /// a read that failed, which is why it asks a human whatever the band says.
  const NO_NUMBER: &[(&str, f64)] = &[("blur", f64::NAN)];

  /// A library and the decision model that judges it, so a scenario reads as a
  /// list of photos and the verdicts they get.
  ///
  /// Both halves are keyed by filename, which is the only spelling a scenario
  /// should have to use: `blur.jpg` is the one the model calls a blur. The judge
  /// recovers which photo it is being shown from the photo's own pixels
  /// (`make_jpeg_sized`), because a source path is the one thing a model never
  /// sees — and this tool is not about to leak one to make a test easier.
  struct Scenario {
    fx: Fixture,
    photos: Mutex<HashMap<String, (u8, Verdict)>>,
    /// How many photos reached the model. Some claims are about a count rather
    /// than a folder, and a floor that quietly asked anyway looks exactly like a
    /// floor that worked.
    asked: AtomicUsize,
    /// The next mode to hand out, so two photos are never the same photo.
    next: u8,
  }

  impl Scenario {
    fn new() -> Self {
      Self::tagged("decide")
    }

    /// The same library under the tag its scenario is named for. The tag is only
    /// ever the temp folder's name, but a suite this size fails in a directory a
    /// reader has to recognise.
    fn tagged(tag: &str) -> Self {
      Self {
        fx: Fixture::new(tag),
        photos: Mutex::new(HashMap::new()),
        asked: AtomicUsize::new(0),
        next: 0,
      }
    }

    /// One source photo, answered with `verdict` whenever the model is asked.
    fn photo(&mut self, name: &str, verdict: Verdict) -> &mut Self {
      self.sized(name, 96, verdict)
    }

    /// One source photo `side` pixels on a side. The size floor is judged on the
    /// original, so this is how a thumbnail gets into a scenario.
    fn sized(
      &mut self,
      name: &str,
      side: u32,
      verdict: Verdict,
    ) -> &mut Self {
      let mode = self.next;
      self.next += 1;
      make_jpeg_sized(&self.fx.s.join(name), mode, side);
      self
        .photos
        .lock()
        .unwrap()
        .insert(name.into(), (mode, verdict));
      self
    }

    /// A byte-identical copy of a photo already in the library, answered the same
    /// way. Exact duplicates are where a claim on the dedup index matters most.
    fn copy(&mut self, name: &str, of: &str) -> &mut Self {
      let (mode, verdict) =
        *self.photos.lock().unwrap().get(of).unwrap();
      std::fs::copy(self.fx.s.join(of), self.fx.s.join(name))
        .unwrap();
      self
        .photos
        .lock()
        .unwrap()
        .insert(name.into(), (mode, verdict));
      self
    }

    /// The same photo, written out a second time: a different file, the same
    /// pixels, so the content hash tells the two apart and the perceptual one
    /// cannot. That is `dup_near`, and this fixture is a `dup=0` — the edge of it.
    ///
    /// Deliberately *not* entered in the verdict table: a duplicate is never asked
    /// about, so if dedup ever failed to catch this the judge would answer for the
    /// photo it was copied from and `dup_near` would fall to zero saying so.
    ///
    /// `d=0` is worth having precisely because it is zero. A near-duplicate's whole
    /// record is one `d=` field on the keeper, and a reader that tested it as
    /// `dist != 0` instead of `dist.is_some()` would file this photo as an exact
    /// duplicate on the way back out of a JPEG that had to be re-read anyway.
    ///
    /// Same pixels, not a nudged picture, for a reason measured rather than guessed:
    /// a 96px gradient puts all its energy in one or two DCT coefficients and leaves
    /// the other sixty-two to be settled by the encoder's rounding, so *any* change to
    /// the frame — re-quantising it at another quality, shifting it, brightening it —
    /// moves the hash 10 to 18 bits, further than two unrelated fixture photos are
    /// required to be. Adding a subject to fix that makes two of the ten modes hash
    /// alike. On this generator the only stable near-duplicate is one that differs at
    /// the file level, which is a real thing that happens to real photos: the same
    /// frame exported twice, or padded by a transfer that was not told to be quiet.
    fn same_photo(&mut self, name: &str, of: &str) -> &mut Self {
      let bytes = std::fs::read(self.fx.s.join(of)).unwrap();
      let mut again = bytes.clone();
      // A well-formed JPEG comment, past the end-of-image marker where every decoder
      // stops reading: the file has to differ for the content hash's sake, and the
      // pixels must not, and this is the only place either is guaranteed. The length
      // counts itself, so `00 06` carries the four bytes after it.
      again.extend_from_slice(b"\xff\xfe\x00\x06edit");
      let (one, two) = (
        image::load_from_memory(&bytes)
          .expect("a fixture photo")
          .to_rgb8(),
        image::load_from_memory(&again)
          .expect("a second file holding a fixture photo")
          .to_rgb8(),
      );
      assert_ne!(
        again, bytes,
        "{name} is byte-identical to {of}, so rule 1 would file it as an \
         exact duplicate and this scenario would silently not be testing dedup"
      );
      assert_eq!(
        phash::phash(&one),
        phash::phash(&two),
        "{name} no longer decodes to {of}, so it is a near-duplicate of \
         nothing and the fixture above is what changed"
      );
      std::fs::write(self.fx.s.join(name), again).unwrap();
      self
    }

    /// A source this build has no decoder for: a RAW in a build without the
    /// feature, which is the default build.
    ///
    /// It is a *photo* as far as the walk is concerned — which is what naming so
    /// many RAW extensions in `decode::format_for_ext` is for — and it costs a run
    /// one row and nothing else: no read, no hash, no encode, no model call, no
    /// stop. Compile `raw` in and the same bytes reach the decoder and fail there,
    /// so the box reads the feature rather than assuming which of the two happens.
    fn unsupported(&mut self, name: &str) -> &mut Self {
      std::fs::write(
        self.fx.s.join(name),
        b"a RAW file wearing an extension",
      )
      .unwrap();
      self
    }

    /// Change what the model says about a photo already in the library, without
    /// touching the file: the way to make a re-ask mean something in a test is to
    /// move the answer, not the photo.
    fn say(
      &mut self,
      name: &str,
      answers: &'static [(&'static str, f64)],
    ) {
      let mut photos = self.photos.lock().unwrap();
      let (_, verdict) = photos.get_mut(name).expect("a known photo");
      *verdict = Verdict::Say(answers);
    }

    /// The model stops answering one photo that is already in the library: an
    /// endpoint that goes away between two runs, rather than one that never worked.
    fn die(&mut self, name: &str) -> &mut Self {
      let mut photos = self.photos.lock().unwrap();
      photos.get_mut(name).expect("a known photo").1 = Verdict::Dead;
      drop(photos);
      self
    }

    /// The config this library is configured for: two folders, one worker, and
    /// no size floor unless a test puts one back.
    fn config(&self) -> Config {
      self.fx.config()
    }

    /// A run over this library, with this scenario's judge and no description
    /// model — the ordinary case, and the one the plan says has never been
    /// executed: a decision made by a model, in a test.
    fn run(&self, cfg: &Config, opts: Options) -> Result<Summary> {
      self.judged(cfg, opts, None)
    }

    /// The same run with a description model in the room too: the caller turns
    /// `[describe].enabled` on and passes whatever the scenario wants said about
    /// whatever the pass asks.
    fn judged(
      &self,
      cfg: &Config,
      opts: Options,
      writer: Option<&dyn Writer>,
    ) -> Result<Summary> {
      // `run` validates and `ingest` trusts, which is the right split for
      // production and the wrong one for a scenario: an `exclude_categories`
      // typo matches no question, so nothing is excluded and a test blames the
      // classifier. The seam's premise is that these criteria are the ones the
      // fixture's verdicts mean, so check that here.
      cfg.validate()?;
      let judge = FakeJudge(|jpeg: &[u8]| {
        let mode = mode_of(jpeg);
        let answering = self.asked.fetch_add(1, Ordering::Relaxed);
        let verdict = self
          .photos
          .lock()
          .unwrap()
          .values()
          .find(|(m, _)| *m == mode)
          .map(|(_, v)| *v);
        match verdict {
          Some(Verdict::Say(answers)) => {
            Ok(Answers::complete(answers))
          }
          Some(Verdict::Dead) => {
            Err(anyhow!("the model refused this photo"))
          }
          None => Err(anyhow!(
            "asked about mode {mode} (photo {answering}), which is no photo \
             in this scenario"
          )),
        }
      });
      ingest(cfg, opts, &self.fx.db, Some(&judge), writer)
    }

    /// How many photos reached the model, across every run of this scenario.
    fn asked(&self) -> usize {
      self.asked.load(Ordering::Relaxed)
    }

    /// The `mode` one of this scenario's photos carries — the only identity a fake
    /// model can see.
    ///
    /// Provenance comes off before a photo reaches a model, so the pixels are the
    /// sole way a fixture can say which photo this is, and a caption that cannot name
    /// its own photo proves nothing about which file it landed in.
    ///
    /// A number rather than a name, because a name is not available: a copy and the
    /// photo it was copied from *are* the same photo, and a writer handed either file
    /// could no more tell them apart than a real model could.
    fn mode(&self, name: &str) -> u8 {
      self
        .photos
        .lock()
        .unwrap()
        .get(name)
        .unwrap_or_else(|| panic!("no photo {name} in this scenario"))
        .0
    }

    /// The manifest's row for one photo, as written.
    fn row(&self, name: &str) -> Record {
      let key = self.fx.s.join(name).to_string_lossy().into_owned();
      Manifest::open(&self.fx.db)
        .unwrap()
        .get(&key)
        .unwrap()
        .unwrap_or_else(|| panic!("no row for {name}"))
    }

    /// Which folder a photo's JPEG ended up in — the whole question this tool
    /// answers — or `none` when it wrote no file at all.
    fn landed_in(&self, name: &str) -> &'static str {
      let Some(out) = self.row(name).out_path else {
        return "none";
      };
      let parent = Path::new(&out).parent().unwrap();
      for (dir, folder) in
        [(&self.fx.f, "final"), (&self.fx.x, "exclude")]
      {
        if parent == dir.as_path() {
          return folder;
        }
      }
      panic!("{} is in neither of the two folders", out);
    }
  }

  /// Whether the manifest holds any row for a photo.
  ///
  /// A question the stopped run raises: "left alone" has to mean *not even recorded
  /// as seen*, or a run that stopped early has been writing claims about photos it
  /// never opened. `Scenario::row` panics on a missing row, which is right for every
  /// other test and wrong for this one.
  fn has_row(sc: &Scenario, name: &str) -> bool {
    let key = sc.fx.s.join(name).to_string_lossy().into_owned();
    Manifest::open(&sc.fx.db)
      .unwrap()
      .get(&key)
      .unwrap()
      .is_some()
  }

  /// What a folder holds, sorted: what an operator sees when they open it.
  fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
      .unwrap()
      .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
      .collect();
    names.sort();
    names
  }

  /// The promise the fake judge is built on, in both directions: a photo's pixels
  /// still say which photo they are after the resize and the re-encode a model is
  /// handed, and no two fixture modes are the same photo to dedup.
  ///
  /// The second half is the one worth keeping. If two modes hashed alike, a
  /// scenario's `dup_near` counter would be a fixture artefact and every placement
  /// below would be decided by a photo that was never asked about.
  #[test]
  fn fixture_photos_name_themselves_without_tripping_dedup() {
    let mut hashes: Vec<(u8, u64)> = Vec::new();
    for mode in 0..PATTERNS.len() as u8 {
      let jpeg = fixture_jpeg(mode, 96);
      assert_eq!(
        mode_of(&jpeg),
        mode,
        "a fixture photo has to tell a fake model which photo it is"
      );
      // The judge is handed the resized JPEG, not the 96px original.
      let resized = fixture_jpeg(mode, 32);
      assert_eq!(
        mode_of(&resized),
        mode,
        "and still at the size it sees"
      );
      let img = image::load_from_memory(&jpeg).unwrap().to_rgb8();
      hashes.push((mode, phash::phash(&img)));
    }
    for (a, ah) in &hashes {
      for (b, bh) in &hashes {
        if a < b {
          assert!(
            phash::hamming(*ah, *bh) > 6,
            "modes {a} and {b} are closer than the default near threshold, so a \
             scenario with both would file one as a duplicate of the other"
          );
        }
      }
    }
  }

  /// The claim this tool is built on, executed at last: sixteen probabilities go
  /// in and a folder comes out. A keeper and three exclusions — two of them clear
  /// objections, one a wobble — in one run, judged by one model. There is no
  /// third pile for the wobble: an unsure answer is an answer, and the folder it
  /// goes to says so.
  #[test]
  fn an_answer_is_what_puts_a_photo_in_a_folder() {
    let mut sc = Scenario::new();
    sc.photo("portrait.jpg", Verdict::Say(KEEP));
    sc.photo("wobbly.jpg", Verdict::Say(UNSURE));
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    sc.photo("receipt.jpg", Verdict::Say(RECEIPT));
    let cfg = sc.config();

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      (summary.wrote, summary.keepers, summary.exclusions),
      (4, 1, 3)
    );
    assert_eq!(
      sc.asked(),
      4,
      "every photo that reached a folder was asked"
    );
    assert_eq!(sc.landed_in("portrait.jpg"), "final");
    assert_eq!(sc.landed_in("wobbly.jpg"), "exclude");
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    assert_eq!(sc.landed_in("receipt.jpg"), "exclude");
    // One file per photo, in the pile the folders are for: the folders are what a
    // human reads, so a stray file is as wrong as a missing one.
    assert_eq!(listing(&sc.fx.f).len(), 1);
    assert_eq!(listing(&sc.fx.x).len(), 3);

    // And the row agrees with the folder. An exclusion is terminal the moment it is
    // written, so it is a status of its own and not merely `placed` with a decision
    // on it. The probabilities behind that word are the rest of the record: nothing
    // beside the row, or beside the file, explains an exclusion in prose any more.
    let row = sc.row("blur.jpg");
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("exclude"));
    assert!(
      row.answers.as_deref().is_some_and(|a| a.contains("blur")),
      "the question behind the word is stored with it: {:?}",
      row.answers
    );
  }

  /// `exclude_categories = []` is a setting and not a typo for "throw everything
  /// out": nothing leaves on the strength of what a photo *is*. The size floor is
  /// not a decision, so it is not on the list either, and it still applies.
  #[test]
  fn an_empty_exclusion_list_throws_nothing_out_on_content() {
    let mut sc = Scenario::new();
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    sc.sized("thumb.jpg", 40, Verdict::Say(KEEP));
    let mut cfg = sc.config();
    cfg.model.exclude_categories = vec![];
    cfg.output.min_long_side = 64;

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      (summary.exclusions, summary.too_small, summary.wrote),
      (0, 1, 2),
      "`exclude` counts the model's decisions and nothing excluded this; the one \
       photo out of the library is the thumbnail, and it is counted as the rule \
       that threw it out"
    );
    assert_eq!(
      sc.landed_in("blur.jpg"),
      "final",
      "a blur nobody objected to is a photo"
    );
    assert_eq!(sc.landed_in("thumb.jpg"), "exclude");
    let row = sc.row("blur.jpg");
    assert_eq!(row.status, Status::Placed);
    assert_eq!(row.decision.as_deref(), Some("keep"));
    // The thumbnail was excluded by a rule, and says so in the rule's own words
    // rather than as a decision the model made.
    let thumb = sc.row("thumb.jpg");
    assert_eq!(thumb.status, Status::Excluded);
    assert_eq!(thumb.decision, None, "a rule is not a decision");
    assert_eq!(thumb.error.as_deref(), Some("too small: 40x40"));
  }

  /// A question the model failed to answer is not a low score. Both are answers
  /// about the read rather than the photo, and the manifest keeps the *absence* as
  /// a `null`, because an exclusion nobody can explain is an exclusion nobody can
  /// safely leave out.
  #[test]
  fn a_question_answered_with_no_probability_is_not_a_low_score() {
    let mut sc = Scenario::new();
    sc.photo("unreadable.jpg", Verdict::Say(NO_NUMBER));
    sc.photo("sharp.jpg", Verdict::Say(&[("blur", 0.05)]));
    let cfg = sc.config();

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      (summary.keepers, summary.exclusions),
      (1, 1),
      "no number is not a confident no"
    );
    assert_eq!(sc.landed_in("unreadable.jpg"), "exclude");
    assert_eq!(sc.landed_in("sharp.jpg"), "final");

    let failed = sc.row("unreadable.jpg").answers.expect("asked");
    assert!(
      failed.contains("\"blur\":null"),
      "the row keeps the absence instead of dropping the question: {failed}"
    );
    assert!(
      !sc.row("sharp.jpg").answers.unwrap().contains("null"),
      "a low score is a number like any other, and reads back as one"
    );
  }

  /// The folders outrank the model, and the record says who spoke. A person
  /// drags a photo out of `exclude/` and into `final/`: an ordinary run reads the
  /// folder, and leaves the model's probabilities where they are — which is the
  /// only way a later reader can tell an overrule from an agreement.
  #[test]
  fn a_hand_move_outlasts_the_model_that_put_it_in_a_folder() {
    let mut sc = Scenario::new();
    sc.photo("may.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(sc.landed_in("may.jpg"), "exclude");

    // What a person does with a file manager, and the run that reads it.
    let out = PathBuf::from(sc.row("may.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.f);
    sc.run(&cfg, OFF).unwrap();

    let kept = sc.row("may.jpg");
    assert_eq!(sc.landed_in("may.jpg"), "final");
    assert_eq!(kept.decision.as_deref(), Some("keep"));
    let answers = kept.answers.expect("the model was asked");
    assert!(
      answers.contains("\"blur\":0.95"),
      "the model's word survives the overrule, so the two can be shown \
       apart: {answers}"
    );
    // Nothing was re-encoded to settle it either: the file the run moved is the
    // file the row points at, which is the whole reason accepting a pile is free.
    assert_eq!(
      sc.run(&cfg, OFF).unwrap().queued,
      0,
      "an accepted photo is finished work, not a row waiting to be re-made"
    );
  }

  /// Two photos, one answer, one config change — and the folders they end up in are
  /// different, which is the whole of the guard.
  ///
  /// `blur.jpg` is where the model put it and the criteria loosened, so it comes in.
  /// `may.jpg` carries the *same probabilities* and is standing in `final/` because a
  /// person dragged it there, and it stays. Nothing is asked of a model about either:
  /// the answers are on the rows, and the only question left is who put the file where
  /// it is — which is what comparing the folder against the **recorded** criteria
  /// answers, and the reason this replaced a flag that could only warn.
  #[test]
  fn loosening_the_criteria_lets_the_model_in_and_the_hand_alone() {
    let mut sc = Scenario::new();
    sc.photo("may.jpg", Verdict::Say(BLUR));
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    for name in ["may.jpg", "blur.jpg"] {
      assert_eq!(sc.landed_in(name), "exclude", "{name} as asked");
    }

    // One of them rescued, and settled by an ordinary run.
    let out = PathBuf::from(sc.row("may.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.f);
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(sc.landed_in("may.jpg"), "final");
    let asked = sc.asked();

    // Nothing objected to any more.
    let mut loose = sc.config();
    loose.model.review_lo = 0.99;
    sc.run(&loose, OFF).unwrap();

    assert_eq!(
      sc.landed_in("blur.jpg"),
      "final",
      "the model's own exclusion comes back in on the arithmetic alone"
    );
    assert_eq!(
      sc.landed_in("may.jpg"),
      "final",
      "and the rescue is not moved, because the folder already says what the new \
       criteria say — the pass had to tell the two apart, not just leave both"
    );
    assert_eq!(sc.asked(), asked, "and neither cost a model call");

    // The other direction, and the honest limit of the rule. Tightening past both
    // photos moves both out — including the rescue. The loosening run had already put
    // that folder and the recorded criteria in agreement, so nothing was left marking
    // the row as a hand's: the disagreement the guard protects had been settled by the
    // policy, which is exactly what the operator asked for. A hand is a move, not a
    // pin.
    let mut strict = sc.config();
    strict.model.review_lo = 0.1;
    sc.run(&strict, OFF).unwrap();
    for name in ["may.jpg", "blur.jpg"] {
      assert_eq!(
        sc.landed_in(name),
        "exclude",
        "{name} under the tighter floor: the arithmetic says out, and by now \
         nothing marks it as a hand's"
      );
    }

    // The same drag, made again. Now the folder is what disagrees with the recorded
    // criteria, so the guard holds with no memory of the first rescue at all — which
    // is the claim worth making: it is the folders that carry a person's word, and not
    // a flag or a counter that happens to be set.
    let out = PathBuf::from(sc.row("may.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.f);
    sc.run(&strict, OFF).unwrap();
    assert_eq!(
      sc.landed_in("may.jpg"),
      "final",
      "a rescue over criteria that still object outlasts the run after it"
    );
    assert_eq!(
      sc.landed_in("blur.jpg"),
      "exclude",
      "and the photo nobody argued with still goes where its numbers say"
    );
    assert_eq!(
      sc.asked(),
      asked,
      "none of the four runs above reached a model"
    );
  }

  /// A question the library was never asked is the one thing that still sends a
  /// placed photo back to the model, and it costs one question rather than a
  /// library-wide re-ask.
  #[test]
  fn a_question_nobody_was_asked_about_goes_back_to_the_model() {
    let mut sc = Scenario::new();
    sc.photo("keeper.jpg", Verdict::Say(KEEP));
    sc.photo("other.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(sc.asked(), 2);
    assert_eq!(
      sc.run(&cfg, OFF).unwrap().queued,
      0,
      "answers that cover the questions settle every row"
    );

    // A build that asks one more question: the rows written before it do not cover
    // it. Simulated by rewriting one row's answers in the shape an older set left —
    // the keeper only, so the count below says which row was revisited.
    let m = Manifest::open(&sc.fx.db).unwrap();
    let mut stale = sc.row("keeper.jpg");
    stale.answers = Some("{\"portrait\":0.9}".into());
    m.upsert(&stale).unwrap();
    drop(m);

    sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      sc.asked() - 2,
      1,
      "the row with the gap, and only it: `other.jpg` is terminal and stays that way"
    );
    assert!(
      Answers::from_json(sc.row("keeper.jpg").answers.as_deref().unwrap())
        .expect("readable")
        .covers_current(),
      "and the answer it wrote covers the questions, so no run asks again"
    );
  }

  /// The size floor runs before the model, and a count is the only way to know it:
  /// a floor that quietly asked anyway looks, from the folders, exactly like a
  /// floor that worked.
  #[test]
  fn a_photo_under_the_size_floor_never_reaches_the_judge() {
    let mut sc = Scenario::new();
    sc.sized("thumb.jpg", 40, Verdict::Say(KEEP));
    sc.photo("real.jpg", Verdict::Say(KEEP));
    let mut cfg = sc.config();
    cfg.output.min_long_side = 64;

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!((summary.too_small, summary.keepers), (1, 1));
    assert_eq!(
      sc.asked(),
      1,
      "the thumbnail is excluded before a request is built for it"
    );
  }

  /// A judge that cannot answer must give back its claim on the dedup index:
  /// "duplicate" is terminal, so a failure that keeps it files the rest of a burst
  /// as duplicates of a photo that was never placed. Two byte-identical files and
  /// a model that refuses both is the only way to watch the claim be given back.
  #[test]
  fn a_judge_that_fails_gives_back_its_claim_on_the_index() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Dead);
    sc.copy("b.jpg", "a.jpg");
    let cfg = sc.config();

    let summary = sc.run(&cfg, OFF).unwrap();
    assert_eq!(summary.errors, 2, "both were asked and both failed");
    assert_eq!(
      summary.dup_exact, 0,
      "the second was not filed as a duplicate of a photo that was never placed"
    );
    assert_eq!(summary.wrote, 0);
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.x).len()),
      (0, 0),
      "a failure writes nothing anywhere, which is what makes it retryable"
    );
    for name in ["a.jpg", "b.jpg"] {
      let row = sc.row(name);
      assert_eq!(row.status, Status::Error);
      assert!(
        row.out_path.is_none(),
        "{name} has no half-written claim on a folder to leave behind"
      );
    }
    assert_eq!(
      sc.asked(),
      2,
      "and neither was skipped as a duplicate"
    );
  }

  /// Retrying one of those is what the error row is for, and it needs no saying: the
  /// next run asks again and the photo gets placed for real. Nothing had to be
  /// cleaned up first, because the failed run left nothing to clean up.
  #[test]
  fn a_judge_that_starts_answering_finishes_the_job() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Dead);
    let cfg = sc.config();
    assert_eq!(sc.run(&cfg, OFF).unwrap().errors, 1);

    sc.say("a.jpg", KEEP);
    let retried = sc.run(&cfg, OFF).unwrap();
    assert_eq!(retried.wrote, 1);
    assert_eq!(sc.landed_in("a.jpg"), "final");
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.x).len()),
      (1, 0),
      "the one photo, in the one folder, with nothing left over"
    );
  }

  /// A model that answers nothing is not a library full of failures; it is an
  /// endpoint that is not there, and the run should find that out in eight photos
  /// rather than thirty thousand.
  ///
  /// What the stop is for is the queue it never walks. One photo costs three
  /// attempts and the sleeps between them, and since a failed row is now retried on
  /// every run, an unattended ingest against a wrong `[model].url` is days of
  /// requests producing nothing — and the same days again tomorrow.
  #[test]
  fn a_model_that_never_answers_stops_after_eight_photos() {
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Dead);
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      run.errors,
      describe::ABORT_AFTER,
      "eight photos asked, then the run stopped rather than working through the \
       library"
    );
    assert_eq!(
      run.stopped,
      Some(2),
      "and the two it never started are reported as still owed"
    );
    assert_eq!(
      sc.asked(),
      describe::ABORT_AFTER,
      "the number on the rows is the number of requests: it asked about nothing \
       it did not record"
    );
    // Left alone means left alone: not failed, not seen, not a row at all. The
    // next run against a live server starts them from nothing, which is the whole
    // reason stopping early is free rather than a run that has to be finished off.
    for name in ["p01.jpg", "p02.jpg"] {
      assert!(
        !has_row(&sc, name),
        "{name} was never opened, so it has no row claiming it failed"
      );
    }
    for name in ["p03.jpg", "p10.jpg"] {
      assert_eq!(
        sc.row(name).status,
        Status::Error,
        "{name} was asked"
      );
    }
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.x).len()),
      (0, 0),
      "and a stopped run leaves no files behind, so there is nothing to tidy \
       before the next one"
    );
  }

  /// A streak that arrives with the queue already drained is not a stop.
  ///
  /// Eight photos, every one refused: the streak is real, the endpoint is certainly
  /// down, and the failures are worth the `errors` they print — but no photo was
  /// left unstarted, so the sentence explaining how many are still owed and the two
  /// passes skipped because of it would both describe a hole this run did not make.
  /// One worker keeps the count exact, which is what makes this a hard assertion
  /// rather than the arithmetic the four-worker case has to settle for.
  #[test]
  fn a_streak_that_ends_the_queue_is_not_a_stop() {
    let mut sc = Scenario::new();
    for n in 1..=describe::ABORT_AFTER {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Dead);
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      run.errors,
      describe::ABORT_AFTER,
      "every photo was asked about, and refused"
    );
    assert_eq!(
      sc.asked(),
      describe::ABORT_AFTER,
      "the whole queue, because there was nothing else in it"
    );
    assert_eq!(
      run.stopped, None,
      "and nothing waits for the next run, so nothing says it does"
    );
  }

  /// A share that goes away mid-run is one fact about the mount, not one error per
  /// photo left on the queue.
  ///
  /// The read is the first thing `process_one` touches; after it fails the model is
  /// never asked and no file is written. Without a breaker the run would walk the
  /// rest of the queue marking every row `error` and printing a line for each, which
  /// buys nothing — the share is still gone — and leaves an error row per photo to
  /// be retried tomorrow. This is the same rule as the model's: eight in a row stops
  /// the queue, the rest are never opened, and the next run resumes from nothing.
  #[test]
  #[cfg(unix)]
  fn a_share_that_stops_reading_stops_the_run_after_eight_photos() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Say(KEEP));
    }
    for n in 1..=10 {
      let path = sc.fx.s.join(format!("p{n:02}.jpg"));
      std::fs::set_permissions(&path, Permissions::from_mode(0o000))
        .unwrap();
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();
    // Put the modes back before the asserts, so a failed one cannot leave an
    // unreadable tree for `TempDir` to trip over.
    for n in 1..=10 {
      let path = sc.fx.s.join(format!("p{n:02}.jpg"));
      std::fs::set_permissions(&path, Permissions::from_mode(0o600))
        .unwrap();
    }

    assert_eq!(
      run.errors, SOURCE_ABORT_AFTER,
      "eight unreadable sources in a row is the stop"
    );
    assert_eq!(
      run.stopped,
      Some(2),
      "and the two it never started are reported as still owed"
    );
    assert!(
      run.stop_by_source,
      "the line has to name the mounts, not the model"
    );
    assert_eq!(
      sc.asked(),
      0,
      "no unreadable photo reached the model"
    );
    assert_eq!(
      (listing(&sc.fx.f).len(), listing(&sc.fx.x).len()),
      (0, 0),
      "and a read that failed wrote nothing"
    );
    // The queue is the walk's sorted list taken from the back: p10 … p03 were
    // tried, p02 and p01 were never started.
    for name in ["p01.jpg", "p02.jpg"] {
      assert!(
        !has_row(&sc, name),
        "{name} was never opened, so it has no row saying it failed"
      );
    }
    for name in ["p03.jpg", "p10.jpg"] {
      assert_eq!(
        sc.row(name).status,
        Status::Error,
        "{name} was tried"
      );
    }
  }

  /// The other half of the source rule: read failures that are not consecutive do
  /// not add up to a missing share. A readable photo resets the streak, so a disk
  /// with a handful of unreadable files still gets its queue finished.
  #[test]
  #[cfg(unix)]
  fn source_read_failures_that_are_not_consecutive_do_not_stop_the_run(
  ) {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Say(KEEP));
    }
    // Queue order is p10 … p01; odd-numbered photos are the unreadable ones, so
    // every failure is followed or preceded by one that reads.
    for n in (1..=10).step_by(2) {
      let path = sc.fx.s.join(format!("p{n:02}.jpg"));
      std::fs::set_permissions(&path, Permissions::from_mode(0o000))
        .unwrap();
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();
    for n in (1..=10).step_by(2) {
      let path = sc.fx.s.join(format!("p{n:02}.jpg"));
      std::fs::set_permissions(&path, Permissions::from_mode(0o600))
        .unwrap();
    }

    assert_eq!(
      run.errors, 5,
      "five files genuinely could not be read"
    );
    assert_eq!(
      run.stopped, None,
      "and the run asked about every photo"
    );
    assert!(!run.stop_by_source);
    assert_eq!(run.wrote, 5, "the five readable photos were placed");
    assert_eq!(
      sc.asked(),
      5,
      "the five readable photos reached the model"
    );
  }

  /// The source stop's own line: it names the mounts and the name to check, because
  /// that is the thing to go and fix, and it is the one place the distinction from
  /// a model stop is read.
  #[test]
  fn a_stopped_source_run_names_the_mounts() {
    let line = Summary {
      stopped: Some(7),
      stop_by_source: true,
      ..Default::default()
    }
    .stopped_line()
    .expect("a stopped run");
    assert!(
      line
        .contains(&format!("{} photos in a row", SOURCE_ABORT_AFTER)),
      "{line}"
    );
    assert!(line.contains("[paths].sources"), "{line}");
    assert!(!line.contains("[model].url"), "{line}");
  }

  /// A row whose JPEG is still named but has lost its bytes is owed a rendering,
  /// not treated as settled.
  ///
  /// This is the state a crash leaves after the rename and the row write both
  /// returned success and the filesystem lost the data: `out_path` exists, so an
  /// `exists()` test says the photo is fine while it is 0 bytes. The re-render comes
  /// out of the row — folder, decision and answers are all still there — so the
  /// model is not asked again, and it writes back over the same name rather than
  /// pushing the photo to `-2` because the empty file held the name.
  #[test]
  fn an_empty_claimed_jpeg_is_made_again_in_place() {
    let mut sc = Scenario::new();
    sc.photo("keep.jpg", Verdict::Say(KEEP));
    sc.photo("drop.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    let first = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      (first.wrote, first.keepers, first.exclusions),
      (2, 1, 1),
      "one keeper and one exclusion to truncate"
    );

    let mut named = Vec::new();
    for name in ["keep.jpg", "drop.jpg"] {
      let out = sc.row(name).out_path.expect("placed");
      std::fs::write(&out, b"").unwrap();
      named.push((name, out));
    }

    let asked = sc.asked();
    let again = sc.run(&cfg, OFF).unwrap();

    assert_eq!(again.wrote, 2, "both empty files were re-rendered");
    assert_eq!(
      again.errors, 0,
      "an empty file is not an error any more"
    );
    assert_eq!(
      sc.asked(),
      asked,
      "the answers were on the row, so no model was asked"
    );
    for (name, out) in &named {
      assert_eq!(
        sc.row(name).out_path.as_deref(),
        Some(out.as_str()),
        "{name} kept the name its row already claimed"
      );
      assert!(
        std::fs::metadata(out).unwrap().len() > 0,
        "{name} was written back over the empty file"
      );
    }
    assert_eq!(
      listing(&sc.fx.f).len(),
      1,
      "no `-2` was made in final/"
    );
    assert_eq!(
      listing(&sc.fx.x).len(),
      1,
      "no `-2` was made in exclude/"
    );
  }

  /// The row lands before the JPEG takes its name, and this is what that buys: a
  /// manifest write that fails leaves no file a folder lists.
  ///
  /// Simulated with a trigger that refuses every insert into `photos`, which is the
  /// exact failure the order exists for. The bytes are staged in a `.part` file and
  /// nothing under `.jpg` is standing; once the trigger is lifted the next run fills
  /// the hole from scratch. In the old order the rename ran first, so this run
  /// would have left a finished-looking JPEG with no row and the next one would
  /// have pushed the photo to `-2`.
  #[test]
  fn a_failed_row_write_leaves_no_jpeg_in_the_folder() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();
    // Create the schema, then make every insert into `photos` fail.
    drop(Manifest::open(&sc.fx.db).unwrap());
    let conn = Connection::open(&sc.fx.db).unwrap();
    conn.execute_batch(
      "CREATE TRIGGER refuse_photo_insert BEFORE INSERT ON photos \
       BEGIN SELECT RAISE(ABORT, 'simulated manifest write failure'); END;",
    )
    .unwrap();
    drop(conn);

    let failed = sc.run(&cfg, OFF).unwrap();
    assert_eq!(failed.wrote, 0);
    assert_eq!(
      failed.errors, 1,
      "the failed row write is the one error"
    );
    let listed = listing(&sc.fx.f);
    assert!(
      !listed.iter().any(|n| n.ends_with(".jpg")),
      "no JPEG may be listed without a row claiming it: {listed:?}"
    );
    assert!(
      listed.iter().any(|n| n.ends_with(".jpg.part")),
      "the bytes should be staged and swept, not published: {listed:?}"
    );

    let conn = Connection::open(&sc.fx.db).unwrap();
    conn
      .execute_batch("DROP TRIGGER refuse_photo_insert")
      .unwrap();
    drop(conn);

    let again = sc.run(&cfg, OFF).unwrap();
    assert_eq!(again.wrote, 1, "the next run fills the hole");
    assert_eq!(listing(&sc.fx.f).len(), 1);
    assert!(listing(&sc.fx.f)[0].ends_with(".jpg"));
  }

  /// The case a rule that any early success disarms cannot see: a model that
  /// answers all morning and stops answering at photo nine.
  ///
  /// This is why the count is a streak. An endpoint that dies partway through — an
  /// OOM, a rebooted box, a share that went to sleep under the weights — has
  /// already succeeded, so "nothing has succeeded" is false for the rest of the run
  /// and every remaining photo pays three attempts and the sleeps. Since a photo
  /// essentially cannot refuse this request, eight in a row is about the endpoint no
  /// matter how well the first hour went.
  #[test]
  fn a_model_that_dies_halfway_stops_too() {
    let mut sc = Scenario::new();
    // The queue is the walk's sorted list taken from the back, so this is the
    // first photo handled and the nine below it are the ones that follow.
    sc.photo("zz-first.jpg", Verdict::Say(KEEP));
    for n in 1..=9 {
      sc.photo(&format!("d{n:02}.jpg"), Verdict::Dead);
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      run.wrote, 1,
      "the one photo answered before the model went away"
    );
    assert_eq!(
      run.errors,
      describe::ABORT_AFTER,
      "and eight in a row after it is the stop, whatever went before"
    );
    assert_eq!(
      run.stopped,
      Some(1),
      "the last photo was never opened"
    );
    assert_eq!(
      sc.asked(),
      describe::ABORT_AFTER + 1,
      "the keeper plus the eight: the run did not walk the rest of the queue"
    );
  }

  /// The other half of the rule, and the one that keeps it honest: failures that
  /// are *not* consecutive do not add up to a dead endpoint. Every answer resets
  /// the count, so a run that keeps getting through — even between failures, even
  /// after more than eight of them in total — finishes its queue.
  ///
  /// Written so the two rules disagree: eight failures counted in total, which a
  /// counter that only counted would have stopped on, and never more than four in a
  /// row.
  #[test]
  fn failures_that_are_not_consecutive_do_not_stop_the_run() {
    let mut sc = Scenario::new();
    // Taken from the back, the queue runs p10 … p01, and the keepers sit at p10
    // and p05: four failures, an answer, four failures.
    for n in 1..=10 {
      let verdict = if matches!(n, 5 | 10) {
        Verdict::Say(KEEP)
      } else {
        Verdict::Dead
      };
      sc.photo(&format!("p{n:02}.jpg"), verdict);
    }
    let cfg = sc.config();

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      run.errors,
      8,
      "eight failures — enough to stop a run that counted failures rather than a \
       streak of them"
    );
    assert_eq!(
      run.stopped, None,
      "and the run asked about every photo it queued"
    );
    assert_eq!(sc.asked(), 10, "all ten, none left behind");
    assert_eq!(run.wrote, 2, "the two that were answered");
  }

  /// A photo that never reaches a model leaves the count alone, and that is the
  /// whole difference between this and a tally of the queue.
  ///
  /// A queue of refills — every photo re-rendered out of its own row, no request
  /// sent — is the shape that would fool a rule reading the queue instead of the
  /// endpoint. Read as successes it would hide a dead server forever; read as
  /// failures it would stop a run that was asking nothing at all. Neither happens,
  /// because the count moves only where a photo was actually handed to a model.
  #[test]
  fn a_run_that_asks_nothing_never_stops() {
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Say(KEEP));
    }
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();

    // The folders emptied by hand, and the endpoint dead for the run that notices.
    // Every one of these is owed a JPEG — and a owed JPEG is rendered out of the
    // row, so this run sends no request whatever.
    for n in 1..=10 {
      let name = format!("p{n:02}.jpg");
      let out = sc.row(&name).out_path.expect("placed");
      std::fs::remove_file(out).unwrap();
      sc.die(&name);
    }

    let run = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      run.wrote, 10,
      "the whole library re-rendered out of its own rows"
    );
    assert_eq!(
      run.errors, 0,
      "nothing failed, because nothing was asked"
    );
    assert_eq!(
      run.stopped, None,
      "ten photos with a dead model and no stop: the run asked nothing, so it has \
       nothing to report about the endpoint"
    );
    assert_eq!(
      sc.asked(),
      10,
      "the ten photos of the first run, and none of the second"
    );
  }

  /// The shared count is *shared*, which is the only thing a multi-worker scenario
  /// can prove and the one thing a single-worker one never can.
  ///
  /// Ten photos and four workers: a counter that each worker kept for itself would
  /// want eight failures apiece — thirty-two asks, more photos than a scenario can
  /// hold, since the fixture's distinct images top out at ten — so a per-thread
  /// version of this rule would walk all ten and never stop. What a shared counter
  /// makes observable is that the run asks about *fewer* than ten, and that is the
  /// only consequence the fixture can show: the queue is barely longer than
  /// `ABORT_AFTER + workers`, so the bound on the overshoot and the number of photos
  /// available are nearly the same number.
  ///
  /// Hence arithmetic rather than a fixed count. A worker can stand between its check
  /// and its pop at the moment the eighth failure lands, so the photos left unstarted
  /// are 0, 1 or 2 by timing; what may not move is that the reported stop and that
  /// leftover are the same fact, and that eight failures is what it took.
  #[test]
  fn the_stopped_count_is_shared_across_workers() {
    let mut sc = Scenario::new();
    for n in 1..=10 {
      sc.photo(&format!("p{n:02}.jpg"), Verdict::Dead);
    }
    let mut cfg = sc.config();
    cfg.workers.count = Some(4);

    let run = sc.run(&cfg, OFF).unwrap();

    assert_eq!(
      sc.asked(),
      run.errors,
      "every ask failed, so the two counts are the same number"
    );
    assert!(
      run.errors >= describe::ABORT_AFTER,
      "eight in a row is what it takes: {}",
      run.errors
    );
    assert!(
      run.errors <= describe::ABORT_AFTER + 3,
      "and at most one more photo per worker: {}",
      run.errors
    );
    // Four workers with ten photos: every one of them can be in flight before the
    // eighth failure lands, and a run that asked about the whole queue finished, so
    // it reports no stop at all. See the note on [`Summary::stopped`].
    let left = 10usize - run.errors;
    assert_eq!(
      run.stopped,
      (left > 0).then_some(left),
      "a stop is reported exactly when the streak left photos unstarted"
    );
  }

  /// The line a stopped run leaves under its summary, and the fact that only a
  /// stopped run leaves one.
  ///
  /// `main` prints this behind an `if let` and exits non-zero on the same `Option`,
  /// so nothing else in the suite touches the wording — and the wording is the whole
  /// interface for the rule: how many photos are still owed, which keys to go and
  /// check, and what else was skipped along with them. A run that stopped and said
  /// something vague is a run whose operator reads the log for a clue it already had.
  #[test]
  fn a_stopped_run_names_the_count_and_the_key() {
    let line = Summary {
      stopped: Some(34096),
      ..Default::default()
    }
    .stopped_line()
    .expect("a stopped run");
    assert!(
      line.contains(&format!(
        "{} photos in a row",
        describe::ABORT_AFTER
      )),
      "{line}"
    );
    // The number that is still owed, which is the reason to run it again.
    assert!(line.contains("34096"), "{line}");
    // Both keys, because either one on its own is a server that answers nothing:
    // the address is what answers, the name is what it answers to.
    assert!(line.contains("[model].url"), "{line}");
    assert!(line.contains("[model].name"), "{line}");
    // And the two passes skipped with it, so a library that is still uncaptioned
    // tomorrow is not a second mystery to chase.
    assert!(line.contains("captions"), "{line}");
    assert!(line.contains("occasion names"), "{line}");

    // Every other run says nothing: an ordinary run's last line is its summary.
    assert_eq!(Summary::default().stopped_line(), None);
  }

  /// A photo the model refuses to answer about is retried on the next run, and  /// nothing is written for it meanwhile — the two halves of the same promise. A
  /// failure used to leave a converted JPEG in a third folder, which gave the
  /// library a file whose status could not be read off the folders, and meant a
  /// person who deleted it to tidy up had destroyed the only evidence there was.
  #[test]
  fn a_refused_photo_writes_nothing_and_is_asked_again() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Dead);
    sc.photo("b.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();

    let first = sc.run(&cfg, OFF).unwrap();
    assert_eq!((first.errors, first.wrote), (1, 1));
    assert_eq!(sc.landed_in("a.jpg"), "none");
    assert_eq!(listing(&sc.fx.f).len(), 1);
    assert_eq!(sc.asked(), 2, "the keeper and the refusal");

    // The refusal is still a to-do item, and there is no flag about it: a failed
    // target is a missing target. The retry asks again and still writes nothing.
    let again = sc.run(&cfg, OFF).unwrap();
    assert_eq!(again.errors, 1, "asked again, and failed again");
    assert_eq!(
      again.queued, 1,
      "the keeper is finished; the refusal is not"
    );
    assert_eq!(
      listing(&sc.fx.f).len(),
      1,
      "and the second run wrote no file for it either"
    );
    assert_eq!(
      sc.asked(),
      3,
      "only the refusal reached the model twice"
    );
  }

  /// The answers are written into the JPEG as well as the row, and a re-ask moves
  /// both. That is the whole point of the packet: it is what `rebuild` reads back
  /// when the manifest is gone, so a stale packet is a stale library.
  #[test]
  fn answers_reach_the_jpeg_and_a_re_ask_moves_them() {
    let mut sc = Scenario::new();
    sc.photo("a.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();

    let packet = |sc: &Scenario| {
      let out = sc.row("a.jpg").out_path.expect("placed");
      provenance::from_exif(&std::fs::read(out).unwrap())
        .unwrap()
        .expect("a keeper is stamped")
        .answers
        .expect("and carries the answers it was decided on")
    };
    let first = packet(&sc);
    assert!(first.contains("portrait"), "{first}");
    assert_eq!(
      first,
      sc.row("a.jpg").answers.expect("the row says it too"),
      "the file and the row agree, or one of them is a lie"
    );

    // The same library, and a model that has changed its mind about one photo.
    sc.say("a.jpg", BLUR);
    let again = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      again.queued, 0,
      "a decided photo is not reopened by an ordinary run, however the model's mind \
       would have changed"
    );

    // What does reopen it is a row whose answers predate the questions — the shape a
    // build that asked a different set leaves behind.
    let m = Manifest::open(&sc.fx.db).unwrap();
    let mut stale = sc.row("a.jpg");
    stale.answers = Some("{\"portrait\":0.9}".into());
    m.upsert(&stale).unwrap();
    drop(m);
    let asked = sc.run(&cfg, OFF).unwrap();
    assert_eq!(
      asked.queued, 1,
      "a question nobody answered is what sends a keeper back"
    );
    assert_eq!(sc.landed_in("a.jpg"), "exclude");
    let second = packet(&sc);
    // The answers it wrote are overwritten, not appended to: `portrait` is still a
    // key, because a complete answer answers every question, but the number it
    // carries is the new one. Asserted by the absence of the old verdict rather than
    // the presence of the new spelling, which would tie the test to whichever key
    // happens to sort last.
    assert!(second.contains("\"blur\":0.95"), "{second}");
    assert!(
      !second.contains("\"portrait\":0.9"),
      "the stale verdict is gone, not kept beside the fresh one: {second}"
    );
    assert_eq!(
      second,
      sc.row("a.jpg").answers.expect("in the row as well"),
      "and the two still agree afterwards"
    );
  }

  /// The second model, through the same seam: a keeper gets the sentence the
  /// writer wrote, in its row and in its JPEG, and a photo the decision threw out
  /// is never described at all — which is the whole reason the pass runs after
  /// triage rather than during it.
  ///
  /// The caption is named off the photo's own pixels, so the one under test is
  /// provably the sentence written about *this* keeper: a pass that mixed two
  /// files up would still put a plausible sentence somewhere.
  #[test]
  fn a_caption_lands_on_the_keeper_and_nowhere_else() {
    let mut sc = Scenario::new();
    sc.photo("keeper.jpg", Verdict::Say(KEEP));
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    let mut cfg = sc.config();
    cfg.describe.workers = 1;
    cfg.describe.enabled = true;

    let writer = FakeWriter::new(|_, prompt| {
      let jpeg = prompt.jpeg().expect(
        "a caption is written about a photo, not a paragraph",
      );
      let mode = mode_of(jpeg);
      Ok(format!("ALT: caption number {mode}\nLANDMARK: none"))
    });
    sc.judged(&cfg, OFF, Some(&writer)).unwrap();

    let keeper = sc.row("keeper.jpg");
    assert_eq!(
      writer.asked(),
      1,
      "the photo in `exclude/` was not described, and was not even asked about"
    );

    // In the file, merged with the packet that was already there: the merge is
    // what keeps the most expensive fact in a library readable without the tool,
    // and the rule is that adding a caption costs nothing that was already in it.
    let out = keeper.out_path.expect("a keeper has a JPEG");
    let packet = provenance::from_exif(&std::fs::read(&out).unwrap())
      .unwrap()
      .expect("a keeper is stamped");
    assert_eq!(packet.alt.as_deref(), Some("caption number 0"));
    assert_eq!(
      packet.answers, keeper.answers,
      "the decision the caption was written on top of is still in the file"
    );

    // And on the row, which is what the next caption pass resumes from — the
    // column is the marker, so a pass that wrote the file and not the row would
    // show up here as a keeper still waiting to be described. Landmarks are a
    // column rather than a packet field, and the prompt's `none` is a decline and
    // not a claim, so nothing in the library names a place.
    let m = Manifest::open(&sc.fx.db).unwrap();
    let counts = m.caption_counts().unwrap();
    assert_eq!(
      (counts.keepers, counts.described, counts.landmarks),
      (1, 1, 0)
    );
    assert!(
      m.caption_targets(false).unwrap().is_empty(),
      "the keeper is finished, so an overnight pass has nothing left to ask"
    );
  }

  /// The one ordering in step 5 that is not free: a label is made of the
  /// sentences under it, so the naming pass runs *after* the caption pass.
  ///
  /// Swap the two and nothing fails loudly — the pass still asks one question per
  /// afternoon and stores an answer — but the answer is built off "Notes written
  /// on the photos: none", and a thin label is a label: nothing overwrites a name
  /// that stands, so a first run with both settings on would spend a guess made
  /// from two category names on every afternoon of the library it was about to
  /// have the words for. `Names::bare` counts those; this is what keeps the count
  /// near zero.
  ///
  /// One fake answers both kinds of ask, because that is what one run is: a
  /// caption off the photo shown to it, a label out of the brief. The brief is
  /// kept rather than asserted from inside the closure so the failure prints what
  /// the model was actually handed.
  #[test]
  fn a_label_is_named_off_the_captions_of_its_own_run() {
    let mut sc = Scenario::tagged("name-after-captions");
    sc.photo("a.jpg", Verdict::Say(KEEP));
    sc.photo("b.jpg", Verdict::Say(KEEP));
    let mut cfg = sc.config();
    cfg.occasions.min_photos = 2;
    cfg.occasions.name = true;
    cfg.describe.workers = 1;
    cfg.describe.enabled = true;

    let briefs = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = briefs.clone();
    let writer =
      FakeWriter::new(move |_, prompt| match prompt.jpeg() {
        Some(jpeg) => Ok(format!(
          "ALT: caption number {}\nLANDMARK: none",
          mode_of(jpeg)
        )),
        None => {
          seen.lock().unwrap().push(prompt.instruction().into());
          Ok("NAME: two keepers, same afternoon".into())
        }
      });
    sc.judged(&cfg, OFF, Some(&writer)).unwrap();

    assert_eq!(
      writer.asked(),
      3,
      "two captions and one label, and no photo asked twice"
    );
    let briefs = briefs.lock().unwrap();
    assert_eq!(briefs.len(), 1, "two keepers make one afternoon");
    for mode in 0..2 {
      assert!(
        briefs[0].contains(&format!("caption number {mode}")),
        "the label is made of the captions this same run wrote: {}",
        briefs[0]
      );
    }
    assert!(
      !briefs[0].contains("nobody has described these yet"),
      "…and not out of the sentence an occasion with no captions gets: {}",
      briefs[0]
    );

    // And the label landed on the afternoon rather than on a photograph.
    let occasions = Manifest::open(&sc.fx.db)
      .unwrap()
      .occasions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap()
      .occasions;
    assert_eq!(
      occasions[0].name.as_deref(),
      Some("two keepers, same afternoon"),
      "the occasion is what got named"
    );
  }

  struct TempDir(PathBuf);
  impl TempDir {
    fn new(name: &str) -> Self {
      // Unique per call rather than per name: tests run in parallel, and two of
      // them asking for the same tag would share a tree that the first one to
      // finish deletes out from under the other.
      let p = std::env::temp_dir().join(format!(
        "pc-e2e-{}-{}-{}",
        std::process::id(),
        name,
        NEXT_TEMP.fetch_add(1, Ordering::SeqCst)
      ));
      let _ = std::fs::remove_dir_all(&p);
      std::fs::create_dir_all(&p).unwrap();
      Self(p)
    }
  }
  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  #[test]
  fn end_to_end_places_resizes_and_dedupes() {
    let src = TempDir::new("src");
    let fin = TempDir::new("fin");
    let exc = TempDir::new("exc");
    let state = TempDir::new("state");

    let s = src.0.join("s");
    let f = fin.0.join("f");
    let x = exc.0.join("x");
    std::fs::create_dir_all(&s).unwrap();

    make_jpeg(&s.join("a.jpg"), 0);
    make_jpeg(&s.join("b.jpg"), 0); // byte-identical to a.jpg -> dup_exact
    make_jpeg(&s.join("c.jpg"), 1); // distinct -> placed

    let mut cfg = Config {
      paths: Paths {
        library: None,
        sources: vec![s.clone()],
        final_dir: Some(f.clone()),
        exclude: Some(x.clone()),
      },
      ..Default::default()
    };
    cfg.output.long_side = 32; // force a resize from 96px
    cfg.output.min_long_side = 0; // test images are smaller than any sane floor
    let db = state.0.join("db.sqlite3");

    // The dry run must not populate the output dirs.
    std::fs::create_dir_all(&f).unwrap();
    std::fs::create_dir_all(&x).unwrap();

    // Dry run touches nothing.
    let dry = run(&cfg, DRY, &db).unwrap();
    assert_eq!(dry.scanned, 3);
    assert_eq!(dry.queued, 3);
    assert_eq!(dry.wrote, 0);
    assert!(std::fs::read_dir(&f).unwrap().next().is_none());

    let summary = kept(&cfg, &db).unwrap();
    assert_eq!(summary.scanned, 3);
    assert_eq!(summary.wrote, 2, "a (or b) and c should be placed");
    assert_eq!(
      summary.dup_exact, 1,
      "the byte-identical copy is skipped"
    );

    // Both keepers are in `final/` and `exclude/` is empty: the fake model minded
    // about nothing here, and a photo is only ever *out* because something said so.
    let placed: Vec<_> = std::fs::read_dir(&f)
      .unwrap()
      .map(|e| e.unwrap().path())
      .collect();
    assert_eq!(placed.len(), 2);
    assert!(
      std::fs::read_dir(&x).unwrap().next().is_none(),
      "nothing was objected to, so nothing went out"
    );

    // Each output is resized so its long side is 32.
    for p in &placed {
      let bytes = std::fs::read(p).unwrap();
      let img = image::load_from_memory(&bytes).unwrap();
      assert_eq!(
        img.width().max(img.height()),
        32,
        "long side should be 32 for {}",
        p.display()
      );
    }

    // Re-running is a no-op: nothing new to process.
    let again = kept(&cfg, &db).unwrap();
    assert_eq!(again.queued, 0, "second run should find nothing new");

    // Manifest reflects the outcome.
    let m = Manifest::open(&db).unwrap();
    assert_eq!(
      m.stats(0.5)
        .unwrap()
        .by_status
        .iter()
        .filter(|(k, _)| k == Status::Placed.as_str())
        .map(|(_, v)| *v)
        .sum::<i64>(),
      2
    );
    // Written bytes are counted, not the originals behind them.
    assert!(m.stats(0.5).unwrap().placed_out_bytes > 0);
  }

  struct Fixture {
    s: PathBuf,
    f: PathBuf,
    x: PathBuf,
    db: PathBuf,
    // Held so the folders survive the test body.
    _dirs: (TempDir, TempDir, TempDir, TempDir),
  }

  impl Fixture {
    fn new(tag: &str) -> Self {
      let src = TempDir::new(&format!("{tag}-src"));
      let fin = TempDir::new(&format!("{tag}-fin"));
      let exc = TempDir::new(&format!("{tag}-exc"));
      let state = TempDir::new(&format!("{tag}-state"));
      let s = src.0.join("s");
      let f = fin.0.join("f");
      let x = exc.0.join("x");
      for d in [&s, &f, &x] {
        std::fs::create_dir_all(d).unwrap();
      }
      Self {
        // `run` canonicalizes the source, and `Dirs::resolve` canonicalizes the two
        // output folders; a fixture that compares paths has to spell them the same
        // way. On macOS `/var` is a symlink to `/private/var`, so a fixture that
        // canonicalized only the sources looks at two different spellings of one
        // folder.
        s: std::fs::canonicalize(&s).unwrap(),
        f: std::fs::canonicalize(&f).unwrap(),
        x: std::fs::canonicalize(&x).unwrap(),
        db: state.0.join("db.sqlite3"),
        _dirs: (src, fin, exc, state),
      }
    }

    /// The same library with the two output folders *not* created: the state of a
    /// config file `init` has just written, which is the first thing anybody points
    /// `ingest` at.
    ///
    /// Every other fixture makes both folders, which is precisely why a run that
    /// refused to start without them passed the whole suite: the guard that proves a
    /// destination takes bytes reports a folder that is merely absent the same way it
    /// reports one that refuses them, and no fixture had an absent folder to prove it.
    fn without_folders(tag: &str) -> Self {
      let src = TempDir::new(&format!("{tag}-src"));
      let fin = TempDir::new(&format!("{tag}-fin"));
      let exc = TempDir::new(&format!("{tag}-exc"));
      let state = TempDir::new(&format!("{tag}-state"));
      let s = src.0.join("s");
      std::fs::create_dir_all(&s).unwrap();
      Self {
        s: std::fs::canonicalize(&s).unwrap(),
        f: fin.0.join("f"),
        x: exc.0.join("x"),
        db: state.0.join("db.sqlite3"),
        _dirs: (src, fin, exc, state),
      }
    }

    fn config(&self) -> Config {
      let mut cfg = Config {
        paths: Paths {
          library: None,
          sources: vec![self.s.clone()],
          final_dir: Some(self.f.clone()),
          exclude: Some(self.x.clone()),
        },
        // One worker: the order files are handled in stops depending on
        // thread timing.
        workers: Workers { count: Some(1) },
        ..Default::default()
      };
      cfg.output.long_side = 32;
      // Fixtures are 96px square, which is under any real size floor.
      cfg.output.min_long_side = 0;
      cfg
    }
  }

  /// A second source root, canonicalized the way `run` does it so rows can be
  /// looked up by the path they were keyed with.
  fn extra_root(tag: &str) -> (PathBuf, TempDir) {
    let dir = TempDir::new(tag);
    let s = dir.0.join("s");
    std::fs::create_dir_all(&s).unwrap();
    (std::fs::canonicalize(&s).unwrap(), dir)
  }

  /// Several roots are one library: the dedup index is shared, so a photo
  /// that lives on two drives is a duplicate, not two keepers.
  #[test]
  fn several_roots_are_walked_as_one_library() {
    let fx = Fixture::new("multi-root");
    let (s2, _keep) = extra_root("multi-root-extra");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&s2.join("a-copy.jpg"), 0); // the same shot, on the other drive
    make_jpeg(&s2.join("b.jpg"), 1);

    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), s2.clone()];

    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.scanned, 3);
    assert_eq!(
      summary.dup_exact, 1,
      "the copy on the other drive is the same photo"
    );
    assert_eq!(summary.wrote, 2);
  }

  /// Naming a root and a folder inside it must not walk the inner one twice:
  /// the second pass would file every photo as a duplicate of itself.
  #[test]
  fn a_root_nested_in_another_is_walked_once() {
    let fx = Fixture::new("nested-root");
    let sub = fx.s.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&sub.join("b.jpg"), 1);

    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), sub, fx.s.clone()];

    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.scanned, 2, "each photo is discovered once");
    assert_eq!(summary.dup_exact, 0);
    assert_eq!(summary.wrote, 2);
  }

  /// One unmounted drive must not look like a mass deletion, and must not
  /// stop the drives that are there from being ingested.
  #[test]
  fn a_missing_root_is_skipped_and_its_rows_left_alone() {
    let fx = Fixture::new("missing-root");
    let (s2, keep) = extra_root("missing-root-extra");
    make_jpeg(&s2.join("a.jpg"), 0);

    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), s2.clone()];
    assert_eq!(kept(&cfg, &fx.db).unwrap().wrote, 1);

    // The second drive goes away mid-life; the first keeps working.
    drop(keep);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      summary.wrote, 1,
      "the drive that is there is still processed"
    );
    assert_eq!(
      summary.gone, 0,
      "an unmounted share is not a deletion"
    );
    assert_eq!(summary.skipped_roots, 1);
  }

  /// The nastier version of a missing drive: the mountpoint still exists and
  /// still reads cleanly, so the scan is "complete" and the only evidence is
  /// that the root is empty. That must not retire its rows either.
  #[test]
  fn an_empty_root_does_not_retire_its_rows() {
    let fx = Fixture::new("empty-root");
    let (s2, _keep) = extra_root("empty-root-extra");
    make_jpeg(&s2.join("a.jpg"), 0);

    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), s2.clone()];
    assert_eq!(kept(&cfg, &fx.db).unwrap().wrote, 1);

    // Unmounted: the folder is still there, with nothing in it.
    std::fs::remove_file(s2.join("a.jpg")).unwrap();
    make_jpeg(&fx.s.join("b.jpg"), 1); // something new on the root that is there

    let summary = kept(&cfg, &fx.db).unwrap();
    assert_eq!(summary.wrote, 1);
    assert_eq!(summary.gone, 0, "an empty root is not a deletion");
    assert_eq!(summary.skipped_roots, 1);
  }

  /// A photo that fails must give back its slot in the dedup index. If it
  /// keeps it, every later copy is recorded as a duplicate of a photo that was
  /// never placed — and "duplicate" is terminal, so a burst lost its first
  /// frame to one bad inference and then quietly lost the rest forever.
  #[test]
  fn a_failed_photo_does_not_swallow_the_photos_like_it() {
    let fx = Fixture::new("swallow");
    // Two byte-identical files that cannot be decoded, so both fail after
    // their content hash has already been reserved.
    std::fs::write(fx.s.join("a.jpg"), b"truncated download")
      .unwrap();
    std::fs::write(fx.s.join("b.jpg"), b"truncated download")
      .unwrap();
    let mut cfg = fx.config();
    cfg.model.url = Some("http://127.0.0.1:1".into());

    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 2, "both should be retried and fail");
    assert_eq!(
      summary.dup_exact, 0,
      "b must not be filed as a duplicate of a failure"
    );
    assert_eq!(summary.wrote, 0);
    assert!(std::fs::read_dir(&fx.f).unwrap().next().is_none());
    assert!(std::fs::read_dir(&fx.x).unwrap().next().is_none(),);
  }

  /// A rerun that fails must not take away the JPEG the previous run placed.
  #[test]
  fn a_failed_rerun_keeps_the_previous_output() {
    let fx = Fixture::new("keepy");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();

    let m = Manifest::open(&fx.db).unwrap();
    let out = m
      .get(&fx.s.join("a.jpg").to_string_lossy())
      .unwrap()
      .expect("row for a.jpg")
      .out_path
      .expect("a.jpg was placed");
    assert!(Path::new(&out).exists());

    // Different bytes, so the file looks changed and gets reprocessed...
    std::fs::write(fx.s.join("a.jpg"), b"truncated download")
      .unwrap();
    let mut cfg = fx.config();
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let summary = run(&cfg, OFF, &fx.db).unwrap();

    assert_eq!(
      summary.errors, 1,
      "the changed file should be retried"
    );
    assert!(
      Path::new(&out).exists(),
      "a failed rerun deleted the JPEG we already had: {out}"
    );
    // And the row still points at it, so it is not orphaned.
    let row = m
      .get(&fx.s.join("a.jpg").to_string_lossy())
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Error);
    assert_eq!(row.out_path.as_deref(), Some(out.as_str()));
  }

  /// A photo the model refuses to answer about writes nothing, and the next run
  /// asks it again. There is no third folder to hold the corpse.
  #[test]
  fn a_photo_the_model_refuses_is_retried_and_writes_nothing() {
    let fx = Fixture::new("refused");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.model.url = Some("http://127.0.0.1:1".into()); // nothing listens there

    let failed = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(failed.errors, 1);
    let m = Manifest::open(&fx.db).unwrap();
    let key = fx.s.join("a.jpg").to_string_lossy().into_owned();
    let row = m.get(&key).unwrap().expect("row for a.jpg");
    assert_eq!(row.status, Status::Error);
    assert!(
      row.out_path.is_none(),
      "nothing was written, so nothing is owned"
    );
    for dir in [&fx.f, &fx.x] {
      assert!(
        std::fs::read_dir(dir).unwrap().next().is_none(),
        "a refusal leaves no file in {}",
        dir.display()
      );
    }
    // The reason survives, because `stats` reads it off the row.
    assert_eq!(m.failures().unwrap().len(), 1);

    // The next run asks again — there is no flag about it — and this time places it.
    let retried = keep_everything(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(retried.wrote, 1);
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
  }

  /// A placed photo whose JPEG was deleted or moved by hand is invisible to
  /// the manifest: "placed" is terminal, so without statting the output the
  /// file is gone for good and every run cheerfully reports nothing to do.
  #[test]
  fn a_vanished_output_is_placed_again() {
    let fx = Fixture::new("vanish");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    assert_eq!(kept(&fx.config(), &fx.db).unwrap().wrote, 1);

    let m = Manifest::open(&fx.db).unwrap();
    let key = fx.s.join("a.jpg").to_string_lossy().into_owned();
    let out = m.get(&key).unwrap().unwrap().out_path.unwrap();
    std::fs::remove_file(&out).unwrap();

    let again = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      again.queued, 1,
      "the row is live again now that the file is gone"
    );
    assert_eq!(again.wrote, 1);
    assert!(
      Path::new(&out).exists(),
      "the name it owns is reused: {out}"
    );
  }

  /// The key a row is filed under.
  fn key(fx: &Fixture, name: &str) -> String {
    fx.s.join(name).to_string_lossy().into_owned()
  }

  /// Pretend this photo was answered by an older build: the row keeps everything
  /// except its probabilities, which go back to the sparse shape a smaller question
  /// set left.
  ///
  /// A decided photo reaching the model is what `--re-ask` used to arrange on
  /// demand, and the only thing that does it now is a gap between the answers on the
  /// row and the questions in this build — so every test that wants a placed photo
  /// asked about again needs this rather than a flag.
  fn asked_under_an_older_set(fx: &Fixture, name: &str) {
    let m = Manifest::open(&fx.db).unwrap();
    let mut row = m.get(&key(fx, name)).unwrap().expect("row");
    row.answers = Some("{\"blur\":0.01}".into());
    m.upsert(&row).unwrap();
  }

  /// Move a file's clock without touching its bytes: what a restore that preserved
  /// nothing, a `cp` without `-p`, or a share that re-exported a folder leaves behind.
  fn touch(path: &Path, secs: u64) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file
      .set_times(
        FileTimes::new()
          .set_modified(UNIX_EPOCH + Duration::from_secs(secs)),
      )
      .unwrap();
  }

  /// Rule 1: a source whose mtime moved is re-keyed, not re-encoded.
  ///
  /// The whole of the plan's cheapness claim, and the one that would be silently lost
  /// by a rule that fired on `Work` as well as on `Cache` — which is also why
  /// `Cause::Reask` is the one cause that ignores a matching hash: when it is the
  /// *record* that is in doubt, an answer for the old question set is no answer.
  #[test]
  fn touching_a_source_re_keys_it_rather_than_re_encoding_it() {
    let fx = Fixture::new("touched");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let first = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      first.asked, 1,
      "the counter moves when a photo really is asked, so the zero below \
       means something"
    );
    let out = out_path_of(&fx, "a.jpg");
    let bytes = std::fs::read(&out).unwrap();

    touch(&fx.s.join("a.jpg"), 1_700_000_000);
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(
      again.queued, 1,
      "the cache key did move, so it was looked at"
    );
    assert_eq!(
      again.wrote, 0,
      "and the content hash answered for it"
    );
    assert_eq!(
      again.asked, 0,
      "and the same is true of the expensive half: a photo re-met by hash \
       is not a photo re-decided"
    );
    assert_eq!(
      again.dup_exact, 0,
      "which is not the same as being a duplicate"
    );
    assert_eq!(again.rekeyed, 1, "{}", again.queued);
    assert_eq!(
      std::fs::read(&out).unwrap(),
      bytes,
      "the keeper is the same bytes it was, name and all"
    );
    assert_eq!(
      Manifest::open(&fx.db)
        .unwrap()
        .get(&key(&fx, "a.jpg"))
        .unwrap()
        .unwrap()
        .mtime_ns,
      1_700_000_000 * 1_000_000_000,
      "and the row now matches the file, so the next run does not look again"
    );
    assert_eq!(kept(&fx.config(), &fx.db).unwrap().queued, 0);
  }

  /// A moved cache key *and* a missing JPEG: the ordinary shape of a tidied-up library
  /// on a re-exported share, where every mtime moved and a few files were already
  /// cleared out of `exclude/`.
  ///
  /// Worth pinning separately from a plain refill because the two halves could each be
  /// right and still leave the library unable to finish: the missing file makes the run
  /// queue the photo, the moved key makes it look like new bytes, and only the content
  /// hash says otherwise — so the refill has to answer out of the row *and* write the
  /// fresh `(size, mtime)` on its way past, or the next run queues the same photo again
  /// forever. Hence the `todo: 0` at the end, which is the whole point of the test.
  ///
  /// Note it is `Work` that routes here, not `Cache`: a folder row that owes a JPEG is
  /// queued for that reason alone, whatever its cache key says, and `cause` returns
  /// before the key is ever consulted.
  #[test]
  fn a_touched_source_with_a_missing_jpeg_is_refilled_without_a_question(
  ) {
    let mut sc = Scenario::new();
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    let asked = sc.asked();

    touch(&sc.fx.s.join("blur.jpg"), 1_700_000_000);
    std::fs::remove_file(
      sc.row("blur.jpg").out_path.expect("its JPEG"),
    )
    .unwrap();
    let again = sc.run(&cfg, OFF).unwrap();

    assert_eq!(again.wrote, 1, "the missing target was made");
    assert_eq!(
      (again.keepers, again.exclusions),
      (0, 1),
      "as the exclusion the row already said it was"
    );
    assert_eq!(
      sc.asked() - asked,
      0,
      "and the answer came out of the row, not the model"
    );
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    let row = sc.row("blur.jpg");
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("exclude"));
    assert_eq!(
      row.mtime_ns,
      1_700_000_000 * 1_000_000_000,
      "and the cache key was refreshed on the way, so the next run looks at nothing"
    );
    assert_eq!(sc.run(&cfg, OFF).unwrap().queued, 0);
  }

  /// Rule 2: a renamed parent directory is a rename, not a loss.
  ///
  /// Before the cascade this was the silent one. The source arrived at a new path with
  /// the same bytes, the dedup index answered to the row under the *old* path, the
  /// photo was filed `dup_exact` of it, `mark_gone` then retired that row — and the
  /// JPEG in the output folder was left owned by a `gone` row: missing from `stats`,
  /// `occasions` and `grep`, visible in a rebuild only as a file nobody claims, and
  /// out of reach of every later run — a duplicate row is terminal, so nothing would
  /// have asked about it again.
  #[test]
  fn a_renamed_parent_directory_renames_the_row() {
    let fx = Fixture::new("renamed");
    let before_dir = fx.s.join("example-event-a");
    std::fs::create_dir_all(&before_dir).unwrap();
    make_jpeg(&before_dir.join("a.jpg"), 0);
    std::fs::copy(
      before_dir.join("a.jpg"),
      before_dir.join("a-copy.jpg"),
    )
    .unwrap();
    kept(&fx.config(), &fx.db).unwrap();

    let old = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .expect("row");
    let out = out_path_of(&fx, "example-event-a/a.jpg");

    // The folder is renamed. Nothing about the photo changed; only the string the
    // row is keyed by stopped existing.
    let after_dir = fx.s.join("example-event-b");
    std::fs::rename(&before_dir, &after_dir).unwrap();
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(
      again.renamed, 2,
      "the keeper moved, and so did the copy that shared its bytes"
    );
    assert_eq!(again.wrote, 0, "and no JPEG was written for either");
    assert_eq!(
      again.dup_exact, 0,
      "neither was filed as a duplicate of its own about-to-be-gone row"
    );
    assert_eq!(again.gone, 0, "and nothing was recorded as lost");

    let m = Manifest::open(&fx.db).unwrap();
    assert!(m
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .is_none());
    let moved = m
      .get(&key(&fx, "example-event-b/a.jpg"))
      .unwrap()
      .expect("the same row, under the new path");
    assert_eq!(moved.out_path.as_deref(), Some(out.as_str()));
    assert_eq!(moved.sha256, old.sha256);
    assert_eq!(moved.taken_at, old.taken_at);

    // The tie the content hash cannot break on its own: two rows carry one sha, and
    // each of the two files took the row that was called the same thing. Without the
    // name in it, the walk would hand the keeper's row — and the JPEG behind it — to
    // whichever of the two it reached first.
    let copy = m
      .get(&key(&fx, "example-event-b/a-copy.jpg"))
      .unwrap()
      .expect("the duplicate's row followed its own file");
    assert_eq!(copy.status, Status::DupExact);
    assert!(
      copy.out_path.is_none(),
      "a duplicate has no file of its own"
    );
    assert_eq!(
      copy.near_of.as_deref(),
      Some(
        key(&fx, "example-event-b/a.jpg").as_str()
      ),
      "and it names the keeper by the keeper's new path"
    );

    // The packet says where the photo comes from now — in the form the file was
    // already written in, which is v3 step 2's rule and not this pass's to bend.
    assert_eq!(again.restamped, 1);
    let in_file =
      provenance::from_exif(&std::fs::read(&out).unwrap())
        .unwrap()
        .expect("the keeper carries a packet");
    assert_eq!(
      in_file.identity,
      Identity::Plain(key(
        &fx,
        "example-event-b/a.jpg"
      )),
      "the whole path, in the file, with nothing to resolve"
    );
    // And the cluster still stands: the duplicate's `near_of` followed the rename, so
    // the pass finds its keeper instead of reporting the pair as ownerless.
    let pass = cluster::refresh(&m, IdentityForm::Plain).unwrap();
    assert_eq!(pass.orphaned, 0, "{}", pass.line());

    // The sentence the operator gets for free: after the run that renamed everything,
    // the read has nothing to complain about.
    let report = reported(&fx.config(), &fx.db);
    assert!(report.is_settled(), "{report:#?}");
  }

  /// A moved photo that owes a JPEG still follows its source, and then gets the
  /// file it owes.
  ///
  /// This is the third route to the outcome rule 2 exists to remove, and the one an
  /// earlier version of the rule left open by insisting a row be *finished* before it
  /// could be moved: a row that owns no JPEG had nothing to show and stayed put, while
  /// the dedup index answered for its bytes with that very row — so the photo was filed
  /// `dup_exact` of a row `mark_gone` retired a moment later, and duplicate rows are
  /// terminal.
  ///
  /// Reaching that shape is now a matter of deleting a JPEG, which is what the
  /// second half of this test is for as well: a folder's row with no file is a row
  /// owed one, and the run that finds it re-renders it rather than asking anybody. So
  /// the row is put back into the shape an older question set left too — the one thing
  /// that sends it to a model — and with that model unreachable it becomes a
  /// *failure* with no file, the other shape of the same hole. Note that even that row
  /// follows its source.
  ///
  /// The rename is not the whole answer here: the photo has no file and must get one.
  /// So the row moves, keeps what it knows, and the pass carries on.
  #[test]
  fn a_moved_failure_moves_and_is_then_repaired() {
    let fx = Fixture::new("moved-error");
    let before = fx.s.join("example-event-a");
    std::fs::create_dir_all(&before).unwrap();
    make_jpeg(&before.join("a.jpg"), 0);

    // Placed once, so the row has a content hash — which is what the dedup index
    // would otherwise answer with, against the row under the old path.
    let mut cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let out = out_path_of(&fx, "example-event-a/a.jpg");
    let sha = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .unwrap()
      .sha256
      .expect("a placed photo has a sha");

    // A hand deletes the JPEG and the model is unreachable *while the photo is being
    // asked about again*: an ordinary run re-renders the row's own answer and never
    // reaches a model at all, which is what a stored answer is for. So the row is put
    // back into the shape an older question set left, and that is what sends it back.
    // The row is now an `error` with no file to show for itself, which is the shape
    // that used to be left where its source was.
    asked_under_an_older_set(&fx, "example-event-a/a.jpg");
    std::fs::remove_file(&out).unwrap();
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let failed = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(failed.errors, 1);
    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .expect("the failed row");
    assert_eq!(row.status, Status::Error);
    assert!(
      !row
        .out_path
        .as_deref()
        .is_some_and(|p| Path::new(p).exists()),
      "the row owns nothing: {row:?}"
    );

    // The folder is renamed. The failed row owns no JPEG, and that is no longer a
    // reason to leave it where its source is not.
    std::fs::rename(&before, fx.s.join("example-event-d"))
      .unwrap();
    let fixed = fx.config();
    let again = kept(&fixed, &fx.db).unwrap();

    assert_eq!(
      again.dup_exact, 0,
      "not filed as a duplicate of a row this run retires"
    );
    assert_eq!(again.gone, 0, "and that row is not retired at all");
    assert_eq!(
      again.renamed, 1,
      "the failed row followed its source"
    );
    assert_eq!(
      again.wrote, 1,
      "and the photo it stands for got the JPEG it owed"
    );

    let m = Manifest::open(&fx.db).unwrap();
    assert!(m
      .get(&key(&fx, "example-event-a/a.jpg"))
      .unwrap()
      .is_none());
    let after = "example-event-d/a.jpg";
    let moved = m
      .get(&key(&fx, after))
      .unwrap()
      .expect("the row, moved and repaired");
    assert_eq!(moved.status, Status::Placed);
    assert_eq!(
      moved.sha256.as_deref(),
      Some(sha.as_str()),
      "and it is recognisably the same photo"
    );
    let written = moved.out_path.expect("a JPEG at last");
    assert!(Path::new(&written).exists(), "{written}");
    // The `rebuild --dry-run` the operator would run next has nothing to say: the
    // row is under the source's new path, and the JPEG it owns is on disk with a
    // packet inside it written from that source.
    let report = reported(&fx.config(), &fx.db);
    assert!(report.is_settled(), "{report:#?}");
  }

  /// A rename is not a re-decision, even when the row that moved has no JPEG and the
  /// path the file turned up under had no row at all.
  ///
  /// This is the one place the two rows a renamed folder leaves behind can be mixed
  /// up: the file arrives under a path the manifest has never seen, so its own row is
  /// empty, and the row that holds the answer only becomes that path's partway down
  /// [`process_one`] — after the row to re-render from has already been read. Getting
  /// it wrong asks the model about a photo whose folder settled months ago, and the
  /// answer is a folder. A hand's veto therefore walks out of `exclude/` and into
  /// `final/` on a run that never said it had decided anything.
  #[test]
  fn a_renamed_veto_is_refilled_in_the_folder_a_hand_left_it_in() {
    let fx = Fixture::new("renamed-veto");
    let before = fx.s.join("example-event-a");
    std::fs::create_dir_all(&before).unwrap();
    make_jpeg(&before.join("a.jpg"), 0);
    let cfg = fx.config();

    kept(&cfg, &fx.db).unwrap();
    move_to(
      &out_path_of(&fx, "example-event-a/a.jpg"),
      &fx.x,
    );
    kept(&cfg, &fx.db).unwrap();
    let a = key(&fx, "example-event-a/a.jpg");
    let veto = Manifest::open(&fx.db)
      .unwrap()
      .get(&a)
      .unwrap()
      .expect("the veto, read off the folder");
    assert_eq!(veto.status, Status::Excluded);
    assert_eq!(
      veto.decision.as_deref(),
      Some("keep"),
      "the disagreement that says a hand spoke"
    );

    // Reclaim the space, then rename the folder the source lives in. One run now
    // owes this photo a JPEG *and* has to work out which row owes it.
    std::fs::remove_file(veto.out_path.expect("the veto's JPEG"))
      .unwrap();
    std::fs::rename(&before, fx.s.join("example-event-d"))
      .unwrap();
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(again.renamed, 1, "the row followed its source");
    assert_eq!(again.wrote, 1, "and the JPEG it owed was written");
    assert_eq!(
      (again.keepers, again.exclusions),
      (0, 1),
      "written as the exclusion it already was, not as a fresh answer"
    );

    let after = "example-event-d/a.jpg";
    let m = Manifest::open(&fx.db).unwrap();
    let moved =
      m.get(&key(&fx, after)).unwrap().expect("the moved row");
    assert_eq!(moved.status, Status::Excluded);
    assert_eq!(
      moved.decision.as_deref(),
      Some("keep"),
      "the hand's word travelled with the row"
    );
    let written = PathBuf::from(
      moved.out_path.as_deref().expect("a JPEG at last"),
    );
    assert_eq!(
      written.parent(),
      Some(fx.x.as_path()),
      "`exclude/`, where the hand left it — a run that asked the model \
       instead of reading the row would have filed this in `final/`"
    );
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 0);
    assert!(reported(&fx.config(), &fx.db).is_settled());
  }

  /// The other direction on the same rule: a path the run cannot vouch for is not
  /// evidence of a move.
  ///
  /// A root that is unmounted, or that exists with nothing mounted on it, holds every
  /// path in it "missing" as far as this run can see. Renaming rows on that reading
  /// would move a library's records to wherever the last copy of a photo happened to
  /// be found, so an unread scan takes the proof away and the file is simply
  /// processed, the way it was before this step existed. And note what the run must
  /// *not* do either: the quiet root's row stays where it was, because the same
  /// silence that forbids the rename forbids retiring it.
  #[test]
  fn a_root_that_was_never_read_is_no_evidence_of_a_move() {
    let fx = Fixture::new("rename-blind");
    let (share, _keep) = extra_root("rename-blind-share");
    let mut cfg = fx.config();
    cfg.paths.sources = vec![fx.s.clone(), share.clone()];
    make_jpeg(&share.join("a.jpg"), 0);
    kept(&cfg, &fx.db).unwrap();

    // The share goes quiet — the mountpoint is there and nothing is on it — and the
    // same bytes turn up under the drive that is mounted.
    let bytes = std::fs::read(share.join("a.jpg")).unwrap();
    std::fs::remove_file(share.join("a.jpg")).unwrap();
    std::fs::write(fx.s.join("a.jpg"), &bytes).unwrap();

    let again = kept(&cfg, &fx.db).unwrap();
    assert_eq!(again.renamed, 0, "an unread root proves nothing");
    assert_eq!(again.gone, 0, "and it retires nothing either");
    assert_eq!(
      again.wrote + again.dup_exact,
      1,
      "the file is processed, which is what it was before rule 2 existed"
    );
    let m = Manifest::open(&fx.db).unwrap();
    let kept = m
      .get(&format!("{}/a.jpg", share.display()))
      .unwrap()
      .expect("the row under the quiet share is untouched");
    assert_eq!(kept.status, Status::Placed);
    assert!(m
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .is_some_and(|r| r.status == Status::DupExact
        || r.status == Status::Placed));
  }

  /// Where a photo's JPEG is right now, per the manifest.
  fn out_path_of(fx: &Fixture, name: &str) -> String {
    Manifest::open(&fx.db)
      .unwrap()
      .get(&key(fx, name))
      .unwrap()
      .expect("row")
      .out_path
      .expect("placed")
  }

  /// What a human does with a file manager.
  fn move_to(from: &str, dir: &Path) {
    let name = Path::new(from).file_name().unwrap();
    std::fs::rename(from, dir.join(name)).unwrap();
  }

  /// Moving a JPEG between folders is how a human overrides the model, and it
  /// has to settle *before* the run decides what needs doing: a row whose file
  /// moved looks exactly like a missing output, so getting the order wrong
  /// writes the photo a second time into the folder the row still names.
  #[test]
  fn folder_moves_drive_the_manifest() {
    let fx = Fixture::new("moves");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    assert_eq!(kept(&fx.config(), &fx.db).unwrap().wrote, 2);

    // One keeper dragged out of the library by a hand.
    move_to(&out_path_of(&fx, "b.jpg"), &fx.x);

    let again = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      again.queued, 0,
      "triaged photos must not be processed again"
    );
    assert_eq!(again.wrote, 0);

    let m = Manifest::open(&fx.db).unwrap();
    let accepted = m.get(&key(&fx, "a.jpg")).unwrap().unwrap();
    assert_eq!(accepted.status, Status::Placed);
    assert_eq!(
      accepted.decision.as_deref(),
      Some("keep"),
      "final/ means accepted"
    );
    let vetoed = m.get(&key(&fx, "b.jpg")).unwrap().unwrap();
    assert_eq!(vetoed.status, Status::Excluded);
    assert_eq!(
      vetoed.decision.as_deref(),
      Some("keep"),
      "the folder says where the photo lives now; `decision` still says who \
       spoke, which is all that tells a veto apart from an exclusion"
    );

    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(&fx.x).unwrap().count(), 1);
  }

  /// Every folder is a gesture, and the gestures are reversible: a keeper can be
  /// sent out of the library, and an exclusion undone by moving the file back
  /// where it came from. What no move changes is who spoke — `decision` keeps the
  /// last word the model said, which is the only way a later reader can tell a
  /// veto from an agreement.
  #[test]
  fn folder_moves_are_reversible() {
    let fx = Fixture::new("reverse");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();
    let a = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();

    // A keeper sent out of the library…
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    kept(&fx.config(), &fx.db).unwrap();
    let vetoed = m.get(&a).unwrap().unwrap();
    assert_eq!(vetoed.status, Status::Excluded);
    assert_eq!(
      vetoed.decision.as_deref(),
      Some("keep"),
      "out of the library, and the manifest still says who decided it"
    );

    // …and back again.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.f);
    kept(&fx.config(), &fx.db).unwrap();
    let undone = m.get(&a).unwrap().unwrap();
    assert_eq!(undone.status, Status::Placed);
    assert_eq!(undone.decision.as_deref(), Some("keep"));
    assert_eq!(std::fs::read_dir(&fx.f).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(&fx.x).unwrap().count(), 0);
  }

  /// Step 2's flip, in one folder: `exclude/` is the record of what is out, so
  /// emptying it is not a decision anybody made — it is a library missing two
  /// files. The next run writes them again, with the words and the probabilities
  /// the rows already hold, and asks the model nothing at all.
  ///
  /// One of the two exclusions is a hand's, so the refill cannot be a re-decision:
  /// a veto's row carries `keep` under an `excluded` status, and the only way to
  /// tell the two exclusions apart afterwards is that neither word moved.
  #[test]
  fn an_emptied_exclude_folder_comes_back_without_a_single_question()
  {
    let mut sc = Scenario::new();
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    sc.photo("sharp.jpg", Verdict::Say(KEEP));
    let cfg = sc.config();
    sc.run(&cfg, OFF).unwrap();
    // A hand vetoes the keeper, so both folders' rows are exclusions now.
    let out = PathBuf::from(sc.row("sharp.jpg").out_path.unwrap());
    move_to(&out.to_string_lossy(), &sc.fx.x);
    sc.run(&cfg, OFF).unwrap();
    assert_eq!(listing(&sc.fx.x).len(), 2);
    assert_eq!(listing(&sc.fx.f).len(), 0);
    let asked = sc.asked();
    let names = listing(&sc.fx.x);

    // What a person does to reclaim space, and the run that reads it back.
    for name in &names {
      std::fs::remove_file(sc.fx.x.join(name)).unwrap();
    }
    let again = sc.run(&cfg, OFF).unwrap();

    assert_eq!(again.wrote, 2, "both files are targets again");
    assert_eq!(
      sc.asked() - asked,
      0,
      "and the answers came out of the rows, which is the whole point"
    );
    assert_eq!(
      listing(&sc.fx.x),
      names,
      "the same two photos, in the same folder"
    );
    assert_eq!(sc.landed_in("blur.jpg"), "exclude");
    assert_eq!(sc.landed_in("sharp.jpg"), "exclude");
    let veto = sc.row("sharp.jpg");
    assert_eq!(
      veto.decision.as_deref(),
      Some("keep"),
      "a hand's answer is not re-derived from the probabilities behind it"
    );
    assert_eq!(
      sc.row("blur.jpg").decision.as_deref(),
      Some("exclude")
    );
    assert_eq!(
      sc.run(&cfg, OFF).unwrap().queued,
      0,
      "and the library is finished again, not waiting for another pass"
    );
  }

  /// The same flip with no model in the room, and one folder emptied while the
  /// other keeps its file: only what is missing is written, and the keeper is
  /// neither touched nor re-asked.
  #[test]
  fn a_deleted_exclusion_is_written_and_its_neighbour_left_alone() {
    let fx = Fixture::new("exclude-gone");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let first = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(first.asked, 2, "two photos, two questions");
    // A veto, and the run that reads it off the folder.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    let vetoed = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(
      vetoed.asked, 0,
      "a JPEG dragged into `exclude/` is an answer, and costs no request"
    );
    let a = key(&fx, "a.jpg");
    assert_eq!(
      Manifest::open(&fx.db)
        .unwrap()
        .get(&a)
        .unwrap()
        .unwrap()
        .status,
      Status::Excluded
    );
    let b_out = out_path_of(&fx, "b.jpg");
    let b_bytes = std::fs::read(&b_out).unwrap();

    std::fs::remove_file(out_path_of(&fx, "a.jpg")).unwrap();
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(
      again.wrote, 1,
      "one file was missing, so one was made"
    );
    assert_eq!(
      again.asked, 0,
      "and it was written out of the row. `wrote` counts a re-render and a \
       fresh decision alike, so this is the only number on the line that says \
       which"
    );
    let row =
      Manifest::open(&fx.db).unwrap().get(&a).unwrap().unwrap();
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("keep"));
    assert!(
      Path::new(&row.out_path.clone().unwrap()).exists(),
      "the exclusion is a file again"
    );
    assert!(std::fs::read_dir(&fx.f).unwrap().next().is_some());
    assert_eq!(
      std::fs::read(&b_out).unwrap(),
      b_bytes,
      "the keeper that was standing was not rewritten"
    );
  }

  /// A read reports what the folders say: the moves `ingest` would apply, the files it
  /// would re-create, and the files with no row behind them. And it writes nothing.
  ///
  /// The re-create list holds one file from each folder, because that is the claim
  /// step 2 is built on: both folders are records, so a hole in either is owed a
  /// target, and an exclusion is not "somebody emptied the folder on purpose".
  #[test]
  fn a_read_reports_what_the_folders_say() {
    let fx = Fixture::new("read");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    make_jpeg(&fx.s.join("c.jpg"), 2);
    kept(&fx.config(), &fx.db).unwrap();

    let clean = reported(&fx.config(), &fx.db);
    assert!(
      clean.is_settled(),
      "a fresh library has nothing to report"
    );

    // A veto, settled, so `a` is an exclusion with a file before the deleting starts.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    kept(&fx.config(), &fx.db).unwrap();

    // A file put in by hand that no row stands behind, one JPEG gone from each of the
    // two folders, and a third drag this read must report rather than settle.
    make_jpeg(&fx.f.join("stray.jpg"), 1); // no row: hand-copied in
    std::fs::remove_file(out_path_of(&fx, "a.jpg")).unwrap();
    std::fs::remove_file(out_path_of(&fx, "b.jpg")).unwrap();
    move_to(&out_path_of(&fx, "c.jpg"), &fx.x);

    let report = reported(&fx.config(), &fx.db);
    let mut missing = missing_of(&report);
    missing.sort();
    assert_eq!(
      missing,
      vec![key(&fx, "a.jpg"), key(&fx, "b.jpg")],
      "one hole in each folder, and the read is owed one finding apiece"
    );
    assert_eq!(
      moved_of(&report),
      vec![(key(&fx, "c.jpg"), Folder::Exclude)],
      "and the gesture that is still waiting is the third photo, not the \
       settled veto"
    );
    // The hand-copied JPEG is not an orphan: it was read, and what it said was *no
    // packet*. `orphan` is the word for a file that named a source no row stands
    // behind, and this one named nothing — so the finding says what the file said
    // rather than what the listing could only guess.
    assert_eq!(unstamped_of(&report), vec![fx.f.join("stray.jpg")]);
    assert!(orphans_of(&report).is_empty(), "{:#?}", report.findings);
    // Reading the folders must not have changed any row.
    let a = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(
      a.decision.as_deref(),
      Some("keep"),
      "a report applies nothing: the folder is vetoed, the row is untouched"
    );
  }

  /// The comparison a filename cannot make. A keeper's name carries the capture
  /// second and 32 bits of the perceptual hash, so a file swapped in by hand has
  /// to be a photo that still hashes close enough to deserve the name it was
  /// given; `sha=` is what says whether it came from the source the row hashed,
  /// and that is a claim the name can never carry.
  #[test]
  fn a_read_flags_a_file_that_disagrees_with_its_row() {
    let fx = Fixture::new("read-sha");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    kept(&fx.config(), &fx.db).unwrap();

    let clean = reported(&fx.config(), &fx.db);
    assert_eq!(
      clean.agreed, 2,
      "both keepers say what their rows say"
    );
    assert!(disagrees_of(&clean).is_empty());
    let recorded = row_sha(&fx, "a.jpg");

    // One packet rewritten to claim somebody else's bytes: the same name and the
    // same pixels, and a claim about its source the row can disprove.
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    let (lied, _) =
      provenance::restamp(&std::fs::read(&a).unwrap(), |p| {
        p.sha256 = Some("0".repeat(64))
      })
      .unwrap();
    std::fs::write(&a, &lied).unwrap();

    let report = reported(&fx.config(), &fx.db);
    let against = disagrees_of(&report);
    assert_eq!(against.len(), 1, "{:?}", against);
    assert_eq!(against[0].0, a);
    assert_eq!(against[0].1, key(&fx, "a.jpg"));
    assert_eq!(against[0].2, vec!["sha"]);
    assert_eq!(report.agreed, 1, "the other keeper still agrees");
    assert!(
      moved_of(&report).is_empty() && missing_of(&report).is_empty(),
      "the folders themselves have nothing to complain about"
    );
    assert_eq!(
      row_sha(&fx, "a.jpg"),
      recorded,
      "a read reports and never corrects"
    );
  }

  /// A gesture a file manager renumbered is a photo the report still asks about.
  ///
  /// The cheap pass opens a file whose name no row claims for one reason: to find the
  /// row it belongs to, by `sha=`. Having bought that read it has to *use* it. Skipping
  /// the comparison left a hidden photo — the one photo the pass went looking for — as
  /// the one photo nothing was asked of, and quietly under-counted `agreed`, which is
  /// the number that claims the sweep read the library rather than skipping past it.
  ///
  /// `sha=` is left truthful here on purpose: it is what finds the row. `phash=` is the
  /// lie, and it is the other claim the *old name* used to vouch for, which is exactly
  /// what a rename takes away.
  #[test]
  fn a_renamed_file_is_still_asked_where_it_came_from() {
    let fx = Fixture::new("read-renamed");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    kept(&fx.config(), &fx.db).unwrap();

    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    let (lied, _) =
      provenance::restamp(&std::fs::read(&a).unwrap(), |p| {
        p.phash = Some("f".repeat(16))
      })
      .unwrap();
    std::fs::write(&a, &lied).unwrap();

    // Both moved into `exclude/` under a *new* name, which is what a file manager
    // makes of a collision and what `photo-frame`'s hide is: the photo moves, and the
    // basename stops being how anyone finds its row.
    std::fs::rename(&a, fx.x.join("a (1).jpg")).unwrap();
    std::fs::rename(
      PathBuf::from(out_path_of(&fx, "b.jpg")),
      fx.x.join("b (1).jpg"),
    )
    .unwrap();

    let report = reported(&fx.config(), &fx.db);
    assert_eq!(
      moved_of(&report),
      vec![
        (key(&fx, "a.jpg"), Folder::Exclude),
        (key(&fx, "b.jpg"), Folder::Exclude),
      ],
      "both found by content rather than by name: {:?}",
      report.findings
    );
    let against = disagrees_of(&report);
    assert_eq!(against.len(), 1, "{:?}", against);
    assert_eq!(against[0].0, fx.x.join("a (1).jpg"));
    assert_eq!(
      against[0].2,
      vec!["phash"],
      "the renamed file was asked the same question a named one is"
    );
    assert_eq!(
      report.agreed, 1,
      "and the honest renamed file counts as read: a gesture found by content \
       is not a file the sweep skipped"
    );
  }

  /// The sha the ingest recorded for one source.
  fn row_sha(fx: &Fixture, name: &str) -> String {
    Manifest::open(&fx.db)
      .unwrap()
      .get(&key(fx, name))
      .unwrap()
      .unwrap()
      .sha256
      .expect("a placed row carries the sha of its source")
  }

  /// Which form a file is written in is told by the keys inside it and never by
  /// what config says now, so a read takes a `name`-mode keeper against the row
  /// in `name` form even in a library whose config has since moved to `plain`.
  /// Reading the file under the form it does not use would report every file in
  /// the library as swapped.
  #[test]
  fn a_read_takes_a_file_in_the_form_the_file_is_in() {
    let fx = Fixture::new("read-identity");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();

    let mut cfg = fx.config();
    cfg.output.identity = IdentityForm::Plain;
    let report = reported(&cfg, &fx.db);
    assert!(
      disagrees_of(&report).is_empty(),
      "the config moved on and the file did not, which is the design"
    );
    assert_eq!(report.agreed, 1);

    // And the same file *is* a finding when its identity really is someone
    // else's: a caption pass merges a packet, so this is what a merged-in claim
    // from the wrong source looks like.
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    let (lied, _) =
      provenance::restamp(&std::fs::read(&a).unwrap(), |p| {
        p.identity = Identity::Plain("/somewhere/else/a.jpg".into())
      })
      .unwrap();
    std::fs::write(&a, &lied).unwrap();
    let report = reported(&cfg, &fx.db);
    let against = disagrees_of(&report);
    assert_eq!(against.len(), 1);
    assert_eq!(against[0].2, vec!["source"]);
  }

  /// A file with no packet and a file that could not be read are different
  /// findings, and neither is the other: `Absent` is evidence about a photo, and
  /// `Unreadable` is evidence about the read.
  #[test]
  fn a_read_tells_an_unstamped_file_from_one_it_could_not_read() {
    let fx = Fixture::new("read-states");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    kept(&fx.config(), &fx.db).unwrap();

    // `a`: a real JPEG, ours by name and stamped by nobody.
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));
    make_jpeg(&a, 0);
    // `b`: bytes that are not a JPEG at all.
    let b = PathBuf::from(out_path_of(&fx, "b.jpg"));
    std::fs::write(&b, b"a text file wearing a photo's name")
      .unwrap();

    let report = reported(&fx.config(), &fx.db);
    assert_eq!(
      unstamped_of(&report),
      vec![a],
      "no packet, and the file said so"
    );
    let unread = unreadable_of(&report);
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].0, b);
    assert!(
      !unread[0].1.is_empty(),
      "the reason is what the operator acts on"
    );
    assert!(disagrees_of(&report).is_empty());
    assert_eq!(report.agreed, 0);
  }

  /// A failure that wrote nothing gives a rebuild nothing to compare. The source is
  /// untouched, the reason is on the row, and an error is a to-do item rather than a
  /// status a folder can hold — so the photo is absent from the report for the same
  /// reason it is absent from the library.
  #[test]
  fn a_failed_photo_with_no_file_gives_check_nothing_to_compare() {
    let fx = Fixture::new("read-error");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    // A server that is not there: the conversion succeeds and only the decision
    // fails, which used to be the case that left both a bare row and a stamped
    // JPEG in a third folder for a rebuild to have to make excuses about.
    cfg.model.url = Some("http://127.0.0.1:1".into());

    let summary = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(summary.errors, 1);
    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Error);
    assert!(
      row.sha256.is_none() && row.phash.is_none() && row.out_path.is_none(),
      "the row knows the failure and nothing else a file could also claim"
    );

    let report = reported(&cfg, &fx.db);
    assert!(report.is_settled(), "{report:#?}");
    assert_eq!(
      report.agreed, 0,
      "and nothing was asked, because there was no file to ask"
    );
  }

  /// The other shape of a failure, and the one with a file to disagree with: a run
  /// that re-asks a placed photo and cannot reach the model leaves the JPEG a previous
  /// run placed standing in `final/` under a row that calls the photo unfinished.
  ///
  /// Both halves are the design — a transient failure must not cost a photo, and a
  /// run that failed to ask must not re-decide one — so the read settles nothing
  /// here. What it may not do is report *agreement*: `ls final/` says keeper, the row
  /// says failure, and that pair is exactly the sentence the report exists to read
  /// out.
  #[test]
  fn a_failed_re_ask_reports_the_file_its_row_left_behind() {
    let fx = Fixture::new("read-unfiled");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let out = PathBuf::from(out_path_of(&fx, "a.jpg"));

    asked_under_an_older_set(&fx, "a.jpg");
    cfg.model.url = Some("http://127.0.0.1:1".into());
    let failed = run(&cfg, OFF, &fx.db).unwrap();
    assert_eq!(failed.errors, 1);
    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Error);
    assert!(out.exists(), "the photo an earlier run placed is kept");
    assert_eq!(
      row.out_path.as_deref(),
      Some(out.to_string_lossy().as_ref()),
      "and the row still owns it, which is what lets a later success clear it"
    );

    let report = reported(&cfg, &fx.db);
    assert_eq!(
      unfiled_of(&report),
      vec![(key(&fx, "a.jpg"), Folder::Final)],
      "the file says keeper and the row does not"
    );
    assert!(
      moved_of(&report).is_empty() && missing_of(&report).is_empty(),
      "and it is neither a gesture to apply nor a target to re-create: \
       {:#?}",
      report.findings
    );
    assert!(
      disagrees_of(&report).is_empty(),
      "and not a disagreement either — the file and the row agree about the photo"
    );

    // The remedy, and the only one: the next run asks again about the failed row and
    // settles it without moving the photo.
    let settled = keep_everything(&fx.config(), OFF, &fx.db).unwrap();
    assert_eq!(settled.wrote, 1);
    assert!(reported(&fx.config(), &fx.db).is_settled());
  }

  /// A `gone` row's JPEG, if it outlived the source, is a keeper no live row is
  /// standing behind: the read already calls it what it is, and neither asks the
  /// file nor counts it as looked at.
  #[test]
  fn a_retired_rows_jpeg_is_left_out_of_the_read() {
    let fx = Fixture::new("read-gone");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();
    let a = PathBuf::from(out_path_of(&fx, "a.jpg"));

    // What the source walking off the library does: the row is retired, the
    // output is left where it is.
    std::fs::remove_file(fx.s.join("a.jpg")).unwrap();
    let manifest = Manifest::open(&fx.db).unwrap();
    assert_eq!(
      manifest.mark_gone(&fx.s.to_string_lossy(), &[]).unwrap(),
      1
    );
    assert!(a.exists(), "retiring a row never deletes its JPEG");

    let report = reported(&fx.config(), &fx.db);
    assert!(disagrees_of(&report).is_empty());
    assert!(unstamped_of(&report).is_empty());
    assert!(unreadable_of(&report).is_empty());
    assert!(
      unfiled_of(&report).is_empty(),
      "a retired row's JPEG is a keeper whose source left, which adds up; \
       calling it a finding would print one line per photo on an unmounted \
       share: {:?}",
      report.findings
    );
    assert_eq!(
      report.agreed, 0,
      "nothing was asked, and `agreed` says how many files were"
    );
  }

  /// The read pulls files off one cursor, so what the threads hand back comes back
  /// ordered by timing; the sort at the end is what makes the same library print the
  /// same findings twice, which is the only way a report in a cron job is worth
  /// diffing against yesterday's.
  #[test]
  fn the_findings_come_back_in_one_order_whatever_the_threads_did() {
    let fx = Fixture::new("read-order");
    // Three keepers to put in an order. The generator only draws two distinct
    // pictures, so `[dedup].near = "keep"` is what lets a third source be placed
    // rather than filed as a burst member: this wants rows claiming files, not a
    // dedup exercise.
    let mut cfg = fx.config();
    cfg.dedup.near = NearPolicy::Keep;
    make_jpeg_sized(&fx.s.join("a.jpg"), 0, 96);
    make_jpeg_sized(&fx.s.join("b.jpg"), 1, 96);
    make_jpeg_sized(&fx.s.join("c.jpg"), 1, 100);
    kept(&cfg, &fx.db).unwrap();
    for name in ["a.jpg", "b.jpg", "c.jpg"] {
      let path = PathBuf::from(out_path_of(&fx, name));
      let (lied, _) =
        provenance::restamp(&std::fs::read(&path).unwrap(), |p| {
          p.sha256 = Some("0".repeat(64))
        })
        .unwrap();
      std::fs::write(&path, &lied).unwrap();
    }

    cfg.workers.count = Some(8);
    let once = reported(&cfg, &fx.db);
    let lines: Vec<String> =
      once.findings.iter().map(Finding::line).collect();
    let mut sorted = lines.clone();
    sorted.sort();
    assert_eq!(lines.len(), 3);
    assert_eq!(
      lines, sorted,
      "the same three findings, in an order that does not depend on the threads"
    );
    // And the same twice over: a list that changed order between runs is a list
    // nobody diffs.
    assert_eq!(
      reported(&cfg, &fx.db)
        .findings
        .iter()
        .map(Finding::line)
        .collect::<Vec<_>>(),
      lines
    );
  }

  /// A read names a row whose `status` this build cannot read, and reads the
  /// library as though it were not there.
  ///
  /// That second half is the finding's whole point, and it is what a defaulted
  /// status would have thrown away: an unreadable row read as `placed` would be
  /// weighed by `stats`, grouped by `occasions`, and — because the folders would
  /// then have an opinion to reconcile — *moved*. A row nobody can read is left
  /// for a human, and the one place a human looks is the report.
  #[test]
  fn a_read_names_a_row_whose_status_it_cannot_read() {
    let fx = Fixture::new("unreadable-row");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let unreadable = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();
    m.set_raw_status(&unreadable, "shelved");
    drop(m);

    let report = reported(&cfg, &fx.db);
    let rows = unread_rows_of(&report);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, unreadable);
    assert_eq!(rows[0].1, "shelved");
    assert!(!report.is_settled(), "a finding is a finding");
    // Nothing was moved, and nothing was claimed: the read has no row to hang
    // either answer on.
    assert!(moved_of(&report).is_empty());
    assert!(missing_of(&report).is_empty());
    // The row's own file is reported as unclaimed, which is the same truth seen
    // from the folders — and it is a true orphan here: the packet *did* name a
    // source, and the row that named it is the one nobody could read.
    assert_eq!(orphans_of(&report).len(), 1);
  }

  /// The other half of leaving such a row alone: the run still runs.
  ///
  /// Reading the row *fails*, so a `?` anywhere in the queue's construction turns
  /// one stale value into an ingest that processes nothing — every healthy photo
  /// abandoned beside the row nobody can parse, and no way to add a photo to the
  /// library until a human reaches for `sqlite3`. So the run steps over the one
  /// file, says how many it stepped over, and does the rest of the afternoon's
  /// work: the photo that arrives afterwards is the one actually at stake here.
  #[test]
  fn an_ordinary_run_leaves_an_unreadable_row_alone_and_keeps_working(
  ) {
    let fx = Fixture::new("unreadable-run");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let unreadable = key(&fx, "a.jpg");
    let m = Manifest::open(&fx.db).unwrap();
    m.set_raw_status(&unreadable, "shelved");
    drop(m);
    make_jpeg(&fx.s.join("c.jpg"), 2);

    let summary = kept(&cfg, &fx.db).unwrap();
    let m = Manifest::open(&fx.db).unwrap();
    assert!(
      m.get(&key(&fx, "c.jpg")).unwrap().is_some(),
      "the run got on with the photos it can read"
    );
    // Still `shelved`, because it was never queued: an unreadable row read as
    // "no row" would be reprocessed, and a reprocess is a fresh status written
    // over an old one — a reclassification made out of a parse failure.
    assert_eq!(
      m.unreadable_rows().unwrap(),
      vec![UnreadableRow {
        src_path: unreadable.clone(),
        status: "shelved".into()
      }]
    );
    // Counted as scanned, because the walk did see the file: a run that forgot
    // it would be one row away from recording a kept photo as gone.
    assert_eq!(summary.scanned, 3);
    assert_eq!(summary.gone, 0);
    // And the file was not re-created behind the row's back: three photos, one
    // JPEG each. A fourth would be the run answering a question only the row
    // holds the answer to.
    let jpegs: usize = [&fx.f, &fx.x]
      .iter()
      .map(|dir| std::fs::read_dir(dir).unwrap().count())
      .sum();
    assert_eq!(
      jpegs, 3,
      "one JPEG per photo, the unreadable one included"
    );
  }

  #[test]
  fn two_photos_cannot_claim_the_same_output_name() {
    let dir = TempDir::new("claim");
    let claimed = Mutex::new(HashSet::new());
    let stem = "20240714-143022_a1b2c3d4";

    let first = claim_output_name(&dir.0, stem, None, &claimed);
    std::fs::write(&first, b"x").unwrap();
    let second = claim_output_name(&dir.0, stem, None, &claimed);
    assert_ne!(first, second, "the first name is taken");
    assert_eq!(
      second.file_name().unwrap().to_string_lossy(),
      "20240714-143022_a1b2c3d4-2.jpg"
    );
    // A photo that is reprocessing itself reuses the name it already owns.
    let reused = claim_output_name(
      &dir.0,
      stem,
      Some(&first.to_string_lossy()),
      &claimed,
    );
    assert_eq!(reused, first);
  }

  /// The point of v3 step 1, end to end: the JPEG a run leaves in a folder says the
  /// same thing about its source as the row does, so the manifest is a copy of what
  /// the files say rather than the only place the facts live.
  #[test]
  fn a_placed_jpeg_carries_the_provenance_the_row_claims() {
    let fx = Fixture::new("stamped");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    kept(&fx.config(), &fx.db).unwrap();

    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    let on_disk = std::fs::read(out_path_of(&fx, "a.jpg")).unwrap();
    let prov = provenance::from_exif(&on_disk)
      .unwrap()
      .expect("the output carries a packet");
    assert_eq!(prov.sha256.as_deref(), row.sha256.as_deref());
    assert_eq!(prov.phash.as_deref(), row.phash.as_deref());
    assert_eq!(prov.taken.as_deref(), row.taken_at.as_deref());
    assert_eq!(prov.size, Some(row.size));
    assert_eq!(prov.mtime_ns, Some(row.mtime_ns));
    assert_eq!(prov.fmt.as_deref(), Some("jpeg"));
    // The packet's answers are the row's, verbatim: one fact with two readers,
    // which is what lets a rebuild classify a photo it never asked about.
    assert_eq!(prov.answers.as_deref(), row.answers.as_deref());
    // The default form: the whole source path, spelled with the canonical spelling
    // `roots()` produced — the same string `row.src_path` is, which is the whole
    // point of writing it out.
    assert_eq!(
      prov.identity,
      Identity::Plain(key(&fx, "a.jpg")),
      "the file names the source the row is keyed by, and needs nothing \
       else to do it"
    );
  }

  /// What the JPEG says about where it came from, read back off disk.
  fn prov_of(fx: &Fixture, name: &str) -> provenance::Provenance {
    let bytes = std::fs::read(out_path_of(fx, name)).unwrap();
    provenance::from_exif(&bytes)
      .unwrap()
      .expect("the output carries a packet")
  }

  /// What the config names is what `exiftool` shows, and nothing more: one form
  /// per file, chosen when the file is written.
  ///
  /// The `sha=` is asserted across both forms too, because that is the field that
  /// makes the other optional — two files written under two different ideas of
  /// identity are still provably the same photo.
  #[test]
  fn each_identity_form_reaches_the_jpeg_written_under_it() {
    let mut sha = None;
    for form in [IdentityForm::Plain, IdentityForm::None] {
      let fx = Fixture::new(&format!("identity-{}", form.as_str()));
      make_jpeg(&fx.s.join("DSC_0412.jpg"), 0);
      let mut cfg = fx.config();
      cfg.output.identity = form;
      kept(&cfg, &fx.db).unwrap();

      let prov = prov_of(&fx, "DSC_0412.jpg");
      let expected = match form {
        IdentityForm::Plain => Identity::Plain(
          fx.s.join("DSC_0412.jpg").to_string_lossy().into_owned(),
        ),
        IdentityForm::None => Identity::Content,
      };
      assert_eq!(prov.identity, expected, "`{}` mode", form.as_str());
      // Content is recorded whichever form the identity took, which is what
      // makes those forms a convenience rather than a record: two files
      // written under two different ideas of identity are the same photo.
      let this = prov.sha256.expect("`sha=` is always on");
      match sha.clone() {
        None => sha = Some(this),
        Some(first) => {
          assert_eq!(first, this, "two forms, one photo")
        }
      }
    }
  }

  /// A root spelled two ways is one root, and one path written in the file.
  ///
  /// `roots()` canonicalizes once and the walk builds every path underneath that
  /// spelling, so `--source /tmp/x/s/./../s` keys the same rows and stamps the
  /// same `src=` as the plain spelling. Re-canonicalizing a path instead of
  /// trusting `roots()` is how two runs end up disagreeing about where a photo
  /// came from on macOS, where `/var` and `/private/var` are one folder with two
  /// spellings — and with the path in the clear rather than digested, that
  /// disagreement is now visible in `exiftool` rather than hidden inside a digest
  /// that silently stops matching.
  #[test]
  fn a_root_spelled_two_ways_keys_one_row_and_stamps_one_path() {
    let fx = Fixture::new("identity-spelling");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.paths.sources =
      vec![fx.s.join(".").join("..").join(fx.s.file_name().unwrap())];
    kept(&cfg, &fx.db).unwrap();

    // The row is keyed canonically — which is what `key` above has always
    // assumed — and the file agrees with the row rather than with the flag.
    assert!(Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .is_some());
    assert_eq!(
      prov_of(&fx, "a.jpg").identity,
      Identity::Plain(key(&fx, "a.jpg"))
    );
  }

  /// Both places a folder is written get stamped, and a re-rendered exclusion is
  /// the case worth pinning: the packet comes back out of the row rather than out
  /// of a model, so a refill has to leave a file no different from the one a hand
  /// deleted — same identity, same hashes, same answers, and the same word.
  #[test]
  fn a_refilled_exclusion_is_stamped_as_the_file_it_replaced() {
    let fx = Fixture::new("stamped-refill");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    // A veto read off the folder, so the row carries `keep` under `excluded` and
    // a re-render that re-derived the word from the probabilities would be visible.
    move_to(&out_path_of(&fx, "a.jpg"), &fx.x);
    kept(&cfg, &fx.db).unwrap();
    let before = std::fs::read(out_path_of(&fx, "a.jpg")).unwrap();
    let prov_before = provenance::from_exif(&before)
      .unwrap()
      .expect("a vetoed photo keeps its packet");

    std::fs::remove_file(out_path_of(&fx, "a.jpg")).unwrap();
    assert_eq!(kept(&cfg, &fx.db).unwrap().wrote, 1);

    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "a.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(row.decision.as_deref(), Some("keep"));
    let after =
      std::fs::read(row.out_path.expect("the folder was refilled"))
        .unwrap();
    let prov_after = provenance::from_exif(&after)
      .unwrap()
      .expect("and stamped like any other file");
    assert_eq!(
      prov_after.identity, prov_before.identity,
      "the same photo, from the same source"
    );
    assert_eq!(prov_after.sha256, prov_before.sha256);
    assert_eq!(prov_after.phash, prov_before.phash);
    assert_eq!(
      prov_after.answers, prov_before.answers,
      "and the model's probabilities are the ones it wrote the first time, \
       not a fresh reading of them"
    );
    // The source's own hash is in the file, which is what makes the next run
    // recognise the photo without reading it again.
    let mut hasher = Sha256::new();
    hasher.update(&std::fs::read(fx.s.join("a.jpg")).unwrap());
    let source = provenance::hex(&hasher.finalize());
    assert_eq!(prov_after.sha256.as_deref(), Some(source.as_str()));
    assert!(reported(&cfg, &fx.db).is_settled());
  }

  /// The two rows a source and a byte-identical copy produce, in whichever order
  /// the workers reached them: one JPEG, and the duplicate folded into it.
  fn keeper_and_dup(fx: &Fixture) -> (Record, Record) {
    let m = Manifest::open(&fx.db).unwrap();
    let a = m.get(&key(fx, "a.jpg")).unwrap().expect("a row");
    let b = m.get(&key(fx, "b.jpg")).unwrap().expect("b row");
    let exact = a.status == Status::DupExact;
    let (keeper, dup) = if exact { (b, a) } else { (a, b) };
    assert_eq!(keeper.status, Status::Placed);
    assert_eq!(dup.status, Status::DupExact);
    (keeper, dup)
  }

  /// What a JPEG on disk says about the sources folded into it.
  fn names_in(out: &str) -> Vec<String> {
    provenance::from_exif(&std::fs::read(out).unwrap())
      .unwrap()
      .expect("the output carries a packet")
      .dup
  }

  /// Step 4 end to end: the JPEG a run leaves in a folder also names the copies it
  /// stands in for. A duplicate has no file, so without this its whole origin is lost
  /// the moment the manifest is, and "read the JPEGs" would leak a tenth of the
  /// library back into every run.
  #[test]
  fn a_keeper_names_the_copy_folded_into_it() {
    let fx = Fixture::new("cluster");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("b.jpg")).unwrap();

    kept(&fx.config(), &fx.db).unwrap();

    let (keeper, dup) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    let names = names_in(&out);
    assert_eq!(names.len(), 1, "one copy, one name");
    assert!(
      names[0].starts_with(dup.sha256.as_deref().unwrap()),
      "the sha leads, because it is what still matches after a rename: {}",
      names[0]
    );
    assert!(
      names[0].ends_with(&format!(";src={}", dup.src_path)),
      "the whole source path, spelled as `plain` writes it: {}",
      names[0]
    );
  }

  /// A keeper whose JPEG was deleted by hand comes back as the keeper, not as a
  /// duplicate of its own copy.
  ///
  /// This is the second outcome v3 step 6 removes, and the easier of the two to hit by
  /// accident. `load_hashes` used to key a sha by *whichever row it read last*, and
  /// duplicate rows carry a sha too — so the re-created photo could come back filed
  /// `dup_exact` of one of its own copies, a row with no file, with the two rows
  /// pointing at each other, nobody standing behind the cluster, and the photo gone
  /// from the output folders for good. `rows_for_sha` answers with the rows that have
  /// a JPEG on disk before it answers with any that do not, so the bytes are
  /// recognised as needing a keeper and get one: the cluster survives its keeper, and
  /// the pass writes the names straight back into the file that replaced it.
  #[test]
  fn a_keeper_deleted_by_hand_comes_back_owning_its_cluster() {
    let fx = Fixture::new("cluster-orphaned");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("b.jpg")).unwrap();
    kept(&fx.config(), &fx.db).unwrap();

    let (keeper, _) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    std::fs::remove_file(&out).unwrap();
    let again = kept(&fx.config(), &fx.db).unwrap();

    assert_eq!(
      again.wrote, 1,
      "the photo is re-placed rather than filed against its own copy"
    );
    assert_eq!(
      again.dup_exact, 0,
      "and no second row is written for a source that did not change"
    );

    let m = Manifest::open(&fx.db).unwrap();
    let (keeper, dup) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the new keeper's JPEG");
    assert!(
      Path::new(&out).exists(),
      "the cluster has a live file behind it again"
    );
    assert_eq!(
      m.get(&dup.src_path)
        .unwrap()
        .expect("the duplicate's row")
        .near_of
        .as_deref(),
      Some(keeper.src_path.as_str()),
      "and the surviving link still names the row that owns the file"
    );
    // The list the run wrote, read back out of the file: a keeper that came back
    // from nothing still names the source it stands for — the half of v3 step 4
    // that has to survive a keeper being lost. Named the way `plain` writes it: the
    // sha leads, so a rename still matches, and the path is the whole path.
    let names = names_in(&out);
    let sha = dup.sha256.expect("the duplicate's sha");
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(
      names[0].starts_with(&sha)
        && names[0].ends_with(&format!(";src={}", dup.src_path)),
      "the keeper names the copy folded into it: {}",
      names[0]
    );
  }

  /// The pass runs on every run, so an unchanged library has to come out of it
  /// untouched — not merely unchanged in meaning, unchanged in bytes. This is that
  /// claim end to end, from the source walk through to the splice.
  #[test]
  fn a_second_run_rewrites_no_keeper_just_to_say_the_same_thing() {
    let fx = Fixture::new("cluster-quiet");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::copy(fx.s.join("a.jpg"), fx.s.join("b.jpg")).unwrap();
    kept(&fx.config(), &fx.db).unwrap();

    let (keeper, _) = keeper_and_dup(&fx);
    let out = keeper.out_path.expect("the keeper's JPEG");
    let before = std::fs::read(&out).unwrap();

    let again = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(again.queued, 0, "nothing to process");
    assert_eq!(
      std::fs::read(&out).unwrap(),
      before,
      "and nothing rewritten to say what it already said"
    );
  }

  /// What step 2 made the rule and step 3 left standing: an exclusion whose JPEG is
  /// gone is a missing *target*, so the next run writes it again out of the row — and
  /// the reason the row holds is the floor's own words, unchanged, because re-rendering
  /// a decision does not re-make it.
  #[test]
  fn an_emptied_exclude_folder_is_refilled_by_the_same_rule() {
    let fx = Fixture::new("exclude-emptied");
    make_jpeg_sized(&fx.s.join("tiny.jpg"), 0, 40);
    let mut cfg = fx.config();
    cfg.output.min_long_side = 64;
    kept(&cfg, &fx.db).unwrap();

    for entry in std::fs::read_dir(&fx.x).unwrap().flatten() {
      std::fs::remove_file(entry.path()).unwrap();
    }
    let again = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      again.too_small, 1,
      "the folder was refilled, by the same rule"
    );
    assert_eq!(listing(&fx.x).len(), 1);

    let row = Manifest::open(&fx.db)
      .unwrap()
      .get(&key(&fx, "tiny.jpg"))
      .unwrap()
      .unwrap();
    assert_eq!(row.status, Status::Excluded);
    assert_eq!(
      row.error.as_deref(),
      Some("too small: 40x40"),
      "and the row still says what put it out, out of its own mouth rather than \
       out of a file beside the folder"
    );
  }

  /// `--dry-run` promises to touch nothing, so it cannot also require somewhere to
  /// write: pricing a run against a destination that is read-only today is a thing
  /// worth being able to do. Every folder is sealed here — the two output folders as
  /// well as their parent — because a run's writability probe is the only guard that
  /// could object, and it is the one thing a dry run is exempt from.
  #[test]
  #[cfg(unix)]
  fn a_dry_run_needs_nowhere_to_write() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("read-only-lib");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let sealed = [&fx.f, &fx.x, fx.x.parent().unwrap()];
    for dir in sealed {
      std::fs::set_permissions(dir, Permissions::from_mode(0o500))
        .unwrap();
    }

    let outcome = run(&fx.config(), DRY, &fx.db);
    // Restored before the assert, so a failed assert does not leave a folder
    // `TempDir` cannot delete behind for the next test run to trip over.
    for dir in sealed {
      std::fs::set_permissions(dir, Permissions::from_mode(0o700))
        .unwrap();
    }

    let summary = outcome.unwrap();
    assert_eq!((summary.scanned, summary.queued), (1, 1));
  }

  /// The other half of that pair: a real run finds out in the first second.
  ///
  /// Nothing else on the way catches a read-only destination. `create_dir_all` —
  /// what [`Dirs::prepare`] does — succeeds against a folder that exists and cannot
  /// be written to, which is exactly what a read-only mount point is, and a run that
  /// only fails at [`stage_output`] still asks the model about every photo in the
  /// library to end up with a summary line made of failures. Refusing before the
  /// manifest is opened is the whole claim, so it is asserted with the database.
  #[test]
  #[cfg(unix)]
  fn a_run_refuses_a_folder_it_cannot_place_photos_in() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("read-only-dest");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    std::fs::set_permissions(&fx.x, Permissions::from_mode(0o500))
      .unwrap();

    let outcome = kept(&fx.config(), &fx.db);
    // Restored before the asserts below, for the same reason as above.
    std::fs::set_permissions(&fx.x, Permissions::from_mode(0o700))
      .unwrap();

    let msg = format!(
      "{:#}",
      outcome
        .err()
        .expect("a folder that cannot receive a JPEG stops the run")
    );
    assert!(msg.contains("cannot be written to"), "{msg}");
    assert!(msg.contains(&fx.x.display().to_string()), "{msg}");
    assert!(
      !fx.db.exists(),
      "refused before the manifest is opened, not midway: {msg}"
    );
  }

  /// The case the read-only guard must *not* catch: a destination that is simply not
  /// there yet, which is every library before its first run.
  ///
  /// A folder that does not exist and a folder that refuses bytes are one `errno` to
  /// a probe and two different pieces of advice to a person. Creating is
  /// [`Dirs::prepare`]'s job and has been all along — the run below ends with both
  /// folders standing and a keeper in one of them — so what is actually being pinned
  /// here is the order of the two: create, then prove. Every other fixture makes both
  /// folders in its constructor, so the suite could not see this either way, and the
  /// first thing an operator does with `init`'s config was the one thing that failed.
  ///
  /// The folders are named two deep on purpose. A first run also has to make a parent
  /// that is missing, not merely the leaf.
  #[test]
  fn a_first_run_makes_the_folders_it_needs() {
    let fx = Fixture::without_folders("first-run");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    assert!(!fx.f.exists() && !fx.x.exists());

    let summary = kept(&fx.config(), &fx.db).unwrap();
    assert_eq!(summary.keepers, 1, "and nothing about a folder");
    for dir in [&fx.f, &fx.x] {
      assert!(dir.is_dir(), "{dir:?} should have been made");
    }
    assert_eq!(
      std::fs::read_dir(&fx.f)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "jpg"))
        .count(),
      1,
      "the keeper lands in the folder it just grew"
    );
  }

  // Thumbnails. One group rather than one test per rule scattered through the file,
  // because the rules are about a folder the rest of the suite never looks at: see
  // [`crate::thumbs`] for why each of them exists.

  /// Where this library's thumbnails belong.
  ///
  /// `expect`, because every fixture here leaves `[thumbs].on` at its default — and a
  /// test cannot claim a folder is empty without being able to say where it is.
  fn thumbs_dir(cfg: &Config) -> PathBuf {
    Dirs::resolve(cfg)
      .unwrap()
      .thumbs_dir(cfg)
      .expect("[thumbs].on is the default")
  }

  /// What `thumbs/` holds: every name beside the moment it was last written.
  ///
  /// The *pair* is the point. A name on its own cannot tell a thumbnail left alone from
  /// one re-encoded with a fresh mtime, and "nothing re-encoded the wall" is what three
  /// of these tests claim — so each winds the clocks back with [`touch`] first and then
  /// asserts the same list comes out.
  fn thumbs_listing(cfg: &Config) -> Vec<(String, SystemTime)> {
    let mut out: Vec<(String, SystemTime)> =
      std::fs::read_dir(thumbs_dir(cfg))
        .unwrap_or_else(|e| panic!("reading thumbnails: {e}"))
        .flatten()
        .map(|entry| {
          let when = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
          (entry.file_name().to_string_lossy().into_owned(), when)
        })
        .collect();
    out.sort();
    out
  }

  /// A date in 2017, for winding a thumbnail's clock back.
  fn wound() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_500_000_000)
  }

  /// The same listing with every clock set to [`wound`], so "unchanged" below means
  /// *never opened* rather than *rewritten to something that looks the same*.
  fn wound_thumbs(cfg: &Config) -> Vec<(String, SystemTime)> {
    let dir = thumbs_dir(cfg);
    for name in thumbs_listing(cfg).into_iter().map(|(n, _)| n) {
      touch(&dir.join(name), 1_500_000_000);
    }
    let listed = thumbs_listing(cfg);
    assert!(
      listed.iter().all(|(_, when)| *when == wound()),
      "the clocks did not move back, so nothing below proves anything"
    );
    listed
  }

  /// A keeper arrives with a small JPEG beside the library, under its own name.
  ///
  /// Two claims, both of them the contract with the frame: the thumbnail exists, and it
  /// is named after the *keeper* and not after the source — so a rename here carries
  /// there, and a program holding a folder listing needs nothing else to find one.
  #[test]
  fn a_keeper_arrives_with_a_thumbnail_named_after_it() {
    let fx = Fixture::new("thumb-new");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    assert_eq!(kept(&cfg, &fx.db).unwrap().keepers, 2);

    let mut expected = Vec::new();
    for src in ["a.jpg", "b.jpg"] {
      let keeper = PathBuf::from(out_path_of(&fx, src));
      let name =
        keeper.file_name().unwrap().to_string_lossy().into_owned();
      assert_ne!(
        name, src,
        "{src} keeps its own name, so this proves nothing"
      );
      let thumb = thumbs_dir(&cfg).join(&name);
      assert!(
        thumb.exists(),
        "{} owes {src} a thumbnail",
        thumb.display()
      );
      expected.push(name);
    }
    expected.sort();
    let listed: Vec<String> =
      thumbs_listing(&cfg).into_iter().map(|(n, _)| n).collect();
    assert_eq!(
      listed, expected,
      "one thumbnail per keeper, and nothing else in the folder"
    );
  }

  /// An exclusion gets a tile too.
  ///
  /// A tile belongs to the photograph, not to the verdict, so the write side makes one
  /// for every photo in the library and the pass that fills holes looks in both folders.
  /// Which folder a photo stands in is what the frame reads before it will send a tile
  /// to a client — it is not a statement about whether the cache holds one. The old rule
  /// here ("an exclusion does not get one") had the cache standing in for a decision;
  /// the decision lives in the folder, and the cache does not answer it.
  #[test]
  fn an_exclusion_gets_a_thumbnail() {
    let fx = Fixture::new("thumb-out");
    make_jpeg(&fx.s.join("keep.jpg"), 0);
    make_jpeg(&fx.s.join("blur.jpg"), 1);
    let cfg = fx.config();
    let judge = FakeJudge(|jpeg: &[u8]| {
      Ok(Answers::complete(&[(
        "blur",
        if mode_of(jpeg) == 1 { 0.95 } else { 0.02 },
      )]))
    });
    let ran = ingest(&cfg, OFF, &fx.db, Some(&judge), None).unwrap();
    assert_eq!(
      (ran.keepers, ran.exclusions),
      (1, 1),
      "one photo in and one photo out"
    );
    let listed = thumbs_listing(&cfg);
    assert_eq!(
      listed.len(),
      2,
      "one tile per photo, in whichever folder the photo landed"
    );
    let keeper_name = PathBuf::from(out_path_of(&fx, "keep.jpg"))
      .file_name()
      .unwrap()
      .to_string_lossy()
      .into_owned();
    assert!(
      listed.iter().any(|(n, _)| n == &keeper_name),
      "the keeper's tile is the one a wall of keepers draws"
    );

    // The exclusion's tile is a hole like any other, and the pass that fills holes
    // fills it: the listing it walks covers `exclude/` as well as `final/`.
    let excluded = listed
      .iter()
      .find(|(n, _)| n != &keeper_name)
      .map(|(n, _)| n.clone())
      .expect("two tiles, two photos");
    std::fs::remove_file(thumbs_dir(&cfg).join(&excluded)).unwrap();
    kept(&cfg, &fx.db).unwrap();
    assert!(
      thumbs_dir(&cfg).join(&excluded).exists(),
      "a tile deleted beside an exclusion is made again"
    );
  }

  /// A hole is filled, and then nothing is made ever again.
  ///
  /// Three runs, and the third is the point. Delete a thumbnail and the next run
  /// notices and makes one at `[thumbs].long_side`; the two after that leave the folder
  /// exactly as they found it, which is the line that proves the pass is not
  /// re-encoding the library on its way past it.
  #[test]
  fn a_deleted_thumbnail_is_made_and_the_next_run_makes_none() {
    let fx = Fixture::new("thumb-hole");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let mut cfg = fx.config();
    // 16 rather than the default 640: the fixtures are 96px and `[output].long_side`
    // is 32, so a default-sized thumbnail could only be an upscale — and the rule here
    // is a shrink. The shape of one is pinned at its real size in `thumbs::tests`.
    cfg.thumbs.long_side = 16;
    let dir = thumbs_dir(&cfg);
    kept(&cfg, &fx.db).unwrap();
    let both = thumbs_listing(&cfg);
    assert_eq!(both.len(), 2);

    // One goes away — a hand, a `rm`, a folder half-copied to a new drive.
    let gone = both[0].0.clone();
    let kept_name = both[1].0.clone();
    std::fs::remove_file(dir.join(&gone)).unwrap();
    // The other one's clock is now a fact the next three runs have to keep.
    touch(&dir.join(&kept_name), 1_500_000_000);

    let again = kept(&cfg, &fx.db).unwrap();
    assert_eq!(again.queued, 0, "the keeper was never owed anything");
    assert!(dir.join(&gone).exists(), "the thumbnail was");
    let made = image::open(dir.join(&gone)).unwrap();
    assert_eq!(
      made.width().max(made.height()),
      16,
      "fitted to [thumbs].long_side"
    );
    let survivor = thumbs_listing(&cfg)
      .into_iter()
      .find(|(n, _)| *n == kept_name)
      .expect("the untouched thumbnail");
    assert_eq!(
      survivor.1,
      wound(),
      "filling one hole did not re-encode its neighbour"
    );

    let settled = thumbs_listing(&cfg);
    assert_eq!(settled.len(), 2);
    for _ in 0..2 {
      assert_eq!(kept(&cfg, &fx.db).unwrap().queued, 0);
      assert_eq!(
        thumbs_listing(&cfg),
        settled,
        "a settled wall is not re-encoded by the pass that looks after it"
      );
    }
  }

  /// A keeper that will not decode costs its own tile, not the wall.
  ///
  /// The failure a [`crate::thumbs::Sink`] gives up on belongs to the *folder*: a
  /// share that went read-only answers the same way for the next forty thousand
  /// keepers, which is what earns one printed line and a stopped pass. A keeper that
  /// will not decode says nothing of the kind about the folder beside it — a JPEG
  /// nobody finished copying off a dying drive, a hand that dragged a raw file in and
  /// renamed it — and routed through the same arm it would have ended the pass and
  /// printed a line blaming a folder guilty of nothing. `stats` already treats an
  /// unreadable photo as one row's problem, and so does this.
  ///
  /// The fixtures run one worker, so the queue is worked in name order and this is
  /// deterministic: the unreadable keeper is the first one out of the queue, and the
  /// keeper still behind it is the proof that the pool kept going.
  #[test]
  fn a_keeper_that_will_not_decode_costs_only_itself() {
    let fx = Fixture::new("thumb-badkeeper");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let mut cfg = fx.config();
    cfg.thumbs.long_side = 16;
    kept(&cfg, &fx.db).unwrap();
    let dir = thumbs_dir(&cfg);
    std::fs::remove_dir_all(&dir).unwrap();

    // The keeper this pass will reach first, taken off the same list the pass uses
    // rather than off a guess at the naming.
    let dirs = Dirs::resolve(&cfg).unwrap();
    let first = dirs
      .jpegs()
      .into_iter()
      .filter(|(folder, _)| *folder == Folder::Final)
      .map(|(_, keeper)| keeper)
      .next()
      .expect("two keepers in final/");
    let name =
      first.file_name().unwrap().to_string_lossy().into_owned();
    std::fs::write(
      &first,
      b"half a JPEG, off a drive nobody finished",
    )
    .unwrap();

    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      1,
      "one unreadable keeper is a hole, not a reason to stop the pass"
    );
    assert!(
      !dir.join(&name).exists(),
      "the keeper that would not decode is left a hole rather than a half file"
    );
    assert_eq!(
      thumbs_listing(&cfg).len(),
      1,
      "its neighbour's thumbnail, and nothing else in the folder — no `.part` \
       either, since a keeper that fails the decode never reaches the write"
    );

    // And the hole is not permanent, and soured nothing that followed it: put a
    // readable photo back under the same name and the next pass fills it, because a
    // hole is the only state a thumbnail keeps.
    std::fs::write(&first, fixture_jpeg(2, 96)).unwrap();
    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      1,
      "a keeper fixed on disk is a hole the next run fills"
    );
    assert!(dir.join(&name).exists());
  }

  /// A folder that refuses a thumbnail is said once, stops, and takes nothing down
  /// with it.
  ///
  /// This is the branch the whole [`crate::thumbs::Sink`] exists for, so it is worth
  /// having a test, and the portable way to ask for a folder that will not take a
  /// write is a plain file standing where the folder belongs — a read-only folder is
  /// not portable, because root reads the mode bits as a suggestion. Everything the
  /// refusal touches is a cache, which is the claim below: the pass returns `Ok`
  /// rather than failing a run that could otherwise go on deciding photos, no row and
  /// no keeper moves, and the run after it asks again as if nothing had happened.
  #[test]
  fn a_folder_that_refuses_thumbnails_is_said_once_and_stops() {
    let fx = Fixture::new("thumb-refusal");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let dir = thumbs_dir(&cfg);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(
      &dir,
      b"somebody put a file where the wall belongs",
    )
    .unwrap();

    let dirs = Dirs::resolve(&cfg).unwrap();
    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      0,
      "nothing was made — and the pass said so rather than failing the run"
    );
    assert!(
      dir.is_file(),
      "the file is where it was; the pass makes a folder, it does not clear \
       somebody's way to make one"
    );

    // A library that cannot be given thumbnails is still a library: nothing is
    // re-queued on the strength of a folder that was never in the manifest, and no
    // keeper is rewritten to pay for a cache it does not owe.
    let hid = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      (hid.wrote, hid.keepers, hid.queued),
      (0, 0, 0),
      "a cache that cannot be written costs two photographs nothing"
    );

    // Out of the way, and the ordinary run fills both holes with no further ceremony:
    // the refusal left no state behind, because a cache has none to leave.
    std::fs::remove_file(&dir).unwrap();
    let settled = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      (settled.wrote, settled.keepers, settled.queued),
      (0, 0, 0),
      "and it filled them without processing a single photo"
    );
    assert_eq!(
      thumbs_listing(&cfg).len(),
      2,
      "the run after a folder that refused is just a run with two holes in it"
    );
  }

  /// `--dry-run` prices the thumbnails like it prices the captions, and touches
  /// nothing: no folder, no file, no `.part`.
  ///
  /// This is the line an operator needs before turning `[thumbs].on` on over a library
  /// they have already ingested — `thumbs: 41220 to make` is the difference between an
  /// afternoon planned and an afternoon wondering why the run is quiet.
  #[test]
  fn a_dry_run_prices_the_thumbnails_it_would_make() {
    let fx = Fixture::new("thumb-dry");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    // Empty the folder the way a first run over an existing library meets it: keepers
    // there, thumbnails nowhere.
    std::fs::remove_dir_all(thumbs_dir(&cfg)).unwrap();

    let dirs = Dirs::resolve(&cfg).unwrap();
    assert_eq!(
      thumbs::fill(&dirs, &cfg, true).unwrap(),
      2,
      "two keepers, two holes"
    );
    assert!(
      !thumbs_dir(&cfg).exists(),
      "a run that writes nothing creates nothing, folder included"
    );
    assert_eq!(
      thumbs::fill(&dirs, &cfg, true).unwrap(),
      2,
      "pricing twice costs twice the same, because nothing moved"
    );
    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      2,
      "the real run is the one that writes"
    );
    assert_eq!(
      thumbs::fill(&dirs, &cfg, false).unwrap(),
      0,
      "…and the run after it makes nothing, which is the promise"
    );
  }

  /// A packet rewrite is not a pixel change, and the wall has to be able to say so.
  ///
  /// `backfill` opens every keeper in `final/` and writes it back with one more
  /// probability in its packet — the case the plan calls load-bearing for *where the
  /// thumbnail hangs*. Hung off [`crate::provenance::write_stamped`] this pass would
  /// re-encode the whole wall to add one number, and `describe` and `cluster` would do
  /// it for a sentence and for a duplicate list. Hung off the encode, none of the three
  /// can reach a thumbnail at all, and the clocks below are the proof.
  #[test]
  fn rewriting_a_packet_leaves_the_thumbnails_alone() {
    let fx = Fixture::new("thumb-packet");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    // Both keepers now predate the question set, which is what the pass queues.
    asked_under_an_older_set(&fx, "a.jpg");
    asked_under_an_older_set(&fx, "b.jpg");
    let before = wound_thumbs(&cfg);
    assert_eq!(before.len(), 2);

    let judge = FakeJudge(|_jpeg: &[u8]| {
      Ok(Answers::complete(&[("blur", 0.02)]))
    });
    let report = backfill::run(
      &Manifest::open(&fx.db).unwrap(),
      &judge,
      decide::find("golden_hour").expect("golden_hour is a question"),
      &Vec::new(),
      1,
      false,
    )
    .unwrap();
    assert_eq!(
      report.answered, 2,
      "both keepers' JPEGs were rewritten"
    );
    assert_eq!(
      thumbs_listing(&cfg),
      before,
      "…and not one thumbnail was re-encoded with them"
    );
  }

  /// A keeper that leaves the library keeps its thumbnail.
  ///
  /// It is now a picture of a photo nobody draws, and deleting it would be work for a
  /// file nobody reads — while leaving it is the whole reason a rescue is free: drag
  /// the keeper back and its thumbnail is already right, because the bytes never
  /// changed. `stats` may count the orphans one day; nothing here should act on them.
  #[test]
  fn a_keeper_that_leaves_the_library_keeps_its_thumbnail() {
    let fx = Fixture::new("thumb-orphan");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    let keeper = PathBuf::from(out_path_of(&fx, "a.jpg"));
    let name =
      keeper.file_name().unwrap().to_string_lossy().into_owned();
    let thumb = thumbs_dir(&cfg).join(&name);
    touch(&thumb, 1_500_000_000);

    // What the frame's × does: the JPEG leaves `final/`, and its thumbnail does not.
    move_to(&keeper.to_string_lossy(), &fx.x);
    let hid = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      hid.wrote, 0,
      "the folder read already knew where the photo is"
    );
    assert_eq!(
      thumbs_listing(&cfg),
      vec![(name.clone(), wound())],
      "the orphan was neither deleted nor rewritten"
    );

    // And the rescue: the keeper comes back, and so does a tile that is already right.
    move_to(&fx.x.join(&name).to_string_lossy(), &fx.f);
    let back = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      back.wrote, 0,
      "nothing had to be made to put it back"
    );
    assert_eq!(
      thumbs_listing(&cfg),
      vec![(name, wound())],
      "the thumbnail that never left is the one the wall draws again"
    );
  }

  /// `[thumbs].on = false` writes nothing and reads nothing — and the folder is not
  /// there to read.
  ///
  /// The second half is the reason there is no `--make-thumbs` flag and no second
  /// branch to keep honest: a library that had thumbnails off for a year is a library
  /// with a folder full of holes, and filling holes is the pass that already runs at
  /// the end of every ingest, including the one with nothing queued.
  #[test]
  fn thumbnails_off_never_make_the_folder() {
    let fx = Fixture::new("thumb-off");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    let mut cfg = fx.config();
    cfg.thumbs.on = false;
    assert_eq!(kept(&cfg, &fx.db).unwrap().keepers, 1);
    let beside = fx.f.parent().unwrap().join(THUMBS);
    assert!(
      !beside.exists(),
      "a library that never turns thumbnails on is a library that never sees the \
       folder, and {} is in somebody's `ls`",
      beside.display()
    );

    // The way it happens in practice: the operator edits the key, and tonight's job is
    // the wall. Nothing is re-opened, re-decoded from source, or re-asked.
    cfg.thumbs.on = true;
    let later = kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      later.queued, 0,
      "no photo was re-opened to make them"
    );
    assert_eq!(thumbs_listing(&cfg).len(), 1);
  }

  /// The shape decision, tested: a thumbnail is not an answer about a photo, so the
  /// one command that reads every JPEG the folders hold does not see the folder.
  ///
  /// Were `thumbs` a third `Folder`, every thumbnail would be a JPEG in a verdict
  /// folder that no row claims — an orphan finding per keeper, a `rebuild --dry-run`
  /// that exits non-zero about a cache, and a recovered library with twice as many
  /// photos in it as the library has.
  #[test]
  fn a_rebuild_never_sees_the_thumbnails() {
    let fx = Fixture::new("thumb-rebuild");
    make_jpeg(&fx.s.join("a.jpg"), 0);
    make_jpeg(&fx.s.join("b.jpg"), 1);
    let cfg = fx.config();
    kept(&cfg, &fx.db).unwrap();
    assert_eq!(
      std::fs::read_dir(thumbs_dir(&cfg)).unwrap().count(),
      2,
      "the folder is standing, and full"
    );

    let report = reported(&cfg, &fx.db);
    assert!(
      report.findings.is_empty(),
      "a cache is not a finding: {:?}",
      report.findings
    );
    assert_eq!(
      thumbs_listing(&cfg).len(),
      2,
      "and a rebuild writes no thumbnails either"
    );
  }
}
