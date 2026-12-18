//! Heartbeats for the passes that read the whole library before they have a number to
//! report: the two folders listed, their packets read, the sources walked. Each owns a
//! [`Beat`], which says nothing for the first `PACE` and one line per pace after that.
//!
//! A beat is built by the pass itself rather than handed in, so no pass can run
//! unannounced and the wording stays here rather than at three call sites.
//!
//! **A beat speaks when a thing *finishes*, which sets what it can promise.** A run
//! wedged on one `stat` that never returns — a share asleep under a folder — ticks no
//! more and so says nothing more, and its last line names the folder the pass was last
//! *in* rather than the one it stopped in. That is still the useful thing to know: it is
//! where a search starts. Closing the gap — a beat that outlives the item blocking it —
//! costs a clock of its own, which is a trade worth revisiting only if wedged runs turn
//! out to be a thing people hit.

use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long a pass may go without saying it is still going.
const PACE: Duration = Duration::from_secs(5);

/// Elapsed time: `0.4s`, `12s`, `3m41s`.
///
/// Shared rather than private to this module because the passes that do not own a
/// `Beat` — the caption pool counts its own queue and prints its own counts — have
/// the same thing to say about time, and two spellings of it in one run's output
/// reads as two different quantities.
pub(crate) fn elapsed(d: Duration) -> String {
  let secs = d.as_secs();
  if secs < 10 {
    format!("{:.1}s", d.as_secs_f64())
  } else if secs < 60 {
    format!("{secs}s")
  } else {
    format!("{}m{:02}s", secs / 60, secs % 60)
  }
}

/// A pass's heartbeat, shared by every thread of it.
pub struct Beat {
  /// The pass, as the operator reads it: `scanning`, `reading packets`.
  what: &'static str,
  /// What one thing counted is, singular, for a pass with no total: `photo`.
  unit: Option<&'static str>,
  total: Option<usize>,
  done: AtomicUsize,
  started: Instant,
  /// Next allowed line, in milliseconds since `started`. An integer because a beat is
  /// shared, and it is the handing out of the window that has to be single: the
  /// threads race on a compare-exchange and exactly one prints per pace.
  next: AtomicU64,
  /// `PACE`, except in the pacing tests.
  pace: Duration,
}

impl Beat {
  /// A beat for a pass that knows how many things it has to do.
  pub fn of_total(what: &'static str, total: usize) -> Self {
    Self::new(what, None, Some(total))
  }

  /// A beat for a pass that only learns its size as it ends: counts and names things,
  /// prints no total. `unit` is the singular — `photo`, `JPEG` — because a pass that
  /// says `1 photos` is reporting a number it does not have.
  pub fn counting(what: &'static str, unit: &'static str) -> Self {
    Self::new(what, Some(unit), None)
  }

  fn new(
    what: &'static str,
    unit: Option<&'static str>,
    total: Option<usize>,
  ) -> Self {
    Self {
      what,
      unit,
      total,
      done: AtomicUsize::new(0),
      started: Instant::now(),
      // The first window opens a pace in, so a quick pass never prints.
      next: AtomicU64::new(millis(PACE)),
      pace: PACE,
    }
  }

  /// One thing done, at `at` if the pass has a position worth naming: the folder the
  /// pass was in when it spoke, which is where an operator looks when a run goes quiet.
  /// Whether it printed is the return value the tests read; the line goes to stdout
  /// beside the report lines.
  pub fn tick(&self, at: Option<&Path>) -> bool {
    let n = self.done.fetch_add(1, Ordering::Relaxed) + 1;
    let spent = self.started.elapsed();
    let ms = millis(spent);
    let due = self.next.load(Ordering::Relaxed);
    if ms < due
      || self
        .next
        .compare_exchange(
          due,
          ms + millis(self.pace),
          Ordering::Relaxed,
          Ordering::Relaxed,
        )
        .is_err()
    {
      return false;
    }
    println!("{}", self.line(n, at, spent));
    true
  }

  /// The whole line: the pass, the folder it is in, how far it got, how long it has
  /// been at it. Spelled out here rather than inside [`Beat::tick`] so the sentence is
  /// assertable without capturing stdout — three pairs of shapes meet in it (a folder
  /// named or not, a count on its own or out of a total, seconds or minutes), and
  /// stdout is a poor place to discover that one of them came out wrong.
  fn line(
    &self,
    n: usize,
    at: Option<&Path>,
    spent: Duration,
  ) -> String {
    let progress = match (self.total, self.unit) {
      (Some(total), _) => format!("{n}/{total}"),
      (None, Some(unit)) => format!("{n} {}", counted(n, unit)),
      (None, None) => n.to_string(),
    };
    let at =
      at.map(|p| format!(" {}", p.display())).unwrap_or_default();
    format!("… {}{at} · {progress} ({})", self.what, elapsed(spent))
  }

  /// Things done, printed or not.
  #[cfg(test)]
  fn done(&self) -> usize {
    self.done.load(Ordering::Relaxed)
  }

  /// A beat whose first window is already open, for the pacing tests.
  #[cfg(test)]
  fn pacing(
    what: &'static str,
    total: Option<usize>,
    unit: Option<&'static str>,
    pace: Duration,
  ) -> Self {
    let beat = Self {
      pace,
      ..Self::new(what, unit, total)
    };
    beat.next.store(0, Ordering::Relaxed);
    beat
  }
}

fn millis(d: Duration) -> u64 {
  d.as_millis() as u64
}

/// A counted unit, agreeing with its number: `1 photo`, `12410 photos`. Both units
/// this module is given take a plain `s`, so that is the whole rule; a unit that did
/// not would arrive here already spelled for the plural case.
fn counted(n: usize, unit: &str) -> String {
  if n == 1 {
    unit.to_string()
  } else {
    format!("{unit}s")
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn elapsed_changes_shape_at_ten_seconds_and_a_minute() {
    assert_eq!(elapsed(Duration::from_millis(420)), "0.4s");
    assert_eq!(elapsed(Duration::from_secs(9)), "9.0s");
    assert_eq!(elapsed(Duration::from_secs(12)), "12s");
    assert_eq!(elapsed(Duration::from_secs(59)), "59s");
    assert_eq!(elapsed(Duration::from_secs(60)), "1m00s");
    assert_eq!(elapsed(Duration::from_secs(241)), "4m01s");
    assert_eq!(elapsed(Duration::from_secs(3725)), "62m05s");
  }

  /// The sentence, in each of the shapes the README shows. These lines are the whole
  /// user-visible surface of this module, so they are pinned here rather than left to
  /// be noticed in a terminal: a folder named or not, a count out of a total or on its
  /// own, and a unit that agrees with its own number.
  #[test]
  fn a_line_names_the_pass_then_where_it_is_then_how_far() {
    let scan = Beat::counting("scanning", "photo");
    assert_eq!(
      scan.line(
        1,
        Some(Path::new("/mnt/photos/2019/03")),
        Duration::from_secs(14)
      ),
      "… scanning /mnt/photos/2019/03 · 1 photo (14s)",
      "the first photo of a pass does not owe an `s`"
    );
    assert_eq!(
      scan.line(
        12410,
        Some(Path::new("/mnt/photos/2024/06")),
        Duration::from_secs(64)
      ),
      "… scanning /mnt/photos/2024/06 · 12410 photos (1m04s)"
    );
    // The listing names the folder it is working through, which is the whole point of
    // it: two folders, and the question is which one is slow.
    let listing = Beat::counting("listing folders", "JPEG");
    assert_eq!(
      listing.line(
        9021,
        Some(Path::new("/vol/lib/exclude")),
        Duration::from_millis(6400)
      ),
      "… listing folders /vol/lib/exclude · 9021 JPEGs (6.4s)"
    );
    // A packet read has a total and no position worth naming.
    let packets = Beat::of_total("reading packets", 33480);
    assert_eq!(
      packets.line(12400, None, Duration::from_secs(22)),
      "… reading packets · 12400/33480 (22s)"
    );
  }

  #[test]
  fn a_beat_prints_on_pace_and_not_on_every_item() {
    let beat = Beat::of_total("reading packets", 1000);
    assert!(!beat.tick(None), "a pass under one pace owes no line");
    assert!(!beat.tick(None), "nor does the second thing it did");

    let slow = Beat::pacing(
      "scanning",
      None,
      Some("photo"),
      Duration::from_millis(250),
    );
    assert!(slow.tick(None), "a beat whose window is open prints");
    assert!(!slow.tick(None), "and then holds its line for a pace");
    assert_eq!(slow.done(), 2, "counted whether or not it printed");
  }

  #[test]
  fn eight_threads_on_one_beat_do_not_print_eight_lines() {
    let beat = Beat::pacing(
      "reading packets",
      Some(400),
      None,
      Duration::from_millis(250),
    );
    std::thread::scope(|scope| {
      let printed: Vec<_> = (0..8)
        .map(|_| {
          scope.spawn(|| (0..50).filter(|_| beat.tick(None)).count())
        })
        .collect();
      let lines: usize =
        printed.into_iter().map(|h| h.join().unwrap()).sum();
      // Not exactly one: 400 items is not zero milliseconds, so a second window can
      // open legitimately mid-flight.
      assert!(
        (1..20).contains(&lines),
        "a shared beat printed {lines} lines for 400 items in one pace"
      );
    });
    assert_eq!(beat.done(), 400);
  }
}
