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
    /// Folder for photos that are out of the library: the model's
    /// exclusions, sure and unsure alike, plus any photo you move there
    /// yourself. Every exclusion keeps a JPEG here
    #[arg(long)]
    exclude: Option<PathBuf>,
    /// llama-server base URL running d1-2B
    #[arg(long)]
    server: Option<String>,
    /// Model name sent with each request (default: d1-2B)
    #[arg(long)]
    model: Option<String>,
    /// What a JPEG says about where it came from: plain (the whole source path —
    /// the default), or none (nothing; `sha=` is the only handle). Files already
    /// written keep whichever form they were written in until they are rewritten
    /// for a reason that already exists.
    #[arg(long)]
    identity: Option<String>,
    /// Worker threads (default: one per CPU)
    #[arg(long)]
    workers: Option<usize>,
    /// Report what would be processed without touching anything. The one run
    /// that gets by without `[model].url`: it asks nothing of anybody
    #[arg(long)]
    dry_run: bool,
  },
  /// Show manifest statistics
  Stats,
  /// Read the two folders, report where they and the rows disagree, and write the
  /// manifest to agree with them
  ///
  /// The claim the library is built on, made testable: whatever a photo's row knows is
  /// inside the photo's file, so deleting the manifest costs a read pass rather than a
  /// library. There is nothing else to hand it — no value the photos do not carry, no
  /// record beside them, no second database to read from — which is why this command
  /// takes no arguments but a folder and `--dry-run`. An existing database is renamed
  /// aside, never deleted.
  ///
  /// `--dry-run` is the report with the writing left out: the folders, the rows and
  /// the packets compared, nothing written, and a non-zero exit when they disagree.
  Rebuild {
    /// Rebuild the library at this folder instead of at `[paths]`: a restored backup,
    /// or a drive mounted somewhere else. Reads `final/` and `exclude/` beneath it,
    /// under the names `[paths]` gives them.
    #[arg(long)]
    at: Option<PathBuf>,
    /// Report what the folders say and write nothing
    #[arg(long)]
    dry_run: bool,
  },
  /// List the occasions: runs of photos that came off one camera in one
  /// afternoon, grouped from capture times rather than asked of the model, with the
  /// labels `[occasions].name` has derived for them
  Occasions {
    /// Recompute the grouping from `taken_at` before listing it. An occasion's id is
    /// its first photo, so a refresh can move one — and a label lives at an id, so
    /// a moved occasion loses it, which this command prints when it happens. With
    /// `[occasions].name` on the next `ingest` or `rebuild` names what moved; with
    /// it off nothing re-derives it, whoever wrote it.
    #[arg(long)]
    refresh: bool,
    /// Only occasions starting on or after this date: `2024`, `202406`,
    /// `2024-06-15`. An occasion is filtered by its day, so a time of day is
    /// ignored rather than guessed at.
    #[arg(long)]
    since: Option<String>,
    /// Maximum number of occasions (default 30, newest first)
    #[arg(long)]
    limit: Option<usize>,
    /// Restrict the listing to one occasion by id. The id's punctuation is
    /// flexible — `2024-06-15 18:00` is `20240615-180000`.
    #[arg(long)]
    occasion: Option<String>,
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
  /// Ask one question of the keepers a library already has, from the JPEGs in
  /// `final/`
  ///
  /// For the case where a category joined the question set after the library was
  /// built. An ordinary `ingest` settles that debt too — by re-decoding every source,
  /// re-encoding it, re-running both dedupe checks and re-asking every question, per
  /// photo. This asks the one question of the picture the library already wrote, and
  /// leaves every other probability on the row exactly where it was.
  ///
  /// Nothing moves folder: the pass writes probabilities and re-decides nothing. A
  /// keeper that owes some *other* question is still owed it, and the last line says
  /// how many are left for the next `ingest`. Resumable by design — a keeper that has
  /// the answer is not queued again — so stopping it costs the requests in flight.
  Backfill {
    /// The question to ask, named: one of the categories `stats` prints.
    #[arg(value_name = "QUESTION")]
    question: String,
    /// Re-ask keepers that already answered it, and write nothing where the model
    /// repeats itself. For running a question again after its first calibration
    /// looked wrong.
    #[arg(long)]
    all: bool,
    /// Concurrent requests (default: `[describe].workers`)
    #[arg(long)]
    workers: Option<usize>,
    /// Report the queue and what it would cost, asking nothing. The one form that
    /// gets by without `[model].url`
    #[arg(long)]
    dry_run: bool,
  },
}

/// The config the operator meant: `--config` when they named one, the XDG file
/// when they did not.
///
/// Every command but `init` starts here — which is the whole reason it is a
/// function rather than an expression repeated in seven arms. `init` is the
/// exception on purpose: it does not read that file, it makes it, so it wants
/// [`config::config_path`] on its own.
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
      // A whole path on the command line re-roots this run, which is the same
      // claim `[paths].library` makes, so the flag takes the prefix with it.
      // `with_folder_flags` spells out what the prefix was carrying first, so
      // the folder the flag did *not* name stays in its library instead of
      // becoming a bare name against the current directory — and a bare *name*
      // on a flag keeps the prefix outright, because a prefix is all a name can
      // disagree about.
      cfg = cfg.with_folder_flags(final_dir, exclude);
      if server.is_some() {
        cfg.model.url = server;
      }
      if let Some(name) = model {
        cfg.model.name = name;
      }
      // Refused here rather than at the first file, and by naming the three: this
      // is the flag someone reaches for to see where photos came from, and a typo
      // that silently kept the default would write the wrong thing into every
      // JPEG of the run.
      //
      // Echoed back because it is the one override that leaves marks on files:
      // `--identity plain` puts thirty thousand source paths into JPEGs that may
      // get mailed, and `stats` reads config rather than this flag, so otherwise
      // nothing in the scrollback says what the run actually wrote. Only on an
      // override — a default nobody chose is not worth a line of its own.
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
        // The cascade's own numbers, and only when it moved something: a renamed
        // folder is `gone 0` with this line under it where it used to be `gone 3`,
        // and the pair is the finding.
        let note = s.cascade();
        if !note.is_empty() {
          println!("cascade: {note}");
        }
        // What the folders said that the run could not settle. Every move was applied
        // and every missing JPEG re-made on the way past, so what is left is the set no
        // write driven by the rows reaches: a file no row stands behind, one with no
        // packet, one that would not open, a failed row whose JPEG outlived the run.
        // (A row whose status this build cannot read is not counted here: the run
        // already said so before the walk, with the SQL that lists them.) A run's read
        // is the cheap one — it opens a packet only when no row claims the name — so
        // this names the count and hands off to the command that opens them all, rather
        // than printing a list that is incomplete by construction.
        let left = s.folders.left();
        if !left.is_empty() {
          println!(
            "{} in the folders are not what a row says they are — `photo-collect \
             rebuild --dry-run` reads every packet and lists them",
            left.len()
          );
        }
        // Last of the lines, so the thing to *do* is the last thing on the screen,
        // and a non-zero exit so a nightly ingest says so to whatever is watching it
        // rather than to whoever reads the log tomorrow — the same reasoning
        // `rebuild --dry-run` uses about findings: a run that did not do its job does
        // not report success. Nothing is lost by stopping: the photos left in the
        // queue were never opened, so the next run starts them from nothing.
        if let Some(line) = s.stopped_line() {
          println!("{line}");
          std::process::exit(1);
        }
      }
    }
    Cmd::Rebuild { at, dry_run } => {
      let cfg = load_cfg(cli.config.as_deref())?;
      // `[occasions].name` is on for a rebuild the same way it is for a run: a
      // library read back out of its own folders names itself, rather than coming
      // back with occasions and no labels and waiting for somebody to notice the gap.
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
      // Every finding the pass left standing, one line each, in the one order the read
      // put them — file or source first, so everything said about one photo is
      // together. A report that wrote nothing shows all of it; a rebuild that wrote the
      // rows the folders describe shows only what a row cannot settle.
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
      // Non-zero so a cron job or a script can tell without parsing: a dry run that
      // found anything at all, and a run that found something no write can settle.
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
      // A `gone` row claims only that its *source* is away, so its keeper can go on
      // standing in `final/` where a file manager shows it. That is the one way this
      // library disagrees with the line above — and the count is the shape it has to
      // take, because a per-file report of retired photos would print one line per
      // photo on an unmounted drive, which is the same reason `Finding::Unfiled`
      // leaves `gone` alone.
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
      // The floor categories are read at, so a category counted here is one the
      // photo was also called by.
      if s.by_category.is_empty() {
        println!(
          "categories: none yet — nothing here has been asked the current \
           questions (`ingest` asks a library whose stored answers predate them)"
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
      // **A failure has no folder, so this is the only place one can be read.**
      // Nothing was written for the photo and its source is untouched, which is
      // what makes the row the whole record and the reason on it the thing an
      // operator acts on. Capped because a library whose model was down for a
      // week has thousands, and the point of the listing is the *reasons*, not a
      // scroll — open the original, fix the server, run again.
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
      // Only once the pass has started. Before `[describe].enabled` has ever run,
      // `0 of 33480` would read like a broken run rather than like a step nobody
      // has taken yet, and that section is off by default because of what it costs.
      let captions = m.caption_counts()?;
      if captions.described > 0 {
        println!(
          "alt text: {} of {} keepers described, {} claiming a landmark",
          captions.described, captions.keepers, captions.landmarks
        );
      }
      // Same rule as the line above: a library nobody has named yet is not a
      // broken one, so nothing is printed until a name exists. The denominator is
      // what the line is for — 400 of 412 is a library that has been named, and
      // 400 of 4900 is one whose newest imports have not been — and the names are
      // spelled as what they are, because there is no command that writes them:
      // a label comes from the categories and captions under the occasion, and
      // `[occasions].name` is the switch that pays for it.
      let names = m.name_counts()?;
      if names.named > 0 {
        println!(
          "names: {} of {} occasions named (from their own categories and \
           captions; [occasions].name)",
          names.named, names.occasions
        );
      }
      // Two separate lines because they answer two different questions: what the
      // *next* run will write, which is config, and what this library already
      // holds, which no config can tell you — a file keeps whichever form it was
      // written in until it is rewritten for a reason that already existed.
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
        // A refresh writes, so it checks the two numbers it is about to group
        // by first: a gap of zero would make every photo its own occasion and
        // the run would look successful.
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
      // Echoed back in the error either way: a `--since` that matches nothing
      // and a `--since` nobody typed have to look different, or the second one
      // reads like a bug in the listing.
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
      // An id nothing has is a typo, and saying so beats printing "no occasions"
      // at someone who asked about one specific afternoon.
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
        // Only worth suggesting when nothing has ever been grouped: if the
        // library has occasions and `--since` hid them, a refresh is advice about
        // the wrong problem.
        if list.occasions_total == 0 {
          println!(
            "`photo-collect occasions --refresh` groups what is placed now"
          );
        }
        return Ok(());
      }
      // Padded to the widest string on the page rather than to a fixed column:
      // four categories plus a ` +2` runs past any fixed width, a label is as
      // long as the words the afternoon gave it — a derived one stops at
      // `MAX_LABEL_CHARS` and one written by hand stops at nothing — and the
      // filenames are the part worth keeping lined up.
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
      // `grouped` of `placed` is the number to watch: photos that join no
      // occasion are the ones whose timestamps disagree about the timezone, or
      // that really were taken on a quiet Tuesday. The occasion count is the
      // whole library's, so a page of 30 says what it is a page of. The last
      // clause is the same shape, over the other derived fact: a library with 40
      // of 412 occasions named has had the pass run on it recently, and one with
      // 40 of 4900 has a year of imports nobody has asked about yet — which is
      // `[occasions].name`, not a flag on this command, because a listing that
      // cost a generation per row on the page would not be a listing.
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
          "`[describe].enabled = true` writes it, with the model in \
           [describe].url"
        );
        return Ok(());
      }
      for hit in &hits {
        let file = Path::new(&hit.out_path);
        // The folder the row points at, spelled as the row spells it: `final/`
        // or `exclude/` is the part that turns a match into a file you can open,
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
    Cmd::Backfill {
      question,
      all,
      workers,
      dry_run,
    } => {
      let cfg = load_cfg(cli.config.as_deref())?;
      // A question is named, not counted: the name is what `stats` prints, what a
      // JPEG's `ans=` carries, and what a config line would say. A typo is refused
      // by listing what this build actually asks, the same way a typo in
      // `exclude_categories` is.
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
      // The dry run needs no server, which is the point of asking for it before a
      // long night: nothing here re-decodes a source, so the only thing to price is
      // the number of requests.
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
      // Zero means "not set", the way `[workers].count` reads it, rather than a pool
      // of nobody: `--workers 0` used to spawn no threads and report a clean run that
      // asked nothing.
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
      // Last, because it is the line about the *next* run, and the one that says
      // whether the library is settled or merely less far behind.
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
