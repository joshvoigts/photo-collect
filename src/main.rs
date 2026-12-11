use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

mod config;
mod decide;
mod decode;
mod manifest;
mod naming;
mod phash;
mod pipeline;
mod walk;

use decide::{Answers, Decision};
use manifest::{DecisionFilter, Manifest, Record};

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
      let s = pipeline::run(
        &cfg,
        pipeline::Options {
          retry_errors,
          re_ask,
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
  }
  Ok(())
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
