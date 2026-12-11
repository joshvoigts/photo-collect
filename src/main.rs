use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

mod config;
mod decide;
mod decode;
mod describe;
mod manifest;
mod naming;
mod occasion;
mod phash;
mod pipeline;
mod walk;

use decide::{Answers, Decision};
use manifest::{DecisionFilter, Manifest, Record};
use pipeline::Captions;

#[derive(Parser)]
#[command(
  name = "photo-collect",
  version,
  about = "Convert, deduplicate, and triage a photo library with a local decision model"
)]
struct Cli {
  /// Config file (default: $XDG_CONFIG_HOME/photo-collect/config.toml)
  #[arg(long, global = true)]
  config: Option<PathBuf>,

  #[command(subcommand)]
  cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
  /// Write a starter config file
  Init,
  /// Scan the source tree and process new or changed photos
  Ingest {
    /// Source directory (originals; scanned recursively, never modified).
    /// Repeat the flag for several roots
    #[arg(long)]
    source: Vec<PathBuf>,
    /// Flat folder for keepers
    #[arg(long = "final")]
    final_dir: Option<PathBuf>,
    /// Folder for photos the model was unsure about, plus undecided ones
    #[arg(long)]
    review: Option<PathBuf>,
    /// Folder for photos that are out of the library: the model's
    /// exclusions, plus any photo you move there yourself
    #[arg(long)]
    exclude: Option<PathBuf>,
    /// Folder for converted copies of photos that failed; optional
    #[arg(long)]
    errors: Option<PathBuf>,
    /// llama-server base URL running d1-2B
    #[arg(long)]
    server: Option<String>,
    /// Model name sent with each request (default: d1-2B)
    #[arg(long)]
    model: Option<String>,
    /// Worker threads (default: one per CPU)
    #[arg(long)]
    workers: Option<usize>,
    /// Re-process files that errored on a previous run
    #[arg(long)]
    retry_errors: bool,
    /// Ask the model again about photos it already decided, and overwrite what
    /// it said. This is how a new question set, or a retuned threshold, reaches
    /// a library that was ingested under the old one.
    #[arg(long)]
    re_ask: bool,
    /// Write alt text for the keepers afterwards, with the description model
    /// (`[describe].url`). Keepers only, and only the ones never described: the
    /// `alt` column is its own resume marker, so this is both the first pass over
    /// a library and the one that continues it after a kill.
    #[arg(long)]
    describe: bool,
    /// Describe every keeper, including ones already described. This is how a
    /// changed prompt reaches a library captioned under the old one; it re-pays
    /// for every caption, so it wants a reason.
    #[arg(long)]
    re_describe: bool,
    /// Report what would be processed without touching anything
    #[arg(long)]
    dry_run: bool,
    /// Convert and dedupe without calling the decision model
    #[arg(long)]
    no_decide: bool,
  },
  /// Show manifest statistics
  Stats,
  /// Audit the manifest against the files on disk
  Check,
  /// List photos awaiting human review, with the question that decided them and
  /// the categories they were given
  Review {
    /// Review folder whose contents to list (default: [paths].review)
    #[arg(long)]
    review: Option<PathBuf>,
    /// Maximum number of rows (default 50)
    #[arg(long)]
    limit: Option<usize>,
    /// Only rows with this decision: keep, review, exclude, or undecided
    #[arg(long)]
    decision: Option<String>,
  },
  /// List the occasions: runs of photos that came off one camera in one
  /// afternoon, grouped from capture times rather than asked of the model
  Occasions {
    /// Recompute the grouping from `taken_at` before listing it
    #[arg(long)]
    refresh: bool,
    /// Only sessions starting on or after this date: `2024`, `202406`,
    /// `2024-06-15`. A session is filtered by its day, so a time of day is
    /// ignored rather than guessed at.
    #[arg(long)]
    since: Option<String>,
    /// Maximum number of sessions (default 30, newest first)
    #[arg(long)]
    limit: Option<usize>,
  },
  /// Find photos by the words in their captions — a keyword match over the alt
  /// text and the landmark, not a search over meaning
  Grep {
    /// Words that must all appear in a photo's caption or landmark.
    /// Quote the phrase if you want it matched as typed.
    #[arg(required = true)]
    terms: Vec<String>,
    /// Maximum number of rows (default 50, newest first)
    #[arg(long)]
    limit: Option<usize>,
  },
}

fn main() -> Result<()> {
  let cli = Cli::parse();
  match cli.cmd {
    Cmd::Init => {
      let path = config::config_path(cli.config.as_deref())?;
      if path.exists() {
        bail!("config already exists: {}", path.display());
      }
      std::fs::write(&path, config::DEFAULT_CONFIG)
        .with_context(|| format!("writing {}", path.display()))?;
      println!("wrote {}", path.display());
      println!("edit it, then run: photo-collect ingest --dry-run");
    }
    Cmd::Ingest {
      source,
      final_dir,
      review,
      exclude,
      errors,
      server,
      model,
      workers,
      retry_errors,
      re_ask,
      describe,
      re_describe,
      dry_run,
      no_decide,
    } => {
      let mut cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      if !source.is_empty() {
        cfg.paths.sources = source;
      }
      if final_dir.is_some() {
        cfg.paths.final_dir = final_dir;
      }
      if review.is_some() {
        cfg.paths.review = review;
      }
      if exclude.is_some() {
        cfg.paths.exclude = exclude;
      }
      if errors.is_some() {
        cfg.paths.errors = errors;
      }
      if server.is_some() {
        cfg.model.url = server;
      }
      if let Some(name) = model {
        cfg.model.name = name;
      }
      if workers.is_some() {
        cfg.workers.count = workers;
      }
      let state = config::state_path()?;
      // `--re-describe` implies `--describe`: alone it cannot mean anything else,
      // and requiring both flags would only mean that the one left out decides
      // whether a whole library is re-captioned or not.
      let captions = if re_describe {
        Captions::All
      } else if describe {
        Captions::Missing
      } else {
        Captions::Off
      };
      let s = pipeline::run(
        &cfg,
        pipeline::Options {
          retry_errors,
          re_ask,
          captions,
          dry_run,
          no_decide,
        },
        &state,
      )?;
      if !dry_run {
        println!(
                    "scanned {} · queued {} · placed {} (keep {} · review {} · exclude {}) · \
                     dup_exact {} · dup_near {} · small {} · errors {} ({} jpegs kept) · gone {}{}",
                    s.scanned,
                    s.todo,
                    s.placed,
                    s.keep,
                    s.review,
                    s.exclude,
                    s.dup_exact,
                    s.dup_near,
                    s.too_small,
                    s.errors,
                    s.error_jpegs,
                    s.gone,
                    pipeline::skipped_note(s.skipped_roots),
                );
      }
    }
    Cmd::Check => {
      let cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      let report = pipeline::check(&cfg, &config::state_path()?)?;
      for mv in &report.moves {
        println!("{:<8} {}", mv.kind.verb(), mv.out_path);
      }
      for src in &report.missing {
        println!("{:<8} {}", "missing", src);
      }
      for path in &report.orphans {
        println!("{:<8} {}", "orphan", path.display());
      }
      if report.is_empty() {
        println!("manifest and folders agree");
        return Ok(());
      }
      println!(
        "\n{} moves to apply · {} files to re-create · {} orphans",
        report.moves.len(),
        report.missing.len(),
        report.orphans.len(),
      );
      println!("run `photo-collect ingest` to apply the moves and re-create the files");
      // Non-zero so a cron job or a script can tell without parsing.
      std::process::exit(1);
    }
    Cmd::Stats => {
      let cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      let m = Manifest::open(&config::state_path()?)?;
      let s = m.stats(cfg.model.category_min)?;
      let fmt = |pairs: &[(String, i64)]| {
        pairs
          .iter()
          .map(|(k, v)| format!("{k}={v}"))
          .collect::<Vec<_>>()
          .join("  ")
      };
      println!("status:   {}", fmt(&s.by_status));
      if !s.by_decision.is_empty() {
        println!("decision: {}", fmt(&s.by_decision));
      }
      // The floor categories are read at, so a category counted here is one the
      // photo was also called by.
      if s.by_category.is_empty() {
        println!(
          "categories: none yet — nothing here has been asked the current \
           questions (`ingest --re-ask` asks a library that is already placed)"
        );
      } else {
        println!("categories: {}", fmt(&s.by_category));
      }
      // Worth printing because it is the one rule that decides where a photo
      // lands, and because an empty list is a choice rather than a missing
      // setting: it should be visible that nothing is excluded by content.
      println!(
        "excluded: {}",
        if cfg.model.exclude_categories.is_empty() {
          "nothing by content — only the size floor excludes"
            .to_string()
        } else {
          cfg.model.exclude_categories.join(" ")
        }
      );
      println!("near-duplicate flagged: {}", s.near_flagged);
      println!(
        "placed: {:.1} MiB of JPEGs, from {:.1} MiB of originals",
        s.placed_out_bytes as f64 / (1024.0 * 1024.0),
        s.placed_source_bytes as f64 / (1024.0 * 1024.0),
      );
      // Only once the pass has started. Before `--describe` has ever run, `0 of
      // 33480` would read like a broken run rather than like a step nobody has
      // taken yet, and `--describe` is opt-in because of what it costs.
      let captions = m.caption_counts()?;
      if captions.described > 0 {
        println!(
          "alt text: {} of {} keepers described, {} claiming a landmark",
          captions.described, captions.keepers, captions.landmarks
        );
      }
    }
    Cmd::Review {
      review,
      limit,
      decision,
    } => {
      let mut cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      if review.is_some() {
        cfg.paths.review = review;
      }
      let review_dir = cfg.paths.review.context(
        "no review directory: set [paths].review or pass --review",
      )?;
      // `run` canonicalizes before it writes `out_path`, so match its
      // spelling or the prefix test would find nothing.
      let review_dir =
        std::fs::canonicalize(&review_dir).unwrap_or(review_dir);
      // Matched against the strings the manifest stores, so a typo fails
      // here rather than silently listing nothing.
      let filter = match decision.as_deref() {
        None => DecisionFilter::Any,
        Some("undecided") => DecisionFilter::Undecided,
        Some(d @ ("keep" | "review" | "exclude")) => {
          DecisionFilter::Is(d)
        }
        Some(other) => {
          bail!("unknown decision {other}: expected keep, review, exclude, or undecided")
        }
      };
      let m = Manifest::open(&config::state_path()?)?;
      let rows =
        m.review_list(&review_dir, limit.unwrap_or(50), filter)?;
      if rows.is_empty() {
        println!("nothing in {}", review_dir.display());
        return Ok(());
      }
      // Built once: the same criteria `ingest` used, so a listing cannot
      // explain a photo differently from the run that placed it.
      let criteria = cfg.model.criteria();
      for r in &rows {
        let name = r
          .out_path
          .as_deref()
          .map(|p| {
            Path::new(p)
              .file_name()
              .map(|n| n.to_string_lossy().into_owned())
              .unwrap_or_else(|| p.to_string())
          })
          .unwrap_or_default();
        // `error` carries why a row got no decision (a size floor, a
        // failed request), which is otherwise invisible in a folder.
        let note = r
          .error
          .as_deref()
          .map(|e| format!("  [{e}]"))
          .unwrap_or_default();
        // One read of the stored answers: the number the decision came from and
        // the names the photo was given both come out of it, so neither can
        // disagree with the folder the file is sitting in.
        let answers =
          r.answers.as_deref().and_then(Answers::from_json);
        let called = answers
          .as_ref()
          .map(|a| a.categories(cfg.model.category_min))
          .unwrap_or_default();
        println!(
          "{:<28} {:<24} {:<16} {:<24} <- {}{}",
          name,
          why(r, answers.as_ref(), &criteria),
          judged(answers.as_ref(), &criteria),
          if called.is_empty() {
            "-".into()
          } else {
            called.join(",")
          },
          r.src_path,
          note,
        );
      }
    }
    Cmd::Occasions {
      refresh,
      since,
      limit,
    } => {
      let cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      let m = Manifest::open(&config::state_path()?)?;
      if refresh {
        // A refresh writes, so it checks the two numbers it is about to group
        // by first: a gap of zero would make every photo its own session and
        // the run would look successful.
        cfg.validate()?;
        let r = occasion::refresh(&m, &cfg.occasions)?;
        println!(
          "grouped {} photos into {} sessions · {} rows changed{}",
          r.photos,
          r.sessions,
          r.changed,
          occasion::offset_note(r.offset, r.agreed)
        );
      }
      // Echoed back in the error either way: a `--since` that matches nothing
      // and a `--since` nobody typed have to look different, or the second one
      // reads like a bug in the listing.
      let since = since
        .as_deref()
        .map(|raw| occasion::since_filter(raw).map(|f| (raw, f)))
        .transpose()?;
      let limit = limit.unwrap_or(30);
      let since_arg = since.as_ref().map(|(_, f)| f.as_str());
      let list =
        m.sessions(since_arg, limit, cfg.model.category_min)?;
      if list.sessions.is_empty() {
        println!(
          "no sessions{}: a session is {} placed photos with no gap over {}",
          match &since {
            Some((raw, _)) => format!(" starting {raw} or later"),
            None => String::new(),
          },
          cfg.occasions.min_photos,
          occasion::fmt_gap(cfg.occasions.gap_hours),
        );
        println!(
          "{} sessions · {} placed photos, {} of them grouped",
          list.sessions_total, list.placed, list.grouped
        );
        // Only worth suggesting when nothing has ever been grouped: if the
        // library has sessions and `--since` hid them, a refresh is advice about
        // the wrong problem.
        if list.sessions_total == 0 {
          println!(
            "`photo-collect occasions --refresh` groups what is placed now"
          );
        }
        return Ok(());
      }
      // Padded to the widest category string on the page rather than to a fixed
      // column: four of them plus a ` +2` runs past any fixed width, and the
      // filenames are the part worth keeping lined up.
      let categories: Vec<String> = list
        .sessions
        .iter()
        .map(|s| dominant(&s.categories, 4))
        .collect();
      let cat_width = categories
        .iter()
        .map(|c| c.chars().count())
        .max()
        .unwrap_or(0)
        .max(12);
      for (s, categories) in list.sessions.iter().zip(&categories) {
        println!("{}", session_line(s, categories, cat_width));
      }
      // `grouped` of `placed` is the number to watch: photos that join no
      // session are the ones whose timestamps disagree about the timezone, or
      // that really were taken on a quiet Tuesday. The session count is the
      // whole library's, so a page of 30 says what it is a page of.
      println!(
        "\n{} sessions · {} of {} placed photos grouped · gap {} · min {} photos{}",
        list.sessions_total,
        list.grouped,
        list.placed,
        occasion::fmt_gap(cfg.occasions.gap_hours),
        cfg.occasions.min_photos,
        if list.sessions.len() == limit {
          format!(" · newest {limit}, --limit for more")
        } else {
          String::new()
        }
      );
    }
    Cmd::Grep { terms, limit } => {
      let m = Manifest::open(&config::state_path()?)?;
      let limit = limit.unwrap_or(50);
      // A caption is stored with its runs of whitespace collapsed, so a phrase
      // typed with two spaces in it would match nothing ever written. Collapse
      // the query the same way, and drop the terms that collapse to nothing so
      // `grep "  "` asks for everything rather than pretending to ask.
      let terms: Vec<String> = terms
        .iter()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !t.is_empty())
        .collect();
      if terms.is_empty() {
        bail!("give grep at least one word to look for");
      }
      let (hits, counts) = m.captions(&terms, limit)?;
      // Echoed back so a scan that found nothing can be told apart from a scan
      // nobody ran: the words typed are the whole query.
      let query = terms.join(" ");
      if counts.described == 0 {
        println!(
          "nothing to match: none of the {} keepers has alt text yet",
          counts.keepers
        );
        println!(
          "`photo-collect ingest --describe` writes it, with the model in \
           [describe].url"
        );
        return Ok(());
      }
      for hit in &hits {
        let file = Path::new(&hit.out_path);
        // The folder the row points at, spelled as the row spells it: `final/`
        // or `review/` is the part that turns a match into a file you can open,
        // and the filename alone cannot say which one it is in.
        let folder = file
          .parent()
          .and_then(|p| p.file_name())
          .map(|n| n.to_string_lossy().into_owned())
          .unwrap_or_default();
        let name = file
          .file_name()
          .map(|n| n.to_string_lossy().into_owned())
          .unwrap_or_default();
        // Brackets because it is a claim off a small model, not a fact the
        // library knows: the caption pass is exactly where a place gets a name,
        // and names are the thing small models invent.
        let landmark = hit
          .landmark
          .as_deref()
          .map(|l| format!("  [{l}]"))
          .unwrap_or_default();
        println!("{folder}/{name}  {}{landmark}", hit.alt);
      }
      // The last clause is the honest one and it stays in the output: this
      // matches the words the captioner happened to choose. Matching meaning
      // wants an embedding of `alt` scanned by cosine distance, which is the
      // shape of the perceptual-hash index and wants an embedding source this
      // build does not have.
      //
      // The number is what this page found, not what the library holds: a scan
      // capped at `--limit` cannot know the total without a second query, and a
      // footer that said "50 matched" next to a truncated page would be a guess
      // dressed as a count. `newest {limit}` is the part that says so.
      println!(
        "\n{} matches for \"{query}\" · {} of {} keepers have alt text · \
         keyword match on words, not meaning{}",
        hits.len(),
        counts.described,
        counts.keepers,
        if hits.len() == limit {
          format!(" · newest {limit}, --limit for more")
        } else {
          String::new()
        }
      );
    }
  }
  Ok(())
}

/// One session as a line: id, how many, when it ran, what the photos in it are
/// of, and the filenames inside the folder.
///
/// The span starts at the id because the id *is* the start — the session's first
/// photo, spelled as its file was named. `MIN(taken_at)` would be the other
/// choice, and in a session that mixes EXIF stamps with mtime stamps it names a
/// time on the wrong clock, sometimes before the session began.
fn session_line(
  s: &manifest::Session,
  categories: &str,
  cat_width: usize,
) -> String {
  let files = match (s.names.first(), s.names.last()) {
    (Some(first), Some(last)) if s.names.len() > 4 => {
      format!("{first} .. {last}")
    }
    _ => s.names.join(" "),
  };
  let id = s.id.as_str();
  format!(
    "{:<16} {:>5} photos  {:<14}  {:<cat_width$}  {}",
    s.id,
    s.photos,
    format!("{}→{}", when(id, Some(id)), when(id, s.last.as_deref())),
    categories,
    if files.is_empty() {
      "-".to_string()
    } else {
      files
    },
  )
}

/// `14:30` for a photo on the day its session id names, `06-16 02:10` for one
/// after midnight: a session that ran into the next day should say so rather
/// than look like it happened twice.
fn when(id: &str, taken_at: Option<&str>) -> String {
  let Some((date, time)) = taken_at.and_then(|t| t.split_once('-'))
  else {
    return "?".to_string();
  };
  let clock = match (time.get(0..2), time.get(2..4)) {
    (Some(h), Some(m)) => format!("{h}:{m}"),
    _ => "--:--".to_string(),
  };
  match (id.split('-').next(), date.get(4..6), date.get(6..8)) {
    (Some(id_date), Some(mo), Some(d)) if id_date != date => {
      format!("{mo}-{d} {clock}")
    }
    _ => clock,
  }
}

/// The session's categories, strongest first, cut where the line stops being
/// readable and the remainder counted rather than dropped.
fn dominant(categories: &[(String, i64)], max: usize) -> String {
  let head: Vec<&str> = categories
    .iter()
    .take(max)
    .map(|(id, _)| id.as_str())
    .collect();
  if head.is_empty() {
    return "no categories yet".to_string();
  }
  let rest = categories.len() - head.len();
  format!(
    "{}{}",
    head.join(","),
    if rest > 0 {
      format!(" +{rest}")
    } else {
      String::new()
    }
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_session_that_ran_past_midnight_says_so() {
    assert_eq!(
      when("20240615-230000", Some("20240615-234000")),
      "23:40"
    );
    assert_eq!(
      when("20240615-230000", Some("20240616-002000")),
      "06-16 00:20"
    );
    // A row that never got a timestamp is a hole in the span, not a crash and
    // not a silent `00:00`; a half-written one shows the gap rather than a time
    // that was never in the file.
    assert_eq!(when("20240615-230000", None), "?");
    assert_eq!(when("20240615-230000", Some("20240615")), "?");
    assert_eq!(when("20240615-230000", Some("20240615-1")), "--:--");
    // The id reads as the start of its own span, which is what the line uses it
    // for: it is the session's first photo, not a value aggregated over rows.
    assert_eq!(
      when("20240615-230000", Some("20240615-230000")),
      "23:00"
    );
  }

  /// The span starts at the id, and the filenames start in the same column
  /// whatever a session's categories happen to be called.
  #[test]
  fn a_line_starts_at_its_id_and_lines_up_with_the_next() {
    let session = |categories: &[&str]| manifest::Session {
      id: "20240615-180000".into(),
      photos: 5,
      last: Some("20240615-184000".into()),
      categories: categories
        .iter()
        .map(|c| (c.to_string(), 3))
        .collect(),
      names: vec![
        "20240615-134500.jpg".into(),
        "20240615-180000.jpg".into(),
        "20240615-182000.jpg".into(),
        "20240615-183000.jpg".into(),
        "20240615-184000.jpg".into(),
      ],
    };
    let short = session(&["portrait"]);
    let long = session(&[
      "portrait",
      "occasion",
      "food",
      "architecture",
      "urban",
    ]);
    let (a, b) = (
      dominant(&short.categories, 4),
      dominant(&long.categories, 4),
    );
    let width = a.chars().count().max(b.chars().count());
    let line_a = session_line(&short, &a, width);
    let line_b = session_line(&long, &b, width);
    // 18:00, the id's own clock — not 13:45, which is where the scanned print in
    // the same session sits and which would read as a session starting before it
    // began.
    assert!(line_a.contains("18:00→18:40"), "{line_a}");
    assert_eq!(
      line_a.find("20240615-134500"),
      line_b.find("20240615-134500"),
      "the filenames line up: {line_a}\n{line_b}"
    );
    assert!(
      line_b.contains(" +1"),
      "the fifth category is counted, not dropped: {line_b}"
    );
  }

  #[test]
  fn categories_are_cut_where_the_line_stops_being_readable() {
    let cats = |ids: &[&str]| -> Vec<(String, i64)> {
      ids.iter().map(|id| (id.to_string(), 1)).collect()
    };
    assert_eq!(dominant(&[], 4), "no categories yet");
    assert_eq!(
      dominant(&cats(&["portrait", "food"]), 4),
      "portrait,food"
    );
    assert_eq!(
      dominant(&cats(&["a", "b", "c", "d", "e", "f"]), 4),
      "a,b,c,d +2"
    );
  }
}

/// The decision and the questions behind it, e.g. `exclude(blur)`.
fn why(
  r: &Record,
  answers: Option<&Answers>,
  criteria: &decide::Criteria,
) -> String {
  let Some(decision) = r.decision.as_deref() else {
    // No decision and no probabilities means the tool spoke, not the model:
    // the size floor is the only rule that does that today.
    return if r.status == manifest::STATUS_EXCLUDED {
      "excluded".into()
    } else {
      "?".into()
    };
  };
  // A row from an older question set has probabilities for questions that no
  // longer exist. Its decision still says where the JPEG belongs, which is all
  // we can honestly show it.
  let Some(a) = answers else {
    return decision.into();
  };
  let d = match decision {
    "keep" => Decision::Keep,
    "review" => Decision::Review,
    _ => Decision::Exclude,
  };
  let fired = decide::reasons(d, a, criteria);
  if fired.is_empty() {
    decision.into()
  } else {
    format!("{decision}({})", fired.join(","))
  }
}

/// The number the decision was made on, spelled out as `blur=0.82`: the
/// strongest answer to a question the operator actually excludes, which is the
/// only number that explains where this file came to rest. A bare probability
/// would not — it would be a number off a question nobody objected to.
fn judged(
  a: Option<&Answers>,
  criteria: &decide::Criteria,
) -> String {
  match a.and_then(|a| criteria.strongest(a)) {
    Some((id, p)) => format!("{id}={p:.2}"),
    None => "-".into(),
  }
}
