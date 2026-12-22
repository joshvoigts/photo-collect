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

/// Written by `photo-collect init` to $XDG_CONFIG_HOME/photo-collect/config.toml
pub const DEFAULT_CONFIG: &str = r#"# photo-collect configuration
# Every path can also be given as a CLI flag, which overrides this file.

[paths]
# library = "/mnt/photos"                # the folder this library lives in, and the one line a
#                                         # library needs: keepers go to <library>/final, exclusions
#                                         # to <library>/exclude, and the small copies a wall draws
#                                         # to <library>/thumbs. A frame is pointed at the same
#                                         # folder by photo-frame's PHOTO_LIBRARY and derives the
#                                         # same three names, so neither program looks for the
#                                         # other's work. Where this is set, final and exclude
#                                         # below contribute a folder NAME only (final = "keepers");
#                                         # an absolute path beside a library is refused, because
#                                         # the two would disagree about where the library is.
# sources = ["/mnt/share/path/to/photos"]  # originals; scanned recursively, never modified.
#                                          # Several roots are one library: a photo
#                                          # found under two of them dedupes like any copy.
# final  = "/mnt/usb/photos/final"       # keepers, one flat folder. A whole path names the folder
#                                         # itself only when no library is set; beside a library the
#                                         # key carries a NAME (final = "keepers") and a whole path
#                                         # there is refused, the same as exclude's.
# exclude = "/mnt/usb/photos/exclude"    # out of the library: the model's no, or yours.
#                                         # Every exclusion keeps a JPEG here: the folder
#                                         # is the record of what is out. Space is
#                                         # reclaimed by deleting the source, which this
#                                         # tool never touches.

[model]
# url = "http://192.0.2.50:8080"       # llama-server base URL; a trailing /v1 is tolerated.
#                                         # `ingest` needs it: a run that cannot ask cannot decide,
#                                         # and there is no folder left to park the results in.
# name = "d1-2B"                         # sent as the request's "model"; llama-server rejects a request without one
# exclude_categories = ["blur", "sensitive", "document", "screenshot"]
#                                         # the only answers that throw a photo out of the library.
#                                         # Anything else stays, however unrecognised: no question
#                                         # gets a veto over what counts as worth keeping. Set to []
#                                         # to exclude nothing by content at all.
# review_lo = 0.35                       # an excluded answer at or above this floor takes the photo
#                                         # out; under it, nobody objected. Unsure is an answer too —
#                                         # there is no queue — so a wobble is excluded with its
#                                         # probabilities written into the JPEG, which is what lets a
#                                         # changed floor re-decide it without asking the model again
#                                         # Only excluded questions are read at all, so a wobbly
#                                         # `nature` never costs you a photo — except one answered
#                                         # with no number at all, which always does, since that is a
#                                         # failed read rather than an answer about this photo.
# category_min = 0.5                     # the floor at which an answer counts as a category the
#                                         # photo has

[dedup]
# near = "skip"                          # "skip": keep the first of a burst, record the rest
#                                         # "keep": process everything, flag near-duplicates
# near_threshold = 6                     # Hamming distance (of 64) that counts as a near-duplicate

[output]
# long_side = 2048                       # resize so the long side is at most this many pixels
# quality = 92                           # JPEG quality (90-92 is visually lossless)
# min_long_side = 640                    # under this many pixels on the long side, exclude it; 0 keeps every size
# identity = "plain"                     # what a JPEG says about where it came from:
#                                         #   "plain" — src= the whole source path. The default: most
#                                         #             debuggable, least private.
#                                         #   "none"  — nothing; sha= is the only handle. For a library you publish.
#                                         # A file keeps whichever form it was written in until it is rewritten for
#                                         # a reason that already existed, so this key moves the library forward
#                                         # lazily. Neither direction is free, and there is no dial: "plain" then
#                                         # "none" does not undo itself, because the paths are already inside every
#                                         # JPEG written and inside every one mailed, while "none" then "plain"
#                                         # costs a re-encode to buy back something that library never had.
#                                         # (Only a re-encode re-stamps, and a caption pass merges into
#                                         # the packet already in the file, so it never adopts a newly
#                                         # configured form.)
#                                         # There is no middle setting on purpose: a form that hashed part of the
#                                         # path and wrote the rest in the clear would make the database as
#                                         # permanent as the photos, because a hashed folder cannot be turned
#                                         # back into one without the value it was hashed with.

# [thumbs]
# on = true                                # write a small JPEG for every photo, in `thumbs/`
#                                         # beside `final/` and `exclude/`. On by default because
#                                         # the thing they are for is another program pointed at
#                                         # `final/`, and a feature that has to be switched on to be
#                                         # seen is a feature that ships off. Every photo gets one,
#                                         # in whichever folder it stands: which folder it stands in
#                                         # is what the frame reads before it sends a tile. The
#                                         # honest cost of that default is one run over an existing
#                                         # library: every photo it has already decided about gets
#                                         # decoded once to fill the hole, which is minutes on a big
#                                         # library and prints as it goes.
# long_side = 640                          # the long edge of a thumbnail, resized to *fit*. The
#                                         # source's shape is kept and nothing is padded out to a
#                                         # square, so a tile and the photo it grows into agree about
#                                         # where the picture's edges are. 640 is a wall tile baked
#                                         # at a retina device pixel ratio, which is also what the
#                                         # frame draws at. Changing this does not re-make the
#                                         # thumbnails already there: they are keyed on nothing but
#                                         # their name, and emptying `thumbs/` is what asks for them
#                                         # again.
# quality = 72                             # JPEG quality. Low on purpose: these are drawn at a
#                                         # fraction of their pixels and are never the thing a person
#                                         # stops on.

# [workers]
# count = 8                              # omitted or 0 = one per CPU

[occasions]
# gap_hours = 4                          # the longest gap between two photos that is still the
#                                         # same occasion. Wide enough that a ceremony and a
#                                         # reception stay one event; narrow enough that Tuesday
#                                         # does not become Saturday.
# min_photos = 5                         # a shorter run gets no occasion at all: four shots before
#                                         # dinner is not an occasion, and a listing of one-photo
#                                         # occasions is noise.
# name = false                           # give every occasion a short label, derived from the
                                         # categories and captions its own photos already carry.
                                         # The one key in here that costs model calls — one short
                                         # generation per occasion that has no label yet, at the end
                                         # of each `ingest` and each `rebuild` — so it is off until
                                         # you want it, and it needs [describe].url below.
                                         # An occasion that has a label is never asked again: that is
                                         # both the resume marker, and the reason a label you change
                                         # by hand outlives the next run.

# [describe]
# enabled = false                        # write alt text for keepers at the end of every `ingest`.
#                                         # The switch for the whole pass: there is no flag, because a
#                                         # run either keeps the library captioned or does not, and the
#                                         # library says which keepers have no sentence yet. Changing
#                                         # the prompt in the binary recaptions everything once — the
#                                         # prompt on record is stored beside the captions it wrote.
# url = "http://192.0.2.50:8080"       # a SECOND model: a vision-language model that can write,
#                                         # served by the same llama-server binary. Deliberately not
#                                         # defaulted to [model].url — d1-2B reads probabilities and
#                                         # has no generative head to answer with, so pointing this
#                                         # at it produces nothing useful. Required when this section
#                                         # is enabled, and by [occasions].name: the two passes that
#                                         # need sentences written.
# name = "lfm-vl"                        # sent as the request's "model", which a request without
#                                         # one is rejected for. A server that loaded one model
#                                         # ignores the value; one that routes on it 404s a name it
#                                         # is not serving, so set this to what yours answers to.
# workers = 4                            # concurrent captions. Raise it only to match llama-server's
#                                         # --parallel: requests past that queue on the server, and a
#                                         # queued request still counts against the read timeout.
# max_tokens = 2048                      # the ceiling on one generation — a caption, or an occasion's
#                                         # six words — plus whatever a thinking model spends before
#                                         # it answers. A fuse, not a budget: an answer that reaches it
#                                         # stopped mid-sentence, and is refused rather than stored.
#                                         # Raise it when the log says the model ran out while
#                                         # thinking, and keep it under the -c the server was started
#                                         # with, since a request that runs past the server's own
#                                         # context stops there instead.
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
  /// The roots to pull photos from, scanned recursively and never modified.
  /// Several are one library: the dedup index is shared, so the same photo
  /// under two roots is a duplicate like any other copy.
  ///
  /// One key, one spelling. `sources` takes a list, and a bare string is also
  /// accepted for the common one-root case — see [`one_or_many`], which is about
  /// how much you have to type rather than about what the key used to be called.
  #[serde(deserialize_with = "one_or_many")]
  pub sources: Vec<PathBuf>,
  /// The folder a library lives in: the prefix for every folder this tool
  /// writes, and the one line a library needs.
  ///
  /// With it set, `final` and `exclude` below contribute a folder **name**
  /// only — `final = "keepers"` under a library of `/mnt/photos` is
  /// `/mnt/photos/keepers` — and a folder the config does not name falls to
  /// its default, so `library = "/mnt/photos"` alone gives
  /// `<library>/final`, `<library>/exclude`, and the thumbnails a wall draws
  /// at `<library>/thumbs`. `photo-frame` is pointed at the same folder by its
  /// `PHOTO_LIBRARY` and derives the same three names, which is the whole of
  /// how two programs find each other's work without either reading the
  /// other's files.
  ///
  /// **An absolute `final` or `exclude` beside a library is refused**, by
  /// [`Config::validate`]. The two would disagree about where the library
  /// lives, and honouring the prefix while a person believes the path they
  /// wrote is honoured is the quiet half of that mistake. A name says what a
  /// library can use; a whole path says "no library", and says it by itself.
  ///
  /// `--final` and `--exclude` still take a whole path for one run: a flag is
  /// the later word, and re-rooting a run by hand is what they are for. The
  /// folder the flag leaves alone keeps this prefix, which is the part that has
  /// to be spelled out on the way — see [`Config::with_folder_flags`].
  pub library: Option<PathBuf>,
  #[serde(rename = "final")]
  pub final_dir: Option<PathBuf>,
  /// Where photos that are out of the library live: the model's exclusions,
  /// sure and unsure alike, and the ones a human vetoed. The manifest's
  /// `decision` records which of the two it was.
  ///
  /// Every exclusion keeps a JPEG here, which makes the folder the record of what is
  /// out rather than a to-do list — [why](../docs/design.md#why-a-missing-file-is-made-in-either-folder)
  /// spells the rule and what reclaims the space.
  ///
  /// **Retired folder names are refused, not accepted under another key.** `reject`
  /// and `review` were both output folders in earlier designs, and both now fall to
  /// `deny_unknown_fields` with the rest. An alias would have the run read a path a
  /// person believes is configured while nothing writes to it, and the two names mean
  /// different things anyway — a queue and an exclusion are two answers, so folding
  /// either into `exclude` would say which one was meant only after the photos had
  /// landed. Being told to rename a key is the cheap half of that.
  pub exclude: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Model {
  pub url: Option<String>,
  /// Sent as the request's `model`. llama-server's OpenAI-compatible layer
  /// rejects a request that omits it; one that loaded a single model ignores the
  /// value, one that routes on it wants the name it is actually serving.
  pub name: String,
  /// Which answers throw a photo out of the library. Question ids, and only
  /// question ids: `[model] exclude_categories = ["blur"]` is a rule about what
  /// you do not want, not something the model gets to decide. Empty means
  /// nothing is excluded by content — only the size floor still applies.
  pub exclude_categories: Vec<String>,
  pub review_lo: f64,
  /// The probability at which an answer counts as a yes when naming a photo's
  /// categories: below it, `child` was asked and did not win.
  ///
  /// The old `keep_threshold` is refused rather than accepted under this name. It
  /// described a different rule — the strongest subject had to clear this bar for the
  /// photo to be kept at all — and exclusion is a list now, so nothing is kept *by* a
  /// threshold. Reading the old key as this one would have taken a number that meant
  /// "how good must a photo be" and quietly made it mean "how sure must a yes be",
  /// which is the kind of thing a config should refuse to be.
  pub category_min: f64,
}

/// The excluded ids and the threshold a decision is made from. Built here rather
/// than at each call site so the run that places a photo, the read that settles the
/// folders, and the recovery that reads the JPEGs cannot disagree about what the
/// same answers mean.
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
  /// Photos whose long side is below this are not worth keeping: they are
  /// thumbnails, icons, and web-sized copies. Judged on the original, before
  /// the resize, so a 4000px photo is never small. 0 keeps every size.
  pub min_long_side: u32,
  /// How a source is named inside the JPEGs written from it. What a file *is*
  /// named in is told by the keys inside it and never read back from here, so
  /// changing this moves the library forward lazily — the next time a file is
  /// rewritten for a reason that already existed.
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
  /// Why the size floor is throwing this photo out of the library, in the one
  /// sentence both the row and the recovery print: `too small: 600x800`.
  ///
  /// `Some` *is* the verdict, so a caller who needs the yes-or-no asks this and
  /// takes `is_some()` rather than writing the comparison again. That is the whole
  /// reason it lives here: the run that places a photo and [`crate::rebuild`] that
  /// later reads its file have to agree on both the test and the wording, because
  /// the wording is what a person reads when they decide whether to drag the JPEG
  /// back into `final/`.
  ///
  /// `w`/`h` are the source's pixels — after orientation, before
  /// [`Output::long_side`] shrinks the picture — which is why the caller hands them
  /// in rather than this function measuring anything: a keeper is 2048 pixels
  /// across whatever it came from, so the file on disk is the wrong thing to
  /// measure. [`crate::provenance`] carries the pair as `w=` and `h=` for exactly
  /// this reader.
  pub fn floor_note(&self, w: u32, h: u32) -> Option<String> {
    let floor = self.min_long_side;
    (floor > 0 && w.max(h) < floor)
      .then(|| format!("too small: {w}x{h}"))
  }
}

/// Small JPEGs of every photo, one per photo, in `thumbs/` beside the two answer
/// folders.
///
/// A thumbnail is a *cache* and not a record, which is the whole shape of the
/// feature: it is made where the photo's pixels are produced, nothing reads it
/// back, and a library that deletes the folder loses only the decode the next run
/// pays to fill it in again — `stats` says the same thing either way. A tile belongs
/// to the photograph and not to the verdict, so an exclusion gets one too; which
/// folder a photo stands in is what another program reads before it will send a tile
/// to a client. What it is for is another program drawing a wall of photos without
/// dragging the library across a network, and [`crate::thumbs`] holds the folder's
/// rules.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Thumbs {
  /// Whether small JPEGs are written at all.
  ///
  /// `false` writes nothing and reads nothing, and turning it back on later is the
  /// same pass that fills in a deleted folder — there is no second code path, and so
  /// no way for a library that had thumbs off for a year to grow thumbs that mean
  /// something different.
  pub on: bool,
  /// The long edge of one, resized to *fit*.
  ///
  /// Fit rather than centre-cropped to a square, and that is the one key here another
  /// program's animation depends on: a viewer that draws a tile and then the whole
  /// photo with the same "fit this box" maths needs the tile's picture edges to be the
  /// photo's. A square thumbnail looks better on its own and jumps at the handover.
  /// Held down by [`crate::thumbs::tests`], on a landscape and a portrait.
  ///
  /// **640 is set by the glass rather than by taste.** A wall tile is a fixed number of
  /// CSS pixels baked at the device pixel ratio it will be drawn on, which works out at
  /// roughly 311 on an iPad 2 and roughly 620 on a retina display; 640 is the retina
  /// case rounded up, and it is the number `photo-frame` generates at too, because a
  /// folder with two writers needs one size or the tool that got there first is what
  /// sits on the glass for good. It costs roughly four times the bytes per tile — tens
  /// of kilobytes, still two orders under a keeper — and a library that would rather
  /// have 320 back can say so here; emptying `thumbs/` is what asks the folder again.
  ///
  /// A word about the two 640s in this file: `[output].min_long_side` is one too, and
  /// the match is a coincidence rather than a shared idea. That number is a verdict
  /// about whether a photo is a photograph at all; this one is a measurement of a
  /// screen. Nothing ties them, and one moving is no reason to touch the other.
  pub long_side: u32,
  /// JPEG quality, low on purpose: these are drawn at a fraction of their own
  /// pixels.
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

/// How capture times are grouped into occasions, and whether those occasions get
/// labels (see `occasion`). Both numbers are cheap to change because the grouping
/// is recomputed from `taken_at` on every run — an occasion id nobody likes is a
/// config edit away, not a migration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Occasions {
  /// The longest gap between two placed photos that still counts as one
  /// occasion. Four hours is wide enough to keep one event whole — the failure
  /// worth avoiding is a wedding split in two by the gap between ceremony and
  /// reception. The cost of the slack is a wedding merged with the next
  /// morning, which is both rarer and the one a human notices and fixes.
  pub gap_hours: f64,
  /// A run shorter than this is an ordinary Tuesday: it gets no occasion rather
  /// than a one-photo occasion.
  pub min_photos: usize,
  /// Whether the passes that write a manifest also name the occasions they find.
  ///
  /// A bool rather than a flag because a name is a cache entry like the occasion id
  /// beside it: derived, cheap to redo, and there whether a run was told to make
  /// it or not. What the bool is paying for is the request — one short generation
  /// per occasion that has no label yet — which is the same reason
  /// `[describe].enabled` is off by default, and why turning this on without
  /// `[describe].url` is refused at startup rather than discovered once per
  /// afternoon.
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

/// The model that writes, as distinct from the one that decides.
///
/// `[model]` asks sixteen yes/no questions and reads a probability off one
/// token: zero generated tokens per photo, and no way to say anything else.
/// Captions need a vision-language model with a generative head, which is a
/// different checkpoint on the same `llama-server` binary and a different
/// endpoint (`/v1/chat/completions`). Two sections because two models, and
/// because `[describe].url` defaulting to `[model].url` would point every
/// caption request at a model that cannot write one.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Describe {
  /// Whether captions are written at all. This is the whole switch: there is no flag
  /// to ask for the pass photo by photo, because a run either keeps the library
  /// captioned or it does not, and the library itself says which keepers still have no
  /// sentence ([`crate::pipeline`]'s `captions`).
  ///
  /// Off by default because this is the one pass measured in hours rather than
  /// seconds, and the one whose cost cannot be read off the library in advance.
  /// Turning it on is a decision about a model, not about a run, so it belongs in the
  /// file that says what the machine has running on it.
  pub enabled: bool,
  /// Absent means `[describe].enabled` refuses at startup rather than failing once
  /// per photo.
  pub url: Option<String>,
  /// Sent as the request's `model`, like `[model].name`: llama-server's
  /// OpenAI-compatible layer rejects a request that omits it.
  ///
  /// A server that loaded one model answers from that checkpoint whatever the
  /// field says, so any non-empty value works. A server that *routes* on it —
  /// llama-server's router mode, or anything else speaking the OpenAI protocol —
  /// answers 404 to a name it is not serving, and that is one failure per
  /// keeper. It is a key rather than a constant for that reason.
  pub name: String,
  /// Concurrent caption requests. The bottleneck is one server's inference
  /// slots, not this machine's cores, so it is its own number rather than
  /// `[workers].count` — and it is deliberately small, because a request that
  /// is queued on the server still counts against the read timeout.
  pub workers: usize,
  /// The ceiling sent as the request's `max_tokens`, for both passes that write.
  ///
  /// **A fuse, not a budget.** It used to be sized for the answer — 128 tokens
  /// for a 15-to-25-word caption — and a thinking model spends its budget
  /// *before* it answers, so the generation stopped mid-thought and every keeper
  /// came back with an empty `content` at HTTP 200. A ceiling that small is a
  /// second prompt nobody wrote.
  ///
  /// What a fuse is for is the one failure no other guard catches: a greedy
  /// decoder in a repetition loop, which otherwise runs until the server's
  /// context is gone, on a slot every other worker is waiting behind. So this
  /// sits far above anything that could plausibly be a caption — 2048 against a
  /// 25-word answer, room for a model that thinks first — and far below what one
  /// loop would burn: at this ceiling a stuck generation costs the shared slot a
  /// few seconds rather than the minutes it took when the number was 15,000, and
  /// a read timeout no longer retries the identical runaway three times over.
  ///
  /// Length itself is enforced where it is understood — the caption parser's
  /// word count and the label parser's character count — which refuse a reply
  /// that ran on without needing this number tuned to the answer. An answer
  /// that reaches *this* ceiling stopped mid-sentence, and
  /// [`crate::model`] refuses that at the transport rather than storing it.
  pub max_tokens: u32,
}

/// What [`Describe::max_tokens`] is when the config does not say. Owned by
/// [`crate::config`] because it is a config default; [`crate::model`] reads it
/// off the assembled client rather than keeping its own number, so the two
/// cannot drift.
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

/// A key that takes either one path or a list of them, so the single-root config
/// most people start with is one line rather than a list of one.
///
/// This is about how much you have to type, not about what a key used to be called:
/// both spellings are current, both name the same field, and neither can disagree
/// with the other the way two *keys* would. Retired names are refused outright —
/// see [`Paths`].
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
  /// How many threads a pass gets: `[workers].count`, or one per CPU. The same
  /// number for the ingest workers and for every sweep that reads one 64 KiB
  /// prefix per file (a run settling its folders, a `rebuild` and its
  /// `--dry-run`), because what all three are bound by is how fast the shares
  /// answer.
  pub fn worker_count(&self) -> usize {
    self.workers.count.filter(|n| *n > 0).unwrap_or_else(|| {
      std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
    })
  }

  /// `[paths]` with `ingest`'s `--final` and `--exclude` folded in.
  ///
  /// A flag is the later word, and a **whole path** on one is the same claim
  /// `[paths].library` makes — where the library is — so the prefix goes with it.
  /// But it goes only after it has spelled out what it was carrying, because a
  /// flag re-roots *one* folder and `library` is the prefix for *both*. Dropping
  /// the key plainly left the folder the flag never mentioned to be read against
  /// the current directory: `library = "/mnt/photos"` with `final = "keepers"`
  /// and an `--exclude /tmp/trial` resolved the keepers to a bare `keepers`,
  /// which `Dirs::prepare` then created where the operator happened to be
  /// standing. [`Dirs::spelled`] is the join every other reader uses, so a
  /// frozen folder is spelled what the run would have echoed.
  ///
  /// The absolute flag is kept as given rather than frozen: a whole path through
  /// that join loses everything but its last component, which is what a *name*
  /// under a prefix means and not what a hand-typed path means. A bare name on a
  /// flag (`--final keepers`) disagrees with a prefix about nothing, so the
  /// library stays where it is and [`Config::validate`] keeps its refusal.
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

  /// Reject nonsense once, here, rather than turning a typo into thousands of
  /// identical per-file errors: `long_side = 0` yields a zero-sized resize and
  /// `quality = 0` fails the JPEG encoder, on every single photo.
  pub fn validate(&self) -> Result<()> {
    // A library *is* the prefix, so an absolute folder beside it is two
    // answers to one question, and the run refuses rather than picking one:
    // writing `<library>/final` while the operator believes `/srv/disk/final`
    // is honoured fills a folder nobody pointed at and leaves theirs empty. A
    // flag may still take a whole path, because there the later word steps on
    // the library knowingly — and it is [`Config::with_folder_flags`] that
    // drops the prefix, before this ever sees the pair.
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
    // Not compared against `long_side`: the floor is about what the original
    // is, and demanding 2048px originals is a legitimate (if harsh) choice.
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
    // Checked whether or not `[thumbs].on`, for the reason every other key here is:
    // a run that refuses a nonsense number says so once at startup, and a run that
    // accepts it says so on every photo. A `long_side` of 0 would resize every
    // keeper to nothing and `quality = 0` fails the encoder, and neither is a thing
    // the pass can do anything but print.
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
    // The one number the decision reads, so the one worth refusing an
    // impossible value for: at 1.4 nothing is ever excluded by content, and a
    // library silently stops being filtered is a hard thing to notice.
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
    // A typo here would be invisible: `blurr` matches no question, so nothing is
    // excluded and every photo looks like the rule simply never fired.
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
    // llama-server answers a request without a model name with a bare 400,
    // which looks like a broken server rather than a broken config.
    if m.name.trim().is_empty() {
      bail!("[model] name must not be empty: llama-server rejects requests without one");
    }
    // A gap of zero or less makes every photo its own occasion and the listing
    // pointless; a gap of a year merges the library into one. Neither is what
    // anyone means, and both are a typo away.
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
    // `[describe].url` being unset is a legitimate state — nothing is described
    // unless `[describe].enabled` is on — so `run` is what refuses that pairing.
    // What is checked here is the things that would fail on every single photo
    // instead: a URL with the wrong scheme, a worker count that makes the pass
    // impossible to start, and a generation ceiling that cannot generate.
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
    // Both ends of this one are a whole run wasted rather than one photo: `0`
    // asks the server for an empty completion, and a million switches the fuse
    // off, which leaves a greedy repetition loop running until the context is
    // gone on a slot every other worker is queued behind.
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
