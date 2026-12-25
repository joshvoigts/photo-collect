use crate::decide::{self, Criteria};
use crate::dirs::Dirs;
use crate::provenance::{self, IdentityForm};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Deserializer};
use std::path::{Path, PathBuf};
use std::result::Result as StdResult;
use xdg::BaseDirectories;

const APP: &str = "photo-collect";
const CONFIG_FILE: &str = "config.toml";
const STATE_FILE: &str = "db.sqlite3";

/// Configuration written by `photo-collect init`.
pub const DEFAULT_CONFIG: &str = r#"# photo-collect configuration
# CLI folder flags override these paths for one run.

[paths]
# library = "/mnt/photos"  # Root for final/, exclude/, and thumbs/.
# With library set, final and exclude are folder names; without it, they are full paths.
# final = "keepers"
# exclude = "excluded"
# sources = ["/mnt/share/path/to/photos"]  # Originals; scanned recursively, never modified.

[model]
# url = "http://192.0.2.50:8080"  # Decision API; without it, new photos are kept without model-based exclusions.
# name = "d1-2B"
# exclude_categories = ["blur", "sensitive", "document", "screenshot"]
# review_lo = 0.35  # Minimum excluded probability; stored answers allow later reclassification.
# category_min = 0.5  # Minimum probability for a category when naming occasions.

[dedup]
# near = "skip"  # "skip" records duplicates; "keep" places and flags them.
# near_threshold = 6  # Hamming distance out of 64 bits.

[output]
# long_side = 2048  # Maximum long edge after resizing.
# quality = 92  # JPEG quality.
# min_long_side = 640  # Exclude smaller originals; 0 disables the floor.
# identity = "plain"  # "plain" embeds src=; "none" embeds only the content hash.
# Existing packets keep their form until a re-encode; changing identity does not rewrite them.

# [thumbs]
# on = true  # Write a small JPEG beside final/ and exclude/.
# long_side = 640  # Fit within this long edge without cropping or padding.
# quality = 72
# Existing thumbnails are not resized; remove them to regenerate with new settings.

# [workers]
# count = 8  # Omitted or 0 selects one worker per CPU.

[occasions]
# gap_hours = 4  # Maximum gap between photos in one occasion.
# min_photos = 5  # Smaller groups are not listed as occasions.
# name = false  # Generate missing labels; requires [describe].url. Existing labels are kept.

# [describe]
# enabled = false  # Write alt text and landmark hints for keepers.
# url = "http://192.0.2.50:8080"  # Vision-language API; required for captions and occasion names.
# name = "lfm-vl"
# workers = 4  # Concurrent generation requests; also bounded by the server.
# max_tokens = 2048  # Generation limit, including reasoning; truncated replies are rejected.
# A changed prompt recaptions all keepers; the new prompt is recorded only when no caption fails.
"#;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
  pub paths: Paths,
  pub model: Model,
  pub dedup: Dedup,
  pub output: Output,
  pub thumbs: Thumbs,
  pub workers: Workers,
  pub occasions: Occasions,
  pub describe: Describe,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Paths {
  /// Original roots, scanned recursively and never modified. A single path or
  /// list is accepted; all roots share one dedup index.
  #[serde(deserialize_with = "one_or_many")]
  pub sources: Vec<PathBuf>,
  /// Root for the output folders. With this set, `final` and `exclude` are
  /// folder names; absolute paths beside it are rejected. CLI folder flags may
  /// override the layout for one run.
  pub library: Option<PathBuf>,
  #[serde(rename = "final")]
  pub final_dir: Option<PathBuf>,
  /// Folder for excluded JPEGs; the manifest records why each photo was excluded.
  pub exclude: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Model {
  pub url: Option<String>,
  /// Model name sent in requests; required by llama-server.
  pub name: String,
  /// Question ids whose affirmative answers exclude a photo. Empty disables content exclusions.
  pub exclude_categories: Vec<String>,
  pub review_lo: f64,
  /// Minimum probability for a category when naming an occasion.
  pub category_min: f64,
}

/// Build one exclusion policy for placement, reconciliation, and recovery.
impl Model {
  pub fn criteria(&self) -> Criteria {
    Criteria::new(self.exclude_categories.clone(), self.review_lo)
  }
}

impl Default for Model {
  fn default() -> Self {
    Self {
      url: None,
      name: "d1-2B".into(),
      exclude_categories: decide::DEFAULT_EXCLUDE
        .iter()
        .map(|s| s.to_string())
        .collect(),
      review_lo: 0.35,
      category_min: 0.5,
    }
  }
}

/// What to do with perceptual near-duplicates (bursts, re-encodes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NearPolicy {
  /// Keep the first photo seen, record the rest in the manifest, write nothing.
  #[default]
  Skip,
  /// Process and place every photo; near-duplicates are flagged in the manifest.
  Keep,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Dedup {
  pub near: NearPolicy,
  pub near_threshold: u32,
}

impl Default for Dedup {
  fn default() -> Self {
    Self {
      near: NearPolicy::Skip,
      near_threshold: 6,
    }
  }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Output {
  pub long_side: u32,
  pub quality: u8,
  /// Exclude originals below this long-edge size; 0 disables the floor.
  pub min_long_side: u32,
  /// Source provenance form for newly written or re-encoded JPEGs.
  pub identity: provenance::IdentityForm,
}

impl Default for Output {
  fn default() -> Self {
    Self {
      long_side: 2048,
      quality: 92,
      min_long_side: 640,
      identity: IdentityForm::default(),
    }
  }
}

impl Output {
  /// Return the shared size-floor explanation for original dimensions, if excluded.
  pub fn floor_note(&self, w: u32, h: u32) -> Option<String> {
    let floor = self.min_long_side;
    (floor > 0 && w.max(h) < floor)
      .then(|| format!("too small: {w}x{h}"))
  }
}

/// Settings for refillable thumbnail JPEGs beside the output folders.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Thumbs {
  /// Whether thumbnails are written and refilled.
  pub on: bool,
  /// Maximum thumbnail long edge, fitted without cropping or padding.
  pub long_side: u32,
  /// Thumbnail JPEG quality.
  pub quality: u8,
}

impl Default for Thumbs {
  fn default() -> Self {
    Self {
      on: true,
      long_side: 640,
      quality: 72,
    }
  }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Workers {
  pub count: Option<usize>,
}

/// Capture-time grouping and optional model-generated occasion labels.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Occasions {
  /// Maximum gap between photos in one occasion.
  pub gap_hours: f64,
  /// Minimum photos required for an occasion.
  pub min_photos: usize,
  /// Generate missing occasion labels; requires `[describe].url`.
  pub name: bool,
}

impl Default for Occasions {
  fn default() -> Self {
    Self {
      gap_hours: 4.0,
      min_photos: 5,
      name: false,
    }
  }
}

/// Vision-language settings for captions and occasion labels.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Describe {
  /// Whether to generate keeper captions after ingestion.
  pub enabled: bool,
  /// Vision-language API URL, required when generation is enabled.
  pub url: Option<String>,
  /// Model name sent in generation requests.
  pub name: String,
  /// Concurrent generation requests.
  pub workers: usize,
  /// Maximum generated tokens, including reasoning. Truncated replies are rejected.
  pub max_tokens: u32,
}

/// Default generation limit, shared by config and model setup.
pub(crate) const DEFAULT_MAX_TOKENS: u32 = 2048;

impl Default for Describe {
  fn default() -> Self {
    Self {
      enabled: false,
      url: None,
      name: "lfm-vl".into(),
      workers: 4,
      max_tokens: DEFAULT_MAX_TOKENS,
    }
  }
}

/// Deserialize either one path or a list of paths.
fn one_or_many<'de, D: Deserializer<'de>>(
  d: D,
) -> StdResult<Vec<PathBuf>, D::Error> {
  #[derive(Deserialize)]
  #[serde(untagged)]
  enum OneOrMany {
    One(PathBuf),
    Many(Vec<PathBuf>),
  }
  Ok(match OneOrMany::deserialize(d)? {
    OneOrMany::One(one) => vec![one],
    OneOrMany::Many(many) => many,
  })
}

impl Config {
  /// Configured worker count, or one per CPU when omitted or zero.
  pub fn worker_count(&self) -> usize {
    self.workers.count.filter(|n| *n > 0).unwrap_or_else(|| {
      std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
    })
  }

  /// Apply ingest's folder flags. An absolute flag freezes both output paths;
  /// the untouched folder remains under the original library.
  pub fn with_folder_flags(
    mut self,
    final_dir: Option<PathBuf>,
    exclude: Option<PathBuf>,
  ) -> Self {
    let whole = |flag: &Option<PathBuf>| {
      flag.as_deref().is_some_and(|p| p.is_absolute())
    };
    if final_dir.is_some() {
      self.paths.final_dir = final_dir.clone();
    }
    if exclude.is_some() {
      self.paths.exclude = exclude.clone();
    }
    if !whole(&final_dir) && !whole(&exclude) {
      return self;
    }
    let honoured = |flag: &Option<PathBuf>,
                    spelled: Option<PathBuf>| {
      if whole(flag) {
        flag.clone()
      } else {
        spelled
      }
    };
    let (final_now, exclude_now) = Dirs::spelled(&self);
    self.paths.final_dir = honoured(&final_dir, final_now);
    self.paths.exclude = honoured(&exclude, exclude_now);
    self.paths.library = None;
    self
  }

  /// Reject invalid values before processing starts.
  pub fn validate(&self) -> Result<()> {
    // A library prefix and absolute output paths name different locations.
    if let Some(library) = self.paths.library.as_deref() {
      let both = [
        ("final", self.paths.final_dir.as_deref()),
        ("exclude", self.paths.exclude.as_deref()),
      ];
      for (key, path) in both {
        if path.is_some_and(|p| p.is_absolute()) {
          bail!(
            "[paths] {key} is an absolute path and [paths] library is set \
             ({}): a library is the prefix, so give {key} a folder name \
             ({key} = \"keepers\") or drop library",
            library.display()
          );
        }
      }
    }
    if !(1..=8192).contains(&self.output.long_side) {
      bail!(
        "[output] long_side must be between 1 and 8192, got {}",
        self.output.long_side
      );
    }
    if !(1..=100).contains(&self.output.quality) {
      bail!(
        "[output] quality must be between 1 and 100, got {}",
        self.output.quality
      );
    }
    if self.output.min_long_side > 8192 {
      bail!(
        "[output] min_long_side must be 0 (off) to 8192, got {}",
        self.output.min_long_side
      );
    }
    if self.dedup.near_threshold > 64 {
      bail!(
                "[dedup] near_threshold is a Hamming distance out of 64 bits, got {}",
                self.dedup.near_threshold
            );
    }
    if !(1..=8192).contains(&self.thumbs.long_side) {
      bail!(
        "[thumbs] long_side must be between 1 and 8192, got {}",
        self.thumbs.long_side
      );
    }
    if !(1..=100).contains(&self.thumbs.quality) {
      bail!(
        "[thumbs] quality must be between 1 and 100, got {}",
        self.thumbs.quality
      );
    }
    let m = &self.model;
    if !(0.0..=1.0).contains(&m.review_lo) {
      bail!(
        "[model] review_lo must be between 0 and 1, got {}",
        m.review_lo
      );
    }
    if !(0.0..=1.0).contains(&m.category_min) {
      bail!(
        "[model] category_min must be between 0 and 1, got {}",
        m.category_min
      );
    }
    for id in &m.exclude_categories {
      if !decide::exists(id) {
        let known: Vec<&str> =
          decide::QUESTIONS.iter().map(|q| q.id).collect();
        bail!(
          "[model] exclude_categories names \"{id}\", which is not a question. Known questions: {}",
          known.join(", ")
        );
      }
    }
    if let Some(url) = &m.url {
      if !(url.starts_with("http://") || url.starts_with("https://"))
      {
        bail!("[model] url must start with http:// or https://, got {url}");
      }
    }
    if m.name.trim().is_empty() {
      bail!("[model] name must not be empty: llama-server rejects requests without one");
    }
    let o = &self.occasions;
    if !(o.gap_hours.is_finite()
      && o.gap_hours > 0.0
      && o.gap_hours <= 8760.0)
    {
      bail!(
        "[occasions] gap_hours must be greater than 0 and at most a year (8760), got {}",
        o.gap_hours
      );
    }
    if o.min_photos < 1 || o.min_photos > 10_000 {
      bail!(
        "[occasions] min_photos must be between 1 and 10000, got {}",
        o.min_photos
      );
    }
    let d = &self.describe;
    if let Some(url) = &d.url {
      if !(url.starts_with("http://") || url.starts_with("https://"))
      {
        bail!(
          "[describe] url must start with http:// or https://, got {url}"
        );
      }
    }
    if d.name.trim().is_empty() {
      bail!("[describe] name must not be empty: llama-server rejects requests without one");
    }
    if d.workers < 1 || d.workers > 64 {
      bail!(
        "[describe] workers must be between 1 and 64, got {}",
        d.workers
      );
    }
    if d.max_tokens < 1 || d.max_tokens > 32_768 {
      bail!(
        "[describe] max_tokens must be between 1 and 32768, got {}: it is \
         a fuse on one runaway generation, not a budget",
        d.max_tokens
      );
    }
    Ok(())
  }
}

/// xdg 3 resolves `HOME` itself (falling back to the same directory as
/// `std::env::home_dir`), so this cannot fail.
pub fn xdg_dirs() -> BaseDirectories {
  BaseDirectories::with_prefix(APP)
}

/// $XDG_CONFIG_HOME/photo-collect/config.toml (or the --config override).
/// Parent directories are created.
pub fn config_path(override_path: Option<&Path>) -> Result<PathBuf> {
  if let Some(p) = override_path {
    return Ok(p.to_path_buf());
  }
  Ok(xdg_dirs().place_config_file(CONFIG_FILE)?)
}

/// $XDG_STATE_HOME/photo-collect/db.sqlite3 — the manifest.
/// App-prefixed so a generic "db.sqlite3" cannot collide with other apps.
pub fn state_path() -> Result<PathBuf> {
  Ok(xdg_dirs().place_state_file(STATE_FILE)?)
}

/// Load the config; a missing file yields defaults.
pub fn load(path: &Path) -> Result<Config> {
  if !path.exists() {
    return Ok(Config::default());
  }
  let text = std::fs::read_to_string(path)
    .with_context(|| format!("reading {}", path.display()))?;
  toml::from_str(&text)
    .with_context(|| format!("parsing {}", path.display()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn defaults_are_sane() {
    let c = Config::default();
    assert_eq!(c.model.name, "d1-2B");
    assert_eq!(c.model.review_lo, 0.35);
    assert_eq!(c.model.category_min, 0.5);
    assert_eq!(
      c.model.exclude_categories,
      decide::DEFAULT_EXCLUDE
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>(),
      "the default rules out blur, sensitive and the two non-photographs"
    );
    assert_eq!(c.dedup.near, NearPolicy::Skip);
    assert_eq!(c.dedup.near_threshold, 6);
    assert_eq!(c.output.long_side, 2048);
    assert_eq!(c.output.quality, 92);
    assert_eq!(c.output.min_long_side, 640);
    // Thumbnails are on: the one consumer is a frame pointed at `final/`, and a
    // feature that must be enabled to be seen ships off. The size is the wall tile
    // baked at a retina device pixel ratio (~620), which is what the frame renders
    // at too — one folder, one number — and not a taste for round figures.
    assert!(c.thumbs.on);
    assert_eq!(c.thumbs.long_side, 640);
    assert_eq!(c.thumbs.quality, 72);
    // The width that keeps one event whole, and the point at which a run of
    // photos stops being worth a line in a listing.
    assert_eq!(c.occasions.gap_hours, 4.0);
    assert_eq!(c.occasions.min_photos, 5);
    // Naming costs a request, so it is not on until it is asked for — the same
    // bargain `[describe].enabled` strikes.
    assert!(
      !c.occasions.name,
      "a default run asks the writing model about nothing"
    );
  }

  #[test]
  fn parses_a_full_config() {
    let c: Config = toml::from_str(
      r#"
            [paths]
            sources = ["/a", "/a2"]
            final = "/b/final"
            exclude = "/b/exclude"
            [model]
            url = "http://host:8080"
            name = "q8-alias"
            [dedup]
            near = "keep"
            near_threshold = 10
            [output]
            long_side = 1024
            quality = 85
            [workers]
            count = 4
            [occasions]
            gap_hours = 1.5
            min_photos = 12
            name = true
            [describe]
            enabled = true
            url = "http://host:8081"
            name = "lfm-vl"
            workers = 2
            max_tokens = 8192
            "#,
    )
    .unwrap();
    assert_eq!(
      c.paths.sources,
      vec![PathBuf::from("/a"), PathBuf::from("/a2")]
    );
    assert_eq!(c.paths.final_dir.unwrap(), PathBuf::from("/b/final"));
    assert_eq!(c.paths.exclude.unwrap(), PathBuf::from("/b/exclude"));
    assert_eq!(c.model.url.unwrap(), "http://host:8080");
    assert_eq!(c.model.name, "q8-alias");
    assert_eq!(c.dedup.near, NearPolicy::Keep);
    assert_eq!(c.dedup.near_threshold, 10);
    assert_eq!(c.output.long_side, 1024);
    assert_eq!(c.output.quality, 85);
    assert_eq!(c.workers.count, Some(4));
    assert_eq!(c.occasions.gap_hours, 1.5);
    assert_eq!(c.occasions.min_photos, 12);
    assert!(c.occasions.name);
    assert!(c.describe.enabled, "the switch is a config key");
    assert_eq!(c.describe.url.unwrap(), "http://host:8081");
    assert_eq!(c.describe.name, "lfm-vl");
    assert_eq!(c.describe.workers, 2);
    assert_eq!(c.describe.max_tokens, 8192);
  }

  /// `[describe]` is the one model section that may be absent: a library with no
  /// captioner is normal, not broken, and it ingests exactly as it always did.
  /// `name` still has a value because llama-server rejects a request without
  /// one, and `url` does not default to `[model].url` because that model cannot
  /// answer a caption request at all.
  #[test]
  fn the_description_model_is_absent_until_it_is_configured() {
    let c: Config =
      toml::from_str("[paths]\nsources = [\"/a\"]").unwrap();
    assert!(!c.describe.enabled, "no captions until asked for");
    assert_eq!(c.describe.url, None);
    assert_eq!(c.describe.name, "lfm-vl");
    assert_eq!(c.describe.workers, 4);
    assert_eq!(c.describe.max_tokens, DEFAULT_MAX_TOKENS);
    // An unset url is a library that has never been captioned, so `validate`
    // passes: `run` is what refuses enabled-without-a-writer.
    assert!(c.validate().is_ok());
    // A typo in the section fails loudly, because a misspelled `url` would look
    // exactly like a library nobody has described.
    assert!(
      toml::from_str::<Config>("[describe]\nurs = \"x\"").is_err()
    );
    // The numbers that would fail on every photo instead of at startup.
    assert!(Config {
      describe: Describe {
        url: Some("host:8080".into()),
        ..Default::default()
      },
      ..Default::default()
    }
    .validate()
    .is_err());
    assert!(Config {
      describe: Describe {
        workers: 0,
        ..Default::default()
      },
      ..Default::default()
    }
    .validate()
    .is_err());
    // `0` asks for an empty completion and a million switches the fuse off, so
    // a repetition loop runs a shared inference slot until the context is gone.
    for absurd in [0u32, 1_000_000] {
      assert!(Config {
        describe: Describe {
          max_tokens: absurd,
          ..Default::default()
        },
        ..Default::default()
      }
      .validate()
      .is_err());
    }
  }

  /// An operator who wants one long occasion a day should be able to say so,
  /// and a `[occasions]` header with nothing under it is the same as no section:
  /// the defaults are the answer, not an error.
  #[test]
  fn occasion_limits_are_config_and_the_defaults_survive_an_empty_section(
  ) {
    let c: Config =
      toml::from_str("[occasions]\ngap_hours = 24\nmin_photos = 20")
        .unwrap();
    assert_eq!(
      (c.occasions.gap_hours, c.occasions.min_photos),
      (24.0, 20)
    );
    assert!(toml::from_str::<Config>("[occasions]").is_ok());
    assert_eq!(
      toml::from_str::<Config>("[occasions]")
        .unwrap()
        .occasions
        .min_photos,
      5
    );
  }

  /// The one spelling `sources` also accepts: a bare path, for the single-root
  /// library almost everyone starts with.
  ///
  /// This is the survivor of the cleanup that removed `source` as an alias, and it is
  /// here to keep the two decisions visibly different. A second *key* would mean two
  /// ways to say which roots exist, able to disagree. A second *value shape* for one
  /// key cannot: `sources = "/a"` and `sources = ["/a"]` are the same one root, and
  /// only one of them can be present at a time.
  #[test]
  fn one_root_may_be_written_without_a_list() {
    let c: Config =
      toml::from_str("[paths]\nsources = \"/a\"").unwrap();
    assert_eq!(c.paths.sources, vec![PathBuf::from("/a")]);
  }

  /// The one line a library needs, and the reason `[paths]` has a key that is
  /// not a whole path: `library` is the folder, and the folders inside it are
  /// layout rather than settings. `photo-frame` is told the same folder.
  #[test]
  fn a_library_is_one_key_and_needs_no_other() {
    let c: Config =
      toml::from_str("[paths]\nlibrary = \"/mnt/photos\"").unwrap();
    assert_eq!(c.paths.library, Some(PathBuf::from("/mnt/photos")));
    assert!(c.paths.final_dir.is_none());
    assert!(c.paths.exclude.is_none());
    c.validate().unwrap();
  }

  /// A library takes a folder *name* and refuses a whole path. The name is a
  /// fact a prefix can carry; the absolute path is a second answer to "where is
  /// this library", and honouring the prefix while a person believes their path
  /// is honoured is the quiet half of that mistake. With no library, the same
  /// two paths are the old spelling and read as they always did.
  #[test]
  fn a_library_takes_names_and_refuses_whole_paths() {
    let renamed =
      "[paths]\nlibrary = \"/mnt/photos\"\nfinal = \"keepers\"";
    toml::from_str::<Config>(renamed)
      .unwrap()
      .validate()
      .unwrap();

    let whole = "[paths]\nlibrary = \"/mnt/photos\"\nfinal = \
                 \"/srv/other/final\"\nexclude = \"/srv/other/exclude\"";
    let err = toml::from_str::<Config>(whole)
      .unwrap()
      .validate()
      .unwrap_err()
      .to_string();
    assert!(err.contains("[paths] final"), "{err}");
    assert!(err.contains("drop library"), "{err}");

    let old = "[paths]\nfinal = \"/srv/other/final\"\nexclude = \
               \"/srv/other/exclude\"";
    toml::from_str::<Config>(old).unwrap().validate().unwrap();
  }

  /// The default config is the documentation, so the `library` lines in it have
  /// to be a config this build reads — commented out, and correct if uncommented.
  #[test]
  fn the_default_config_shows_the_library_key() {
    assert!(DEFAULT_CONFIG.contains("# library = \"/mnt/photos\""));
    let uncommented = DEFAULT_CONFIG.replace(
      "# library = \"/mnt/photos\"",
      "library = \"/mnt/photos\"",
    );
    let c: Config = toml::from_str(&uncommented).unwrap();
    assert_eq!(c.paths.library, Some(PathBuf::from("/mnt/photos")));
  }

  /// The escape hatch, and the reason it has to spell the prefix out on its way
  /// out: `library` prefixes *both* folders and a flag re-roots *one*. Before
  /// `with_folder_flags`, an `--exclude /tmp/trial` beside
  /// `library` + `final = "keepers"` left the keepers as a bare `keepers` — a
  /// path that resolves against the current directory, which a run then creates
  /// and writes thirty thousand keepers into.
  #[test]
  fn a_whole_path_flag_keeps_the_other_folder_in_the_library() {
    let cfg = Config {
      paths: Paths {
        library: Some(PathBuf::from("/mnt/photos")),
        final_dir: Some(PathBuf::from("keepers")),
        ..Default::default()
      },
      ..Default::default()
    }
    .with_folder_flags(
      None,
      Some(PathBuf::from("/tmp/trial/exclude")),
    );
    assert_eq!(
      cfg.paths.final_dir,
      Some(PathBuf::from("/mnt/photos/keepers")),
      "the folder the flag never mentioned, prefix and all"
    );
    assert_eq!(
      cfg.paths.exclude,
      Some(PathBuf::from("/tmp/trial/exclude")),
      "the flag's own path, not its last component under the library"
    );
    assert_eq!(cfg.paths.library, None);
    cfg.validate().unwrap();
  }

  /// The documented use of the flags — one run whose keepers go to another
  /// mount — has to work with a library set, and one flag has to be enough: the
  /// folder left alone is the library's own, rather than a run that stops and
  /// asks for `[paths].library` while it is set.
  #[test]
  fn one_whole_path_flag_reroots_the_run_and_nothing_else() {
    let cfg = Config {
      paths: Paths {
        library: Some(PathBuf::from("/mnt/photos")),
        ..Default::default()
      },
      ..Default::default()
    }
    .with_folder_flags(
      Some(PathBuf::from("/Volumes/USB/final")),
      None,
    );
    assert_eq!(
      cfg.paths.final_dir,
      Some(PathBuf::from("/Volumes/USB/final"))
    );
    assert_eq!(
      cfg.paths.exclude,
      Some(PathBuf::from("/mnt/photos/exclude"))
    );
    cfg.validate().unwrap();
  }

  /// A bare *name* on a flag disagrees with a prefix about nothing, so the
  /// library is left standing and keeps doing the joining — the same respect a
  /// renamed folder gets from `[paths]` and from `--at`.
  #[test]
  fn a_named_flag_leaves_the_library_alone() {
    let cfg = Config {
      paths: Paths {
        library: Some(PathBuf::from("/mnt/photos")),
        ..Default::default()
      },
      ..Default::default()
    }
    .with_folder_flags(Some(PathBuf::from("keepers")), None);
    assert_eq!(cfg.paths.library, Some(PathBuf::from("/mnt/photos")));
    let dirs = Dirs::resolve(&cfg).unwrap();
    assert_eq!(
      dirs.final_dir,
      PathBuf::from("/mnt/photos/keepers"),
      "the name is the operator's, the prefix is the library's"
    );
    assert_eq!(
      dirs.exclude_dir,
      PathBuf::from("/mnt/photos/exclude")
    );
  }

  /// Flags nobody passed change nothing, including the old two-whole-paths
  /// spelling: with no library there is no prefix to freeze, and the run reads
  /// what it always read.
  #[test]
  fn no_flags_changes_nothing() {
    let cfg = Config {
      paths: Paths {
        final_dir: Some(PathBuf::from("/srv/other/final")),
        exclude: Some(PathBuf::from("/srv/other/exclude")),
        ..Default::default()
      },
      ..Default::default()
    }
    .with_folder_flags(None, None);
    assert_eq!(
      cfg.paths.final_dir,
      Some(PathBuf::from("/srv/other/final"))
    );
    assert_eq!(
      cfg.paths.exclude,
      Some(PathBuf::from("/srv/other/exclude"))
    );
    assert_eq!(cfg.paths.library, None);
  }

  /// A key this build does not read fails rather than being ignored. `review` is
  /// the one worth naming: it is the only retired key that would have been
  /// *satisfiable* by another folder, and a config quietly accepted with a path
  /// nothing writes to and nothing reads back is a library nobody can explain.
  ///
  /// The three words retired with a rename are refused here too, which is the whole
  /// policy: there is one way to say each of these things, and a config that still
  /// spells the old way stops at startup with the bad key named rather than running
  /// against a meaning its author did not choose. `reject` and `source` would have
  /// been harmless aliases; `keep_threshold` was worse than harmless, because the
  /// number survived the rule it belonged to.
  #[test]
  fn rejects_unknown_keys() {
    assert!(
      toml::from_str::<Config>("[paths]\nsourse = \"/a\"").is_err()
    );
    assert!(
      toml::from_str::<Config>(
        "[paths]\nfinal = \"/b/final\"\nexclude = \"/b/exclude\"\nreview = \
         \"/b/review\""
      )
      .is_err(),
      "a key this build reads nothing from is refused, not ignored"
    );
    for case in [
      "[paths]\nreject = \"/b/reject\"",
      "[paths]\nsource = \"/a\"",
      "[model]\nkeep_threshold = 0.7",
    ] {
      let err =
        toml::from_str::<Config>(case).err().unwrap_or_else(|| {
          panic!("{case:?} is a retired key, and must not parse")
        });
      assert!(
        err.message().contains("unknown field"),
        "{case:?} refused for the wrong reason: {err}"
      );
    }
  }

  #[test]
  fn default_config_parses() {
    let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    assert!(c.paths.sources.is_empty());
  }

  #[test]
  fn defaults_validate() {
    Config::default().validate().unwrap();
  }

  /// The two forms are the two the docs name, and `plain` is the default. A third
  /// word is refused by naming what was possible, whether it came from config.toml
  /// or from `--identity`.
  #[test]
  fn the_identity_form_defaults_to_plain_and_takes_only_two() {
    assert_eq!(
      Config::default().output.identity,
      IdentityForm::Plain,
      "the default spells its claim in full, so nothing has to be resolved \
       or handed over for a recovery to read it"
    );
    for (word, want) in
      [("plain", IdentityForm::Plain), ("none", IdentityForm::None)]
    {
      let c: Config =
        toml::from_str(&format!("[output]\nidentity = \"{word}\""))
          .unwrap();
      assert_eq!(c.output.identity, want, "{word} is a form");
      assert_eq!(word.parse::<IdentityForm>().unwrap(), want);
      assert_eq!(
        want.as_str().parse::<IdentityForm>().unwrap(),
        want
      );
    }

    // A third word: refused, and by a sentence that lists what was possible. The
    // config file and the flag go through one parser, so they get one message.
    let file =
      toml::from_str::<Config>("[output]\nidentity = \"digest\"")
        .expect_err("`digest` is not a form")
        .to_string();
    let flag = "digest"
      .parse::<IdentityForm>()
      .expect_err("`digest` is not a form either")
      .to_string();
    for message in [file, flag] {
      for name in ["plain", "none"] {
        assert!(
          message.contains(name),
          "{message:?} does not name {name}"
        );
      }
    }
  }

  /// `name` was the default until step 6, so a config still saying it is stale
  /// rather than mistyped — and the message has to say which, because "expected
  /// one of plain, none" leaves a reader looking for the setting that means
  /// *filename in the clear*, which there is no longer any way to ask for.
  ///
  /// Refusing rather than quietly reading it as something else is the rule that
  /// already rejects an unknown key: a config that no longer means what it says
  /// stops the run instead of picking a side.
  #[test]
  fn the_retired_name_form_is_refused_by_explaining_itself() {
    let message = "name"
      .parse::<IdentityForm>()
      .expect_err("`name` is not a form")
      .to_string();
    assert!(
      message.contains("`name`"),
      "names the word that was rejected: {message}"
    );
    assert!(
      message.contains("gone"),
      "says the form is gone rather than unrecognised: {message}"
    );
    // And it goes through the same door as any other word, so a config file
    // saying it fails at startup rather than at the first JPEG.
    assert!(toml::from_str::<Config>(
      "[output]\nidentity = \"name\""
    )
    .is_err());
  }

  #[test]
  fn nonsense_config_is_rejected_up_front() {
    let cases = [
      "[output]\nlong_side = 0",
      "[output]\nquality = 0",
      "[output]\nquality = 101",
      "[dedup]\nnear_threshold = 65",
      "[model]\nreview_lo = 1.4", // a floor nothing can clear
      "[model]\ncategory_min = 2.0",
      // The typo that would otherwise be invisible: a question that does not
      // exist excludes nothing, quietly, forever.
      "[model]\nexclude_categories = [\"blurr\"]",
      "[model]\nurl = \"192.0.2.50:8080\"",
      "[model]\nname = \"  \"", // llama-server would answer with a bare 400
      // Either bound turned off makes the listing meaningless rather than
      // empty, which is why it is refused rather than ignored.
      "[occasions]\ngap_hours = 0",
      "[occasions]\ngap_hours = -1",
      "[occasions]\ngap_hours = 999999",
      "[occasions]\nmin_photos = 0",
    ];
    for case in cases {
      let c: Config = toml::from_str(case).unwrap();
      let err = c.validate().unwrap_err().to_string();
      assert!(!err.is_empty(), "expected {case:?} to be rejected");
    }
  }

  /// An empty list is a legitimate answer, not a missing one: "do not throw out
  /// anything on the strength of what it is" is a real way to run this.
  #[test]
  fn excluding_nothing_by_content_is_allowed() {
    let c: Config =
      toml::from_str("[model]\nexclude_categories = []").unwrap();
    c.validate().unwrap();
    assert_eq!(
      decide::classify(&Default::default(), &c.model.criteria()),
      decide::Decision::Keep,
      "an empty list judges nothing, so a photo stays where it is"
    );
  }

  #[test]
  fn the_written_config_is_a_valid_config() {
    let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    c.validate().unwrap();
  }
}
