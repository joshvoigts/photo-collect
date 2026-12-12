use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

mod cluster;
mod config;
mod decide;
mod decode;
mod describe;
mod export;
mod manifest;
mod model;
mod naming;
mod occasion;
mod phash;
mod pipeline;
mod provenance;
mod rebuild;
mod walk;

use decide::Answers;
use manifest::{DecisionFilter, Manifest, Record, Status};
use model::Http;
use occasion::Sweep;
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
    /// What a JPEG says about where it came from: plain (the whole source path),
    /// name (the filename in the clear, its folder as a salted digest — the
    /// default), or none. Files already written keep whichever form they were
    /// written in until they are rewritten for a reason that already exists.
    #[arg(long)]
    identity: Option<String>,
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
    /// Build the dedup index from the output folders instead of the manifest.
    ///
    /// The flag for a manifest you have stopped trusting: every entry is a source
    /// path a JPEG named about itself, so the run cannot be steered by a database
    /// that has gone wrong. Files whose packets cannot name a source — a `none`
    /// library, or a `dir=` digest with nothing mounted to resolve it — are counted
    /// and left out, which is what the printed number is for.
    #[arg(long)]
    from_files: bool,
    /// Report what would be processed without touching anything
    #[arg(long)]
    dry_run: bool,
    /// Convert and dedupe without calling the decision model
    #[arg(long)]
    no_decide: bool,
  },
  /// Show manifest statistics
  Stats {
    /// Print the library's path salt in full, to copy somewhere safer. Hidden
    /// by default on purpose: a `dir=` digest hides a path only while the salt
    /// is somewhere else, and this output is precisely what gets pasted into a
    /// bug report beside the JPEG that carries one.
    #[arg(long)]
    show_salt: bool,
  },
  /// Audit the manifest against the files on disk, and ask each JPEG whether it
  /// agrees about where it came from
  Check,
  /// Write a fresh manifest out of the JPEGs and the two records beside them
  ///
  /// The claim the library is built on, made testable: whatever a photo's row knows is
  /// inside the photo's file, or in `decisions.tsv` and `occasions.tsv`, so deleting
  /// the manifest costs a read pass rather than a library. An existing database is
  /// renamed aside, never deleted, and its `meta` rows — the path salt above all — are
  /// carried into the new one. Minting a second salt is what would orphan every `dir=`
  /// digest in the library, which is the one outcome this command is forbidden.
  Rebuild {
    /// Rebuild the library at this folder instead of at `[paths]`: a restored backup,
    /// or a drive mounted somewhere else. Reads `final/`, `review/`, `exclude/` and
    /// `errors/` beneath it, under the names `[paths]` gives them, plus the two
    /// records beside `exclude/`.
    #[arg(long)]
    from: Option<PathBuf>,
    /// The library's path salt: required for a rebuild with no existing manifest to
    /// inherit it from, and an override when there is one and it disagrees. Refused
    /// without it in the first case rather than minting one — a fresh salt turns every
    /// digest already written into a photo into one nothing resolves, and the bill for
    /// that is one read pass over every source.
    #[arg(long)]
    salt: Option<String>,
  },
  /// Write the records that live beside the photos: `decisions.tsv` and
  /// `occasions.tsv`
  ///
  /// Both are regenerated from the manifest at the end of every run anyway. This is
  /// for the case where you want the file and not a run — before a backup, or after
  /// editing config to point at another library — and it renders them through the
  /// same functions, so it cannot produce a file a run would disagree with.
  Export {
    /// Folder whose parent holds the records (default: [paths].exclude). One folder
    /// for both files: `[paths]` lets `final`, `review` and `exclude` sit on three
    /// mounts, and a record split across three is three records.
    #[arg(long)]
    exclude: Option<PathBuf>,
  },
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
    /// Restrict the listing to one session by id. Also what a write applies to:
    /// a label is only ever written to the session you are looking at. The id's
    /// punctuation is flexible — `2024-06-15 18:00` is `20240615-180000`.
    #[arg(long)]
    session: Option<String>,
    /// Name the session you are listing. The one thing in the library only a
    /// human writes; a label nobody confirmed stays in `suggested` and is
    /// displayed as a guess.
    #[arg(long)]
    name: Option<String>,
    /// Ask the description model (`[describe].url`) for a label for every session
    /// on the page that has neither a name nor a suggestion — one request each,
    /// from the categories and captions already in the database. Nothing is named
    /// by this: it fills `suggested`, and `--name` is what accepts it.
    #[arg(long)]
    suggest: bool,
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
      identity,
      workers,
      retry_errors,
      re_ask,
      describe,
      re_describe,
      dry_run,
      no_decide,
      from_files,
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
          from_files,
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
        // The cascade's own numbers, and only when it moved something: a renamed
        // folder is `gone 0` with this line under it where it used to be `gone 3`,
        // and the pair is the finding.
        let note =
          pipeline::cascade_note(s.renamed, s.retouched, s.restamped);
        if !note.is_empty() {
          println!("cascade: {note}");
        }
      }
    }
    Cmd::Check => {
      let cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      let report = pipeline::check(&cfg, &config::state_path()?)?;
      for mv in &report.audit.moves {
        println!("{:<11} {}", mv.kind.verb(), mv.out_path);
      }
      for src in &report.audit.missing {
        println!("{:<11} {}", "missing", src);
      }
      for path in &report.audit.orphans {
        println!("{:<11} {}", "orphan", path.display());
      }
      for swap in &report.origins.swaps {
        let fields = swap
          .fields
          .iter()
          .map(|f| f.as_str())
          .collect::<Vec<_>>()
          .join(" ");
        println!(
          "{:<11} {} {fields} (the row says {})",
          "swapped",
          swap.out_path.display(),
          swap.src_path
        );
      }
      for path in &report.origins.unstamped {
        println!("{:<11} {}", "unstamped", path.display());
      }
      for miss in &report.origins.unreadable {
        println!(
          "{:<11} {}: {}",
          "unreadable",
          miss.out_path.display(),
          miss.why
        );
      }
      for row in &report.unreadable_rows {
        println!(
          "{:<11} {}: status = {}",
          "unread row", row.src_path, row.status
        );
      }
      if report.is_empty() {
        println!("manifest and folders agree");
      } else {
        println!(
          "\n{} moves to apply · {} files to re-create · {} orphans · {} \
           swapped · {} unstamped · {} unreadable · {} unread rows",
          report.audit.moves.len(),
          report.audit.missing.len(),
          report.audit.orphans.len(),
          report.origins.swaps.len(),
          report.origins.unstamped.len(),
          report.origins.unreadable.len(),
          report.unreadable_rows.len(),
        );
        // A run fixes what the *folders* disagree about. It fixes nothing the
        // files disagree about — that is the sentence below, and printing both
        // remedies for a provenance-only finding would send the operator to the
        // wrong one.
        if !report.audit.is_empty() {
          println!("run `photo-collect ingest` to apply the moves and re-create the files");
        }
        if !report.origins.swaps.is_empty()
          || !report.origins.unstamped.is_empty()
        {
          println!(
            "a keeper that disagrees about its own source is not fixed by a \
             run: `exiftool -UserComment <file>` prints what the JPEG claims, \
             and `ingest --re-ask` is what writes a fresh packet from the source"
          );
        }
        if !report.unreadable_rows.is_empty() {
          // The vocabulary spelled by the type rather than here: this is the
          // same list a row is parsed against, and a remedy naming statuses
          // this build does not have would send a reader off to fix the wrong
          // thing.
          let known = Status::ALL
            .iter()
            .map(|s| format!("'{}'", s.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
          println!(
            "a row with a status this build has no name for is left alone on \
             purpose — not read, not weighed, not grouped, not retired — so \
             an ordinary run neither fixes it nor spreads it: `sqlite3 \
             <manifest>` and `select src_path, status from photos where \
             status not in ({known})` lists them all, and `rebuild` writes \
             the database again from the files beside it"
          );
        }
      }
      // The number that says the sweep read the library rather than skipping
      // past it: 0 agreed out of a 33000-photo folder is its own finding.
      if report.origins.agreed > 0 {
        println!(
          "{} files' provenance agrees with its row",
          report.origins.agreed
        );
      }
      // Non-zero so a cron job or a script can tell without parsing.
      if !report.is_empty() {
        std::process::exit(1);
      }
    }
    Cmd::Rebuild { from, salt } => {
      let cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      let report = rebuild::run(
        &cfg,
        &config::state_path()?,
        from.as_deref(),
        salt.as_deref(),
      )?;
      println!("{}", report.line());
      // What the rebuild could not do, each with the move that fixes it: an empty
      // `unnamed` is the ordinary case and prints nothing, and the preserved database
      // is printed because a recovery that silently moved the old manifest is a
      // recovery nobody trusts the second time.
      for note in report.pending() {
        println!("{note}");
      }
      if report.absent > 0 {
        println!(
          "{} files carry no provenance and have no row: they were written by a \
           build that stamped nothing, or they are not this tool's photos — \
           `ingest --re-ask` stamps the first kind",
          report.absent
        );
      }
      if report.unreadable > 0 {
        println!(
          "{} files could not be read at all and are not counted as absent: a \
           share that timed out is not a folder of unprovenanced photos. Check \
           the lines above and run this again before trusting the counts.",
          report.unreadable
        );
      }
      // The rebuild is only a proof if the thing it rebuilt agrees with the files,
      // which is what `check` costs one more pass to confirm.
      println!("`photo-collect check` to confirm the rebuilt rows against the files");
    }
    Cmd::Export { exclude } => {
      let mut cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      if exclude.is_some() {
        cfg.paths.exclude = exclude;
      }
      let m = Manifest::open(&config::state_path()?)?;
      // The same call `ingest` makes at the end of a run, so the two can never
      // render one library two ways. Quiet is not a reason for silence here: a
      // command that writes a file says where it put it and what it says, whether or
      // not the bytes changed.
      let pass = export::write(&cfg, &m)?;
      for line in pass.lines() {
        println!("{line}");
      }
    }
    Cmd::Stats { show_salt } => {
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
      // Same rule as the line above: a library nobody has named yet is not a
      // broken one, so nothing is printed until someone has. The two numbers
      // stay apart because they mean different things — one is a label somebody
      // agreed to, the other is a guess nobody has read yet.
      let named = m.name_counts()?;
      if named.named + named.suggested > 0 {
        println!(
          "names: {} occasions named, {} suggested and unconfirmed",
          named.named, named.suggested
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
      // The two values with no photo to live in, and the only two the manifest
      // holds that nothing can recompute — so both are reported here, in one
      // place someone can copy from. The salt is behind a flag rather than in
      // plain sight: its whole job is to stay out of band from the `dir=`
      // digests, and a `stats` pasted into a bug report next to the JPEG it is
      // about is both halves of the pair. `--show-salt` is deliberate instead.
      //
      // `stats` is also what gets reached for when a manifest looks wrong, so a
      // missing row is printed as a finding rather than `?`-ed: the twenty lines
      // above it are the reason someone ran it. `ingest` treats the same read as
      // fatal, because a run with no salt would write digests nothing reproduces.
      match m.library() {
        Ok(library) => {
          let salt = if show_salt {
            library.salt.clone()
          } else {
            "hidden (stats --show-salt)".into()
          };
          println!(
            "library: payload {} · path salt {salt} — neither is ever \
             regenerated and neither lives in a photo; losing the salt costs \
             one read pass over the sources, not a library",
            library.payload_version
          );
        }
        Err(error) => {
          println!("library: unreadable — {error:#}");
        }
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
      session,
      name,
      suggest,
    } => {
      let cfg =
        config::load(&config::config_path(cli.config.as_deref())?)?;
      let m = Manifest::open(&config::state_path()?)?;
      // Every flag that can be refused is refused before anything writes. The
      // order matters more than it looks: `--refresh` rewrites the whole
      // grouping, so a command that is about to reject itself should reject
      // itself rather than print a successful refresh on the way out.
      //
      // One flag writes a human's answer and the other asks a model for a
      // guess, and the point of keeping them in two columns is that you read
      // the guess before you accept it. Doing both in one command would let the
      // model name the afternoon and the human approve it sight unseen.
      if name.is_some() && suggest {
        bail!(
          "--name is a human's label and --suggest is a model's guess: run \
           them separately, so you can read the suggestion before deciding"
        );
      }
      // A suggestion costs a generation per session, so it is checked the way
      // `--describe` is — once, here, naming the key — rather than once per
      // session with a URL that goes nowhere. And the writer is built in the same
      // breath it is checked in: `--suggest` is the only thing here that speaks to
      // a model, so there is one place that decides whether there is somebody to
      // ask, and nothing downstream has to agree with it.
      let writer = if suggest {
        cfg.validate()?;
        let url = cfg.describe.url.as_deref().ok_or_else(|| {
          anyhow!(
            "--suggest needs a vision-language model: set \
             [describe].url (it is the model that can write, not the \
             [model].url that only decides)"
          )
        })?;
        Some(Http::writing(url, &cfg.describe.name))
      } else {
        None
      };
      if let Some(label) = name.as_deref().map(str::trim) {
        if label.is_empty() {
          bail!("--name wants a label: `--name \"Sample wedding\"`");
        }
      }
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
      let listing = manifest::Listing {
        since: since.as_ref().map(|(_, f)| f.clone()),
        session: session.as_deref().map(occasion::session_filter),
        limit,
      };
      let mut list = m.sessions(&listing, cfg.model.category_min)?;
      // An id nothing has is a typo, and saying so beats printing "no sessions"
      // at someone who asked about one specific afternoon.
      if list.sessions.is_empty() {
        if let Some(id) = &listing.session {
          bail!(
            "no session {id}: ids come from `photo-collect occasions`, and \
             a --refresh can move one when a session gains an earlier photo"
          );
        }
      }

      // Writes happen before the listing is printed, so what you read is the
      // state the command left behind rather than the state it started from.
      let mut wrote = false;
      if suggest {
        let pass = occasion::suggest(
          &m,
          writer.as_ref().expect("checked above"),
          &list.sessions,
          if listing.session.is_some() {
            // One session asked about by id: re-asking is the point.
            Sweep::Selected
          } else {
            Sweep::Untitled
          },
        )?;
        // Nothing asked, nothing said. An empty page still prints a footer, and
        // a `names: 0 suggested` line above it reads like a pass that ran and
        // found nothing rather than one that had nothing to do.
        if pass.written + pass.failed + pass.blind > 0 {
          println!("{}", pass.line());
        }
        wrote = pass.written > 0;
      }
      if let Some(label) = name.as_deref().map(str::trim) {
        let id = target(&list.sessions)?;
        m.set_name(&id, label)?;
        println!("{id} named: {label}");
        wrote = true;
      }
      // A session id is derived from `taken_at` and can be recomputed; a label
      // cannot be recomputed by anything, which is why it also lives in
      // `occasions.tsv` beside the photos. So the command that writes one ends by
      // rewriting that record, rather than leaving the only backup of tonight's work
      // waiting for some unrelated ingest to happen to exist.
      if wrote {
        refresh_records(&cfg, &m);
        list = m.sessions(&listing, cfg.model.category_min)?;
      }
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
      // Padded to the widest string on the page rather than to a fixed column:
      // four categories plus a ` +2` runs past any fixed width, a label is as
      // long as whoever typed it, and the filenames are the part worth keeping
      // lined up.
      let categories: Vec<String> = list
        .sessions
        .iter()
        .map(|s| dominant(&s.categories, 4))
        .collect();
      let labels: Vec<String> =
        list.sessions.iter().map(label).collect();
      let cat_width = categories
        .iter()
        .map(|c| c.chars().count())
        .max()
        .unwrap_or(0)
        .max(12);
      let label_width =
        labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
      for (i, s) in list.sessions.iter().enumerate() {
        println!(
          "{}",
          session_line(
            s,
            &labels[i],
            label_width,
            &categories[i],
            cat_width
          )
        );
      }
      // `grouped` of `placed` is the number to watch: photos that join no
      // session are the ones whose timestamps disagree about the timezone, or
      // that really were taken on a quiet Tuesday. The session count is the
      // whole library's, so a page of 30 says what it is a page of. The last
      // clause keeps the two kinds of label apart, because a library with 40
      // suggestions and no names has been guessed at, not organised.
      let named = m.name_counts()?;
      println!(
        "\n{} sessions · {} of {} placed photos grouped · gap {} · min {} photos{}{}",
        list.sessions_total,
        list.grouped,
        list.placed,
        occasion::fmt_gap(cfg.occasions.gap_hours),
        cfg.occasions.min_photos,
        if list.sessions.len() == limit {
          format!(" · newest {limit}, --limit for more")
        } else {
          String::new()
        },
        if named.named + named.suggested == 0 {
          String::new()
        } else {
          format!(
            " · {} named, {} suggested and unconfirmed",
            named.named, named.suggested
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

/// Rewrite the records beside the photos after a command that is not a run wrote one
/// of the values they hold.
///
/// A warning rather than an error, because the write the operator came for is already
/// committed: failing here would undo nothing and would bury that success under a
/// usage error, and the value is safe in the manifest either way. But not silence
/// either — `occasions.tsv` is the backup of the only thing in this database that no
/// pass can recompute, and a naming session that never reached it is unprotected until
/// some later run happens. The reason is printed as `export` named it, which matters
/// because the commonest one — `[paths].exclude` unset, so there is nowhere beside the
/// photos to write — already says which key to set.
fn refresh_records(cfg: &config::Config, m: &Manifest) {
  if let Err(e) = export::refresh(cfg, m) {
    eprintln!(
      "warning: the records beside the photos were not rewritten: \
       {e:#}"
    );
  }
}

/// One session as a line: id, how many, when it ran, what anyone has called it,
/// what the photos in it are of, and the filenames inside the folder.
///
/// The span starts at the id because the id *is* the start — the session's first
/// photo, spelled as its file was named. `MIN(taken_at)` would be the other
/// choice, and in a session that mixes EXIF stamps with mtime stamps it names a
/// time on the wrong clock, sometimes before the session began.
fn session_line(
  s: &manifest::Session,
  label: &str,
  label_width: usize,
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
    "{:<16} {:>5} photos  {:<14}  {:<label_width$}  {:<cat_width$}  {}",
    s.id,
    s.photos,
    format!("{}→{}", when(id, Some(id)), when(id, s.last.as_deref())),
    label,
    categories,
    if files.is_empty() {
      "-".to_string()
    } else {
      files
    },
  )
}

/// The session a write applies to.
///
/// It is the listing, and only when the listing is one session. That is the whole
/// safety rule for the one field in this tool that no pass can recompute: an id is
/// written when the grouper produced it and the operator is looking at it, so a
/// typo cannot put `Sample wedding` on somebody else's afternoon — the id either
/// appears on your screen or the command refuses and says what would narrow it.
fn target(sessions: &[manifest::Session]) -> Result<String> {
  match sessions {
    [only] => Ok(only.id.clone()),
    [] => bail!("nothing to name: the listing is empty"),
    many => bail!(
      "{} sessions listed: name one of them with --session <ID>, or a \
       --since that leaves a single session",
      many.len()
    ),
  }
}

/// A session's label as the listing prints it: a human's name plain, and a
/// model's suggestion with a `?` on the front.
///
/// The marker is not decoration. The difference between the two is that somebody
/// agreed to one and nobody agreed to the other, and a listing that printed them
/// identically would have the tool present its own guess as the library's history —
/// which is exactly what a screen reader, or a screenshot, cannot tell apart.
fn label(s: &manifest::Session) -> String {
  match (&s.name, &s.suggested) {
    (Some(name), _) => name.clone(),
    (None, Some(guess)) => format!("? {guess}"),
    (None, None) => String::new(),
  }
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
  /// whatever a session's categories or label happen to be.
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
      name: None,
      suggested: None,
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
    let line_a = session_line(&short, "", 0, &a, width);
    let line_b = session_line(&long, "", 0, &b, width);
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

  /// A confirmed name and a model's guess have to be told apart by the line
  /// itself: a listing that printed both plain would present the tool's own guess
  /// as the library's history, and nobody reading a pasted line could tell which
  /// one they were looking at.
  #[test]
  fn a_suggestion_is_marked_and_a_name_is_not() {
    let named = manifest::Session {
      id: "20240615-180000".into(),
      photos: 312,
      last: Some("20240615-211000".into()),
      categories: vec![("occasion".into(), 288)],
      names: vec!["20240615-180000_a1b2c3d4.jpg".into()],
      name: Some("Sample wedding".into()),
      // A session can hold both: the guess is what the model said, the name is
      // what the human chose, and the name is the one that prints.
      suggested: Some("party, backyard".into()),
    };
    assert_eq!(label(&named), "Sample wedding");
    let guessed = manifest::Session {
      name: None,
      ..named.clone()
    };
    assert_eq!(label(&guessed), "? party, backyard");
    let untitled = manifest::Session {
      name: None,
      suggested: None,
      ..named.clone()
    };
    assert_eq!(label(&untitled), "");

    // The label column is padded to the widest on the page, so a named session
    // and its unnamed neighbour still print their filenames in one column.
    let wide = "Sample wedding, 2024";
    let named_line = session_line(&named, wide, 22, "occasion", 12);
    let plain_line = session_line(&untitled, "", 22, "occasion", 12);
    assert_eq!(
      named_line.find("20240615-180000_a1b2c3d4"),
      plain_line.find("20240615-180000_a1b2c3d4"),
      "{named_line}\n{plain_line}"
    );
    assert!(named_line.contains("Sample wedding"), "{named_line}");
  }

  /// A label can only be written to the session you are looking at, which is
  /// what makes a typo incapable of filing one afternoon under another
  /// afternoon's name.
  #[test]
  fn a_write_needs_the_listing_to_be_one_session() {
    let at = |id: &str| manifest::Session {
      id: id.into(),
      photos: 5,
      last: None,
      categories: vec![],
      names: vec![],
      name: None,
      suggested: None,
    };
    assert_eq!(
      target(&[at("20240615-180000")]).unwrap(),
      "20240615-180000"
    );
    let none: Vec<manifest::Session> = Vec::new();
    assert!(target(&none).unwrap_err().to_string().contains("empty"));
    let many = vec![at("20240615-180000"), at("20240609-120233")];
    let err = target(&many).unwrap_err().to_string();
    assert!(err.contains("2 sessions listed"), "{err}");
    assert!(err.contains("--session"), "{err}");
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

/// The decision and the questions behind it, e.g. `exclude(blur)` — the shared
/// sentence, plus the two things this listing has to say when there is no decision to
/// spell out.
fn why(
  r: &Record,
  answers: Option<&Answers>,
  criteria: &decide::Criteria,
) -> String {
  decide::explain(r.decision.as_deref(), answers, criteria)
    .unwrap_or_else(|| {
      // No decision and no probabilities means the tool spoke, not the model:
      // the size floor is the only rule that does that today.
      if r.status == Status::Excluded {
        "excluded".into()
      } else {
        "?".into()
      }
    })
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
