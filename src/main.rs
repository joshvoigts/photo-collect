use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

mod backfill;
mod cluster;
mod config;
mod decide;
mod decode;
mod describe;
mod dirs;
mod manifest;
mod model;
mod naming;
mod occasion;
mod phash;
mod pipeline;
mod progress;
mod provenance;
mod rebuild;
mod thumbs;
mod walk;

use manifest::Manifest;
use model::{Http, Writer};

#[derive(Parser)]
#[command(
  name = "photo-collect",
  version,
  about = "Convert, deduplicate, and triage a photo library with optional decision-model assistance"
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
    /// Source directory; repeat for several roots. Originals are never modified.
    #[arg(long)]
    source: Vec<PathBuf>,
    /// Flat folder for keepers
    #[arg(long = "final")]
    final_dir: Option<PathBuf>,
    /// Folder for excluded photos; each exclusion keeps a JPEG here.
    #[arg(long)]
    exclude: Option<PathBuf>,
    /// Decision API base URL (optional; photos are kept without one)
    #[arg(long)]
    server: Option<String>,
    /// Model name sent with each request (default: d1-2B)
    #[arg(long)]
    model: Option<String>,
    /// Provenance form for new JPEGs: `plain` (full source path) or `none` (hash only).
    /// Existing files keep their current form until re-encoded.
    #[arg(long)]
    identity: Option<String>,
    /// Worker threads (default: one per CPU)
    #[arg(long)]
    workers: Option<usize>,
    /// Report planned work without writing files or asking the model.
    #[arg(long)]
    dry_run: bool,
  },
  /// Show manifest statistics
  Stats,
  /// Reconcile output folders and embedded packets with the manifest.
  ///
  /// Writes rows to match the folders; an existing database is renamed aside, not deleted.
  /// `--dry-run` reports disagreements without writing and exits non-zero when found.
  Rebuild {
    /// Rebuild at another library root, such as a restored backup or remounted drive.
    #[arg(long)]
    at: Option<PathBuf>,
    /// Report what the folders say and write nothing
    #[arg(long)]
    dry_run: bool,
  },
  /// List photo groups derived from capture times and optional generated labels.
  Occasions {
    /// Regroup from capture times; report labels lost when an occasion id moves.
    #[arg(long)]
    refresh: bool,
    /// Show occasions starting on or after `2024`, `202406`, or `2024-06-15`.
    #[arg(long)]
    since: Option<String>,
    /// Maximum number of occasions (default 30, newest first)
    #[arg(long)]
    limit: Option<usize>,
    /// Show one occasion id; punctuation is flexible.
    #[arg(long)]
    occasion: Option<String>,
  },
  /// Find photos by the words in their captions — a keyword match over the alt
  /// text and the landmark, not a search over meaning
  Grep {
    /// Words that must all appear in a caption or landmark.
    #[arg(required = true)]
    terms: Vec<String>,
    /// Maximum number of rows (default 50, newest first)
    #[arg(long)]
    limit: Option<usize>,
  },
  /// Ask one question of existing keepers using their JPEGs in `final/`.
  ///
  /// Updates only that question's probabilities and never moves files. Answered keepers
  /// are skipped, so an interrupted pass resumes; other unanswered questions remain.
  Backfill {
    /// The question to ask, named: one of the categories `stats` prints.
    #[arg(value_name = "QUESTION")]
    question: String,
    /// Ask keepers that already answered; unchanged replies are not rewritten.
    #[arg(long)]
    all: bool,
    /// Concurrent requests (default: `[describe].workers`)
    #[arg(long)]
    workers: Option<usize>,
    /// Report the queue without asking the model or writing changes.
    #[arg(long)]
    dry_run: bool,
  },
}

/// Load the explicit config path or the XDG default.
fn load_cfg(config: Option<&Path>) -> Result<config::Config> {
  config::load(&config::config_path(config)?)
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
      exclude,
      server,
      model,
      identity,
      workers,
      dry_run,
    } => {
      let mut cfg = load_cfg(cli.config.as_deref())?;
      if !source.is_empty() {
        cfg.paths.sources = source;
      }
      // Preserve the untouched folder's library when a flag uses an absolute path.
      cfg = cfg.with_folder_flags(final_dir, exclude);
      if server.is_some() {
        cfg.model.url = server;
      }
      if let Some(name) = model {
        cfg.model.name = name;
      }
      // Echo overrides because they affect embedded source paths.
      if let Some(word) = identity.as_deref() {
        cfg.output.identity = word.parse()?;
        println!(
          "identity: {} (what this run writes into each JPEG)",
          cfg.output.identity.as_str()
        );
      }
      if workers.is_some() {
        cfg.workers.count = workers;
      }
      let state = config::state_path()?;
      let s =
        pipeline::run(&cfg, pipeline::Options { dry_run }, &state)?;
      if !dry_run {
        println!("{}", s.line());
        // Show source moves and cache-key updates when they occurred.
        let note = s.cascade();
        if !note.is_empty() {
          println!("cascade: {note}");
        }
        // Point to a full packet audit for folder findings the ingest pass cannot list.
        let left = s.folders.left();
        if !left.is_empty() {
          println!(
            "{} in the folders are not what a row says they are — `photo-collect \
             rebuild --dry-run` reads every packet and lists them",
            left.len()
          );
        }
        // A stopped run exits non-zero; unstarted photos remain queued for the next run.
        if let Some(line) = s.stopped_line() {
          println!("{line}");
          std::process::exit(1);
        }
      }
    }
    Cmd::Rebuild { at, dry_run } => {
      let cfg = load_cfg(cli.config.as_deref())?;
      // Rebuild also names occasions when that pass is enabled.
      let wanted = match (cfg.occasions.name, dry_run) {
        (true, false) => vec!["[occasions].name"],
        _ => Vec::new(),
      };
      let writer = Http::wanted(&cfg.describe, &wanted)?;
      let report = rebuild::run(
        &cfg,
        &config::state_path()?,
        rebuild::Options {
          at: at.as_deref(),
          dry_run,
        },
        writer.as_ref().map(|http| http as &dyn Writer),
      )?;
      // Print unresolved findings grouped by photo.
      for line in report.unresolved() {
        println!("{line}");
      }
      println!("{}", report.line());
      for note in report.pending() {
        println!("{note}");
      }
      if let Some(line) = report.agreed_line() {
        println!("{line}");
      }
      if report.is_settled() {
        println!("manifest and folders agree");
      }
      // Exit non-zero when findings remain, including in dry-run mode.
      if !report.is_settled() {
        std::process::exit(1);
      }
    }
    Cmd::Stats => {
      let cfg = load_cfg(cli.config.as_deref())?;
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
      // Retired sources may still have keeper JPEGs in the output folder.
      if s.gone_with_output > 0 {
        println!(
          "          {} of the retired ones still name a JPEG, which `placed:`, \
           `occasions` and `grep` do not count",
          s.gone_with_output
        );
      }
      if !s.by_decision.is_empty() {
        println!("decision: {}", fmt(&s.by_decision));
      }
      if s.by_category.is_empty() {
        println!(
          "categories: none yet — nothing here has been asked the current \
           questions (`ingest` asks a library whose stored answers predate them)"
        );
      } else {
        println!("categories: {}", fmt(&s.by_category));
      }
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
      // Show a bounded list of failure reasons.
      const SHOWN: usize = 10;
      let failures = m.failures()?;
      if !failures.is_empty() {
        println!("failures: {}", failures.len());
        for failure in failures.iter().take(SHOWN) {
          let why = if failure.reason.is_empty() {
            "no reason recorded"
          } else {
            failure.reason.as_str()
          };
          println!("  {}: {}", failure.src_path, why);
        }
        if failures.len() > SHOWN {
          println!(
            "  … and {} more, listed in path order",
            failures.len() - SHOWN
          );
        }
      }
      let captions = m.caption_counts()?;
      if captions.described > 0 {
        println!(
          "alt text: {} of {} keepers described, {} claiming a landmark",
          captions.described, captions.keepers, captions.landmarks
        );
      }
      let names = m.name_counts()?;
      if names.named > 0 {
        println!(
          "names: {} of {} occasions named (from their own categories and \
           captions; [occasions].name)",
          names.named, names.occasions
        );
      }
      // Distinguish the configured form from forms already embedded in files.
      println!(
        "identity: {} (what the next run writes; files already stamped keep \
         their own form)",
        cfg.output.identity.as_str()
      );
    }
    Cmd::Occasions {
      refresh,
      since,
      limit,
      occasion,
    } => {
      let cfg = load_cfg(cli.config.as_deref())?;
      let m = Manifest::open(&config::state_path()?)?;
      if refresh {
        // Validate grouping settings before refreshing.
        cfg.validate()?;
        let r = occasion::refresh(&m, &cfg.occasions)?;
        println!(
          "grouped {} photos into {} occasions · {} rows changed{}{}",
          r.photos,
          r.occasions,
          r.changed,
          occasion::offset_note(r.offset, r.agreed),
          occasion::label_note(r.dropped_labels, cfg.occasions.name)
        );
      }
      let since = since
        .as_deref()
        .map(|raw| occasion::since_filter(raw).map(|f| (raw, f)))
        .transpose()?;
      let limit = limit.unwrap_or(30);
      let listing = manifest::Listing {
        since: since.as_ref().map(|(_, f)| f.clone()),
        occasion: occasion.as_deref().map(occasion::occasion_filter),
        limit,
      };
      let list = m.occasions(&listing, cfg.model.category_min)?;
      // Distinguish an unknown id from an empty filtered listing.
      if list.occasions.is_empty() {
        if let Some(id) = &listing.occasion {
          bail!(
            "no occasion {id}: ids come from `photo-collect occasions`, and \
             a --refresh can move one when an occasion gains an earlier photo"
          );
        }
      }
      if list.occasions.is_empty() {
        println!(
          "no occasions{}: an occasion is {} placed photos with no gap over {}",
          match &since {
            Some((raw, _)) => format!(" starting {raw} or later"),
            None => String::new(),
          },
          cfg.occasions.min_photos,
          occasion::fmt_gap(cfg.occasions.gap_hours),
        );
        println!(
          "{} occasions · {} placed photos, {} of them grouped",
          list.occasions_total, list.placed, list.grouped
        );
        if list.occasions_total == 0 {
          println!(
            "`photo-collect occasions --refresh` groups what is placed now"
          );
        }
        return Ok(());
      }
      // Align columns to the widest value on this page.
      let categories: Vec<String> = list
        .occasions
        .iter()
        .map(|s| occasion::dominant(&s.categories, 4))
        .collect();
      let labels: Vec<String> =
        list.occasions.iter().map(occasion::label).collect();
      let cat_width = categories
        .iter()
        .map(|c| c.chars().count())
        .max()
        .unwrap_or(0)
        .max(12);
      let label_width =
        labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
      for (i, s) in list.occasions.iter().enumerate() {
        println!(
          "{}",
          occasion::occasion_line(
            s,
            &labels[i],
            label_width,
            &categories[i],
            cat_width
          )
        );
      }
      let names = m.name_counts()?;
      println!(
        "\n{} occasions · {} of {} placed photos grouped · gap {} · min {} photos{}{}",
        list.occasions_total,
        list.grouped,
        list.placed,
        occasion::fmt_gap(cfg.occasions.gap_hours),
        cfg.occasions.min_photos,
        if list.occasions.len() == limit {
          format!(" · newest {limit}, --limit for more")
        } else {
          String::new()
        },
        if names.named == 0 {
          String::new()
        } else {
          format!(
            " · {} of {} named ({})",
            names.named,
            names.occasions,
            if cfg.occasions.name {
              "[occasions].name is on"
            } else {
              "[occasions].name is off"
            }
          )
        }
      );
    }
    Cmd::Grep { terms, limit } => {
      let m = Manifest::open(&config::state_path()?)?;
      let limit = limit.unwrap_or(50);
      // Normalize query whitespace to match stored captions.
      let terms: Vec<String> = terms
        .iter()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !t.is_empty())
        .collect();
      if terms.is_empty() {
        bail!("give grep at least one word to look for");
      }
      let (hits, counts) = m.captions(&terms, limit)?;
      let query = terms.join(" ");
      if counts.described == 0 {
        println!(
          "nothing to match: none of the {} keepers has alt text yet",
          counts.keepers
        );
        println!(
          "`[describe].enabled = true` writes it, with the model in \
           [describe].url"
        );
        return Ok(());
      }
      for hit in &hits {
        let file = Path::new(&hit.out_path);
        let folder = file
          .parent()
          .and_then(|p| p.file_name())
          .map(|n| n.to_string_lossy().into_owned())
          .unwrap_or_default();
        let name = file
          .file_name()
          .map(|n| n.to_string_lossy().into_owned())
          .unwrap_or_default();
        // Landmarks are model-generated claims, not verified facts.
        let landmark = hit
          .landmark
          .as_deref()
          .map(|l| format!("  [{l}]"))
          .unwrap_or_default();
        println!("{folder}/{name}  {}{landmark}", hit.alt);
      }
      // The footer distinguishes this page from the library's total matches.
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
    Cmd::Backfill {
      question,
      all,
      workers,
      dry_run,
    } => {
      let cfg = load_cfg(cli.config.as_deref())?;
      // Reject unknown question ids with the available choices.
      let Some(asked) = decide::find(&question) else {
        bail!(
          "`{question}` is not a question this build asks. It asks: {}",
          decide::QUESTIONS
            .iter()
            .map(|q| q.id)
            .collect::<Vec<_>>()
            .join(" ")
        );
      };
      let m = Manifest::open(&config::state_path()?)?;
      // Preview the request count without a server.
      if dry_run {
        let p = backfill::preview(
          &m,
          asked,
          &cfg.model.exclude_categories,
          all,
        )?;
        println!(
          "{}: {} keepers queued · {} will still owe a question if it \
           finishes (nothing asked, nothing written)",
          p.question, p.queued, p.still_owed
        );
        return Ok(());
      }
      let Some(url) = cfg.model.url.as_deref() else {
        bail!(
          "backfill asks the decision model a question: set [model].url (or \
           run with --dry-run to see the queue)"
        );
      };
      let judge = Http::deciding(url, &cfg.model.name);
      let workers =
        workers.filter(|n| *n > 0).unwrap_or(cfg.describe.workers);
      let report = backfill::run(
        &m,
        &judge,
        asked,
        &cfg.model.exclude_categories,
        workers,
        all,
      )?;
      println!("{}", report.line());
      println!("{}", report.owed_line());
      if report.stopped {
        println!(
          "stopped after {} failures with nothing answered: check \
           [model].url ({url}). The library is unchanged past the keepers \
           counted above, and this command resumes from here.",
          report.failed
        );
        std::process::exit(1);
      }
    }
  }
  Ok(())
}
