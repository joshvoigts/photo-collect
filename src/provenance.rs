//! Provenance: what a stamped JPEG says about where it came from.
//!
//! `final/` is meant to be self-describing, and that only works if every fact
//! worth keeping is inside the JPEG. This module owns both ends of it:
//! [`Provenance::to_exif`] builds the block, [`splice_app1`] puts it into a file,
//! [`strip_app1`] takes it back off on the way out to a model, and
//! [`from_exif`] reads one out of bytes — with [`read_provenance`] opening the
//! file those bytes came from and saying what a failure about it meant. Nothing
//! else writes a stamped byte, and nothing else has to: the three things that
//! touch a stamped file later (a changed cluster, a changed identity form, a
//! caption) all hold a finished file and splice into it.
//!
//! Two rules the whole module is built around.
//!
//! **Nothing here decides anything.** A photo's folder comes from the folder it is
//! in and the decision model, never from a field written inside it. So a payload
//! that will not fit is not an error that costs a photo: fields are given up in a
//! stated order, the giving-up is reported, and the photo is written anyway.
//!
//! **The model never sees any of it.** `[model].url` is an arbitrary http(s) URL
//! and a source path is the least shareable thing in this file, so the packet goes
//! in on the way *to disk* and comes off on the way *to the network*. That is a
//! decision rather than a side effect, and it is the reason the packet is spliced
//! into finished bytes instead of handed to the encoder: the encoder's output *is*
//! the request body, and half the payload does not exist yet when it runs.

use crate::naming;
use anyhow::{anyhow, bail, Context as _, Error, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::{self, Display, Formatter};
use std::fs::File;
use std::io::{Cursor, Error as IoError, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::result::Result as StdResult;
use std::str::FromStr;

/// Lowercase hex, the spelling every digest in this tool takes: the source sha
/// that keys a manifest row and the `dir=` digest written beside it. `sha2`
/// 0.11's digest is a plain byte array with no `LowerHex`, and a two-push loop
/// beats a `hex` dependency.
pub(crate) fn hex(bytes: &[u8]) -> String {
  const DIGITS: &[u8; 16] = b"0123456789abcdef";
  let mut out = String::with_capacity(bytes.len() * 2);
  for b in bytes {
    out.push(DIGITS[(b >> 4) as usize] as char);
    out.push(DIGITS[(b & 0x0f) as usize] as char);
  }
  out
}

/// The payload version, written as `pc=`.
///
/// It is what says a `UserComment` is ours at all: `kamadak-exif` hands back
/// whatever comment a file happens to carry, and most of them are somebody's note
/// about the photo. A different version is a library that predates a format change
/// or a build that postdates one, which is a fact to be told rather than parsed
/// over.
pub const PAYLOAD_VERSION: u32 = 1;

/// Our own ceiling on the payload: half the real one, with room for fields nobody
/// has asked for yet.
///
/// The real one is narrower than it looks. A JPEG segment's length field is 16
/// bits and counts itself, and `image`'s `write_segment` computes it as
/// `data.len() as u16 + 2`, so past 65533 bytes of segment the length wraps and
/// the result is a corrupt JPEG — silently in a release build, an arithmetic
/// overflow panic in a debug one. `UserComment` is the one field that can plausibly
/// reach it, because it carries the source path and sixteen duplicate lines.
pub const MAX_PAYLOAD: usize = 32 * 1024;

// JPEG markers, as named in the part of the standard this file cares about.
const SOI: u8 = 0xD8;
const EOI: u8 = 0xD9;
const SOS: u8 = 0xDA;
const APP0: u8 = 0xE0;
const APP1: u8 = 0xE1;

/// The identifier that says an APP1's payload is a TIFF block [EXIF23 4.7.2].
const EXIF_ID: &[u8; 6] = b"Exif\0\0";

/// The most EXIF an APP1 can carry: `u16::MAX` counts the length field itself,
/// and `EXIF_ID` rides inside the payload.
const MAX_SEGMENT_EXIF: usize = u16::MAX as usize - 2 - EXIF_ID.len();

/// TIFF types, and only the three this file writes: ASCII and UNDEFINED are byte
/// strings, LONG is the Exif SubIFD pointer.
const T_ASCII: u16 = 2;
const T_UNDEFINED: u16 = 7;
const T_LONG: u16 = 4;

/// Tags, spelled by number because this file is where the layout is decided.
///
/// The split between the two IFDs is deliberate and is the whole reason there are
/// two: `ImageDescription` and `Software` are TIFF tags and belong to IFD0, while
/// `DateTimeOriginal`, `DateTimeDigitized` and `UserComment` are Exif tags and
/// belong to the Exif SubIFD. Getting it wrong is invisible to our own reader and
/// loud in everybody else's, which is why the tests assert on a tag's `Context`.
const TAG_IMAGE_DESCRIPTION: u16 = 0x010E;
const TAG_SOFTWARE: u16 = 0x0131;
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_EXIF_VERSION: u16 = 0x8825;
const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
const TAG_DATETIME_DIGITIZED: u16 = 0x9004;
const TAG_USER_COMMENT: u16 = 0x9286;

/// The eight-byte charset prefix Exif puts in front of a `UserComment`.
///
/// `UNICODE\0` means UTF-16LE, which is what the specification says and what every
/// other tool will assume, so a path with a non-ASCII character costs the payload
/// a doubling of its own bytes rather than a lie about its charset.
const ASCII_CHARSET: &[u8; 8] = b"ASCII\0\0\0";
const UNICODE_CHARSET: &[u8; 8] = b"UNICODE\0";

/// Where the source's identity is written.
///
/// Which form a given file is in is told by the keys present in it and never by
/// config, so a library written under `Plain` reads correctly the week the default
/// becomes `Name`, and changing the default moves files forward lazily — the next
/// time one is rewritten for a reason that already existed. Without that rule a
/// config key would silently decide how to read files that disagree with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Identity {
  /// `src=<path>`: whole, as `roots()` canonicalized it.
  Plain(String),
  /// `name=<basename>` and `dir=<salted digest of the parent directory>`: a human
  /// handle in the clear, the tree that carries the personal information as
  /// sixteen hex digits.
  Name { dir: String, name: String },
  /// The `none` mode: identity is content only, so `sha=` is the whole handle.
  #[default]
  Content,
}

impl Identity {
  /// Which spelling of "where it came from" this is, told by the keys present.
  ///
  /// The reading half of the rule [`IdentityForm`] exists to be written by: a
  /// caller asking *what should I write* wants `[output] identity`, and a caller
  /// asking *what did this file write* wants this. `None` is the answer when the
  /// identity spells nothing at all — the `none` form, or a path with no basename
  /// in it — and a caller that has to pick something then falls back to config.
  pub fn form(&self) -> Option<IdentityForm> {
    match self {
      Identity::Plain(_) => Some(IdentityForm::Plain),
      Identity::Name { .. } => Some(IdentityForm::Name),
      Identity::Content => None,
    }
  }
}

/// `[output] identity`, and `--identity`: which of the three forms a *newly
/// stamped* file is written in.
///
/// The one decision in this plan that cannot be revised without rewriting files,
/// which is why the conservative form is the default. The two directions are not
/// equally expensive: `Name` → `Plain` later costs nothing, because `rebuild` plus
/// a mounted source tree turns every digest back into a path without reading a
/// file, and anything written after that carries whatever is configured now.
/// `Plain` → `Name` does not undo itself — the paths are already inside every
/// JPEG, and the ones mailed out in spring are still mailed.
///
/// It decides what gets *written*, and nothing else: reading a file keys on which
/// lines are present, so a library stamped under one form reads correctly under
/// any other. Worth knowing which writes those are: a caption pass merges into the
/// packet it found rather than replacing it, so `--describe` never adopts a newly
/// configured form. Tightening a library means a re-encode — `--re-ask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(try_from = "String")]
pub enum IdentityForm {
  /// The whole path, as `roots()` canonicalized it. The most debuggable and the
  /// least private.
  Plain,
  /// The basename in the clear and its parent directory as `dir=<digest>`: a
  /// handle a human can still `find` for, while the tree that carries other
  /// people's names and folder habits becomes sixteen hex digits.
  #[default]
  Name,
  /// Neither. Identity is content only, which is perfect for matching and useless
  /// for remembering — the form for a library you publish.
  None,
}

impl IdentityForm {
  /// All three, which is what the error naming them is built from.
  const ALL: [IdentityForm; 3] =
    [IdentityForm::Plain, IdentityForm::Name, IdentityForm::None];

  /// The word this form is spelled with: in config, in `--identity`, in `stats`,
  /// and in the sentence that refuses anything else.
  pub fn as_str(self) -> &'static str {
    match self {
      IdentityForm::Plain => "plain",
      IdentityForm::Name => "name",
      IdentityForm::None => "none",
    }
  }

  /// The three words, in order — the whole of what was possible, for the error
  /// that says a fourth is not.
  fn names() -> String {
    Self::ALL
      .iter()
      .map(|form| form.as_str())
      .collect::<Vec<_>>()
      .join(", ")
  }

  /// How `source` — a path in the canonical spelling `roots()` produced, which is
  /// also what the manifest keys its row with — is named inside a file, given the
  /// library's salt.
  ///
  /// Canonicalizing again here would be the bug: macOS rewrites `/var` and `/home`
  /// to their firmlink spellings, so a second `canonicalize` could disagree with
  /// the first and every digest would mismatch on every run. One spelling, from
  /// one place.
  pub fn identity(self, salt: &str, source: &Path) -> Identity {
    match self {
      IdentityForm::Plain => {
        Identity::Plain(source.to_string_lossy().into_owned())
      }
      // A path with no basename has no human-readable handle in it at all, and
      // `Content` claims nothing rather than writing an empty `name=` — an
      // absent field is an absent line, not an empty one.
      IdentityForm::Name => match source.file_name() {
        Some(name) => Identity::Name {
          dir: source
            .parent()
            .map(|dir| dir_digest(salt, &dir.to_string_lossy()))
            .unwrap_or_default(),
          name: name.to_string_lossy().into_owned(),
        },
        None => Identity::Content,
      },
      IdentityForm::None => Identity::Content,
    }
  }
}

/// The one parser: `[output] identity` reaches it through serde's `try_from` and
/// `--identity` through `str::parse`, so a fourth word is refused the same way
/// whichever door it came in by.
impl FromStr for IdentityForm {
  type Err = Error;

  fn from_str(word: &str) -> Result<Self> {
    Self::ALL
      .into_iter()
      .find(|form| form.as_str() == word)
      .ok_or_else(|| {
        anyhow!(
          "unknown identity form {word:?}: expected one of {}",
          Self::names()
        )
      })
  }
}

/// Config spells the form with the same word `as_str` returns, and reaches
/// `FromStr` through it — so a fourth word in `config.toml` is refused by the
/// same sentence as a fourth word on the command line.
impl TryFrom<String> for IdentityForm {
  type Error = Error;

  fn try_from(word: String) -> StdResult<Self, Error> {
    word.parse()
  }
}

/// `dir=`: `sha256(salt ‖ canonical parent dir)`, first sixteen hex digits.
///
/// Over the absolute parent rather than the path relative to a configured root,
/// for two reasons. A library's `sources` is a deep, hand-curated list — a
/// per-event folder like `/photos/event-a`
/// beside a per-person one like `/photos/source-b/Pictures` — so a root-relative
/// digest would hash an empty string for most of the library and carry almost no
/// discrimination; and it would make the meaning of a written file depend on how
/// the config happens to slice the tree, which is a list that exists to be
/// consolidated.
///
/// What that costs is a remount tax: moving or renaming the share changes every
/// digest. The bill is bounded and paid once per move — the cascade resolves it
/// by `sha=`, so it is one pass of reads, no decode, no encode, no model call —
/// and a library whose sources are not mounted at all still gets a route out:
/// `rebuild` keys those rows by the digest itself, and the next run with the tree
/// back turns every one of them into a path.
pub(crate) fn dir_digest(salt: &str, parent: &str) -> String {
  let mut hasher = Sha256::new();
  hasher.update(salt.as_bytes());
  hasher.update(parent.as_bytes());
  let digest = hasher.finalize();
  // 8 of the 32 bytes: enough that a birthday collision needs billions of
  // directories, short enough to stay legible in `exiftool` output beside it.
  hex(&digest[..8])
}

/// What a stamped JPEG says about the photo it came from.
///
/// Every field is a string or an integer — there is no second data model here —
/// and an absent field is an absent line rather than an empty one, because `alt=`
/// with nothing after it would read as "described it, had nothing to say".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance {
  /// The format the source decoded as: `jpeg`, `heic`, `raw`, ...
  pub fmt: Option<String>,
  /// The source's size in bytes.
  ///
  /// Redundant with the manifest on purpose. Size and mtime *are* the cascade's
  /// cache key, so writing them into the file is what lets a rebuild with no
  /// source tree mounted produce rows that match on the next run instead of rows
  /// that mismatch on every file and re-pay a whole hashing pass.
  pub size: Option<i64>,
  /// The source's mtime in nanoseconds: the other half of that cache key, and a
  /// cache key and nothing else. It is never identity.
  pub mtime_ns: Option<i64>,
  /// sha256 of the source. Always written: it is the field that makes the others
  /// unnecessary for correctness, because it survives a rename, a moved parent,
  /// and a copy that lost its timestamps, and checking it costs one read with no
  /// decode.
  pub sha256: Option<String>,
  /// The perceptual hash, all sixteen hex digits rather than the eight a filename
  /// carries.
  pub phash: Option<String>,
  /// Capture time, in the `taken_at` spelling: `20240714-143022`. Also written to
  /// `DateTimeOriginal`, because today's output carries no capture time at all and
  /// a keeper emailed out of `final/` should show the date it was taken.
  pub taken: Option<String>,
  /// The decision model's answers as JSON — `None` on a keeper written by
  /// `--no-decide`, which is a legitimate file and not a broken one.
  pub answers: Option<String>,
  /// The caption.
  pub alt: Option<String>,
  /// The other sources folded into this photo by dedup, one line each.
  ///
  /// The spelling of an entry is [`crate::cluster`]'s business; here they are
  /// opaque lines whose only jobs are to come back out in the order they went in
  /// and to be the last thing given up when the payload is too long — an unlisted
  /// source looks new, gets read, and is caught by the perceptual hash.
  ///
  /// Written as a whole list and never appended to, which is the only way the
  /// cluster pass can take a name back out when the source it named leaves the
  /// library.
  ///
  /// One line of it may not be a name: a list the caps shortened ends with
  /// `+N more`, and anything matching a source against these lines has to skip
  /// that one first. Nothing here does, and nothing here can be fooled either way
  /// — a name leads with sixty-four hex digits of sha, which is the whole reason
  /// the sha is written first in every identity form.
  pub dup: Vec<String>,
  pub identity: Identity,
}

/// What building a payload produced.
#[derive(Debug)]
pub struct Block {
  /// The TIFF block, its offsets relative to its own start, ready for
  /// [`splice_app1`].
  pub tiff: Vec<u8>,
  /// The fields left out, in the order they went, each with the reason it went.
  /// Empty in the ordinary case, and never a reason to refuse the photo.
  pub dropped: Vec<(&'static str, Dropped)>,
}

/// Why a field did not make it into the packet.
///
/// Two causes, kept apart because the operator's next move differs: `TooLong` says
/// the source has more in it than a JPEG segment holds, `Newline` says one of the
/// values is not something this payload can spell at all. Folding them into one
/// word would tell someone chasing a missing caption that their packet was too
/// big, which is a slow way to find a stray `0x0A`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
  /// The payload was over [`MAX_PAYLOAD`], and this field went in the stated
  /// order: `ans`, then `alt`, then the `dup` lines one at a time.
  TooLong,
  /// The value holds a newline, which a line-oriented payload cannot carry.
  Newline,
}

impl Display for Dropped {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    let words = match self {
      Dropped::TooLong => "too long for the packet",
      Dropped::Newline => "it holds a newline",
    };
    f.write_str(words)
  }
}

/// The one sentence for a payload that gave fields up, so the two places that
/// report it — the ingest path and the caption pass — cannot drift into describing
/// the same event differently. Empty input gives an empty string.
pub fn omitted(fields: &[(&'static str, Dropped)]) -> String {
  fields
    .iter()
    .map(|(key, why)| format!("{key} ({why})"))
    .collect::<Vec<_>>()
    .join(", ")
}

impl Provenance {
  /// The EXIF block for this provenance, plus whatever had to be dropped to fit.
  ///
  /// The `Err` case is reserved for what cannot be dropped — an identity field
  /// that alone exceeds the ceiling, and a payload still over it after every drop,
  /// which cannot happen once the drops exist and is therefore an assertion rather
  /// than a hope. Everything else is degraded and reported, because a metadata
  /// problem must not be the reason a photo fails to exist.
  pub fn to_exif(&self) -> Result<Block> {
    let lines = self.lines_to_write()?;
    let pairs = &lines.pairs;
    let comment = charset_wrap(&render(pairs));
    let software = format!("{}\0", software());
    // The standard tags are read back out of the lines that *survived*, so a field
    // dropped for length is absent from `ImageDescription` too. One truth per file.
    let description =
      value_of(pairs, "alt").map(|a| format!("{a}\0"));
    let written_at = value_of(pairs, "taken");
    let taken = written_at
      .as_deref()
      .and_then(naming::exif_datetime)
      .map(|d| format!("{d}\0"));

    let mut ifd0 = Vec::new();
    if let Some(text) = &description {
      ifd0.push(Field::ascii(TAG_IMAGE_DESCRIPTION, text));
    }
    ifd0.push(Field::ascii(TAG_SOFTWARE, &software));

    // `ExifVersion` is not one of our fields; it is what makes the SubIFD a
    // structure other tools believe, and it costs four bytes.
    let mut sub = vec![Field::undefined(TAG_EXIF_VERSION, b"0232")];
    if let Some(date) = &taken {
      sub.push(Field::ascii(TAG_DATETIME_ORIGINAL, date));
      sub.push(Field::ascii(TAG_DATETIME_DIGITIZED, date));
    }
    sub.push(Field::undefined(TAG_USER_COMMENT, &comment));

    Ok(Block {
      tiff: tiff(&ifd0, &sub),
      dropped: lines.dropped,
    })
  }

  /// The payload's lines, shrunk to the ceiling by giving fields up in a stated
  /// order.
  fn lines_to_write(&self) -> Result<Lines> {
    let mut lines = self.lines();
    loop {
      let value = charset_wrap(&render(&lines.pairs));
      if value.len() <= MAX_PAYLOAD {
        return Ok(lines);
      }
      let Some(given_up) = lines.drop_one() else {
        bail!(
          "the provenance payload is {} B against a {MAX_PAYLOAD} B ceiling \
           with nothing left to drop: only {} remain",
          value.len(),
          keys(&lines.pairs)
        );
      };
      lines.give_up(given_up, Dropped::TooLong);
    }
  }

  /// Every field in the order it is written: `pc` first, because it is what says
  /// the packet is ours, then the facts about the source, then the identity, then
  /// the fields that arrive after the photo was encoded.
  fn lines(&self) -> Lines {
    let mut lines = Lines::default();
    lines.add("pc", &PAYLOAD_VERSION.to_string());
    lines.maybe("fmt", self.fmt.as_deref());
    lines.number("size", self.size);
    lines.number("mtime", self.mtime_ns);
    lines.maybe("sha", self.sha256.as_deref());
    lines.maybe("phash", self.phash.as_deref());
    lines.maybe("taken", self.taken.as_deref());
    match &self.identity {
      Identity::Plain(path) => lines.maybe("src", Some(path)),
      Identity::Name { dir, name } => {
        lines.maybe("dir", Some(dir));
        lines.maybe("name", Some(name));
      }
      Identity::Content => {}
    }
    lines.maybe("ans", self.answers.as_deref());
    lines.maybe("alt", self.alt.as_deref());
    for entry in &self.dup {
      lines.maybe("dup", Some(entry));
    }
    lines
  }
}

/// Who wrote these bytes, and which version of this binary: the `Software` tag in a
/// JPEG and the first words of every generated record.
pub(crate) fn software() -> String {
  format!("photo-collect {}", env!("CARGO_PKG_VERSION"))
}

/// One payload line: the key, and the value written after the first `=`.
type Pair = (&'static str, String);

/// A payload being assembled: its lines in the order they are written, and the
/// fields that could not be, with the reason for each.
#[derive(Default)]
struct Lines {
  pairs: Vec<Pair>,
  dropped: Vec<(&'static str, Dropped)>,
}

impl Lines {
  /// A value holding a newline cannot be encoded: the payload is line-oriented,
  /// and the alternative is quietly corrupting the packet of a file already
  /// written. So it is left out and reported, the same rule
  /// `walk::WalkResult::non_utf8` applies to a path the manifest cannot key on.
  fn add(&mut self, key: &'static str, value: &str) {
    if value.contains('\n') {
      self.give_up(key, Dropped::Newline);
      return;
    }
    self.pairs.push((key, value.to_string()));
  }

  /// Record a field that did not make it, once per key however many times it was
  /// given up — which matters for `dup`, where a long burst is shed one line at a
  /// time and the operator needs one mention, not thirty.
  fn give_up(&mut self, key: &'static str, why: Dropped) {
    if !self.dropped.iter().any(|(k, _)| *k == key) {
      self.dropped.push((key, why));
    }
  }

  /// An absent field is an absent line.
  fn maybe(&mut self, key: &'static str, value: Option<&str>) {
    if let Some(value) = value {
      self.add(key, value);
    }
  }

  fn number(&mut self, key: &'static str, value: Option<i64>) {
    if let Some(value) = value {
      self.pairs.push((key, value.to_string()));
    }
  }

  /// Give up one field, and say which. This is the order the payload degrades in:
  /// `ans`, then `alt`, then the `dup` lines one at a time.
  ///
  /// `ans` goes first because it is the cheapest of the three to have again — one
  /// request per photo, against the vision-language generation a caption costs —
  /// and the `dup` lines go last and singly because an unlisted source is not lost
  /// at all: it looks new, is read, and is caught by the perceptual hash.
  fn drop_one(&mut self) -> Option<&'static str> {
    for key in ["ans", "alt"] {
      if let Some(i) = self.pairs.iter().position(|(k, _)| *k == key)
      {
        self.pairs.remove(i);
        return Some(key);
      }
    }
    self.pairs.iter().rposition(|(k, _)| *k == "dup").map(|i| {
      self.pairs.remove(i);
      "dup"
    })
  }
}

/// The lines as the payload's text: one pair per line, the value being everything
/// after the first `=`, because paths contain spaces and `=`.
fn render(fields: &[Pair]) -> String {
  let mut out = String::new();
  for (key, value) in fields {
    out.push_str(key);
    out.push('=');
    out.push_str(value);
    out.push('\n');
  }
  out
}

/// What is left in a payload, for the error message that names the culprit.
fn keys(fields: &[Pair]) -> String {
  fields
    .iter()
    .map(|(key, _)| *key)
    .collect::<Vec<_>>()
    .join(" ")
}

/// The value one field carried, out of the lines as written.
fn value_of(fields: &[Pair], key: &str) -> Option<String> {
  fields
    .iter()
    .find(|(k, _)| *k == key)
    .map(|(_, v)| v.clone())
}

/// The `UserComment` value: the charset Exif asks for, then the payload.
fn charset_wrap(text: &str) -> Vec<u8> {
  let mut out = Vec::with_capacity(ASCII_CHARSET.len() + text.len());
  if text.is_ascii() {
    out.extend_from_slice(ASCII_CHARSET);
    out.extend_from_slice(text.as_bytes());
  } else {
    out.extend_from_slice(UNICODE_CHARSET);
    for unit in text.encode_utf16() {
      out.extend_from_slice(&unit.to_le_bytes());
    }
  }
  out
}

// The read half of the format: `charset_unwrap`, `parse`, and the `integer`
// helper they share. [`restamp`] is what pulls them into the live path — it has
// to read a packet before it can change one field of it — and [`read_provenance`]
// is the other consumer. What that one adds, and what nothing here can know, is
// *what a failure means about a file*: `from_exif` answers whether these bytes
// hold a packet we can parse and nothing more, because telling "no provenance"
// from "I did not read far enough" takes knowing how much was read. Only whole
// buffers come through here, so that question is never asked twice — and never
// asked of bytes that cannot answer it.

/// The inverse: the payload text.
///
/// `Ok(None)` means the charset says the blob is not ours — somebody's comment, in
/// some other encoding. A blob that claims one of *our* charsets and does not hold
/// it is ours and *is* broken, which is the difference between `None` and `Err`.
fn charset_unwrap(bytes: &[u8]) -> Result<Option<String>> {
  if bytes.len() < ASCII_CHARSET.len() {
    return Ok(None);
  }
  let (charset, rest) = bytes.split_at(ASCII_CHARSET.len());
  if charset == ASCII_CHARSET {
    let text = std::str::from_utf8(rest)
      .context("a UserComment claiming ASCII is not valid UTF-8")?;
    return Ok(Some(text.to_string()));
  }
  if charset == UNICODE_CHARSET {
    // Checked rather than left to `chunks_exact`, which would drop a trailing odd
    // byte and hand back a string that looks decoded: half a UTF-16 unit is not a
    // character somebody meant to write, and a silently shortened source path is
    // worse than a packet admitted to be broken.
    if rest.len() % 2 != 0 {
      bail!(
        "a UNICODE\\0 UserComment holds {} bytes, which is not a whole \
         number of UTF-16 units",
        rest.len()
      );
    }
    let units: Vec<u16> = rest
      .chunks_exact(2)
      .map(|b| u16::from_le_bytes([b[0], b[1]]))
      .collect();
    return String::from_utf16(&units)
      .map(Some)
      .context("a UNICODE\\0 UserComment with unpaired surrogates");
  }
  Ok(None)
}

/// The payload's lines back into a struct.
///
/// A packet with no `pc=` line is not ours, whatever else it holds, and a packet
/// with a version this build does not know is refused rather than guessed at:
/// reading a library under rules that no longer apply is the one way to be wrong
/// quietly.
fn parse(text: &str) -> Result<Option<Provenance>> {
  let mut out = Provenance::default();
  let mut ours = false;
  for line in text.lines() {
    // The value is everything after the first `=`. A line with no `=` is not a
    // field and is ignored, which is what keeps a trailing newline from being an
    // error.
    let Some((key, value)) = line.split_once('=') else {
      continue;
    };
    match key {
      "pc" => {
        let found = integer(key, value)?;
        if found != i64::from(PAYLOAD_VERSION) {
          bail!(
            "provenance payload version {found}; this build reads \
             {PAYLOAD_VERSION}"
          );
        }
        ours = true;
      }
      // A repeated key keeps the first line: a file we wrote has no duplicates,
      // and a hand-edited one should not get to overwrite what came before.
      "fmt" => {
        out.fmt.get_or_insert_with(|| value.to_string());
      }
      "size" => {
        out.size.get_or_insert(integer(key, value)?);
      }
      "mtime" => {
        out.mtime_ns.get_or_insert(integer(key, value)?);
      }
      "sha" => {
        out.sha256.get_or_insert_with(|| value.to_string());
      }
      "phash" => {
        out.phash.get_or_insert_with(|| value.to_string());
      }
      "taken" => {
        out.taken.get_or_insert_with(|| value.to_string());
      }
      "src" => {
        if out.identity == Identity::Content {
          out.identity = Identity::Plain(value.to_string());
        }
      }
      // The presence of the keys is what says which form a file is in, so `dir`
      // and `name` have to land on one value together rather than each replacing
      // whatever was there.
      "dir" | "name" => {
        let (dir, name) = match &out.identity {
          Identity::Name { dir, name } => (dir.clone(), name.clone()),
          _ => (String::new(), String::new()),
        };
        out.identity = if key == "dir" {
          Identity::Name {
            dir: value.to_string(),
            name,
          }
        } else {
          Identity::Name {
            dir,
            name: value.to_string(),
          }
        };
      }
      "ans" => {
        out.answers.get_or_insert_with(|| value.to_string());
      }
      "alt" => {
        out.alt.get_or_insert_with(|| value.to_string());
      }
      "dup" => out.dup.push(value.to_string()),
      // A key this build does not know is a field added by a later one. `pc` says
      // whether the rules apply; ignoring the rest is what keeps a newer library
      // readable rather than unreadable.
      _ => {}
    }
  }
  if !ours {
    return Ok(None);
  }
  Ok(Some(out))
}

/// An integer field, with the name of the field in the complaint.
fn integer(key: &str, value: &str) -> Result<i64> {
  value
    .parse::<i64>()
    .with_context(|| format!("`{key}={value}` is not an integer"))
}

/// Read a provenance packet out of JPEG bytes — a whole file, or the first 64 KiB
/// of one, since the APP1 sits inside the first sixty-odd bytes.
///
/// `Ok(None)` and `Err` are different answers and only one of them is evidence
/// about the file. `NotFound` is the sole error `kamadak-exif` reports after
/// reaching the end of a JPEG, so on a prefix read it means the header structure
/// really did end inside the buffer; every other failure is either our read
/// running out of bytes or a block that cannot be parsed, and deciding between
/// *those* two is the reader's job, by trying again with more bytes. Nothing here
/// matches on error text.
pub fn from_exif(jpeg: &[u8]) -> Result<Option<Provenance>> {
  use exif::{Error as ExifError, In, Reader, Tag, Value};
  let mut cursor = Cursor::new(jpeg);
  let parsed = match Reader::new().read_from_container(&mut cursor) {
    Ok(exif) => exif,
    Err(ExifError::NotFound(_)) => return Ok(None),
    Err(error) => {
      return Err(
        Error::new(error).context("reading the EXIF in these bytes"),
      );
    }
  };
  // `Tag::UserComment` carries the Exif context, so it only matches when the entry
  // really is in the Exif SubIFD — the one place our reader cannot be fooled by a
  // tag parked in the wrong IFD.
  let Some(field) = parsed.get_field(Tag::UserComment, In::PRIMARY)
  else {
    return Ok(None);
  };
  // Typed UNDEFINED is what makes this our blob rather than somebody's sentence:
  // an ASCII `UserComment` is prose, and prose is not a packet.
  let Value::Undefined(bytes, _) = &field.value else {
    return Ok(None);
  };
  let Some(text) = charset_unwrap(bytes)? else {
    return Ok(None);
  };
  parse(&text)
}

/// A TIFF field: its tag, its type, the number of values, and their exact bytes.
#[derive(Clone)]
struct Field<'a> {
  tag: u16,
  typ: u16,
  count: u32,
  bytes: &'a [u8],
}

impl Field<'_> {
  /// ASCII, with the terminating NUL already in `text` — the count includes it.
  fn ascii(tag: u16, text: &str) -> Field<'_> {
    let bytes = text.as_bytes();
    Field {
      tag,
      typ: T_ASCII,
      count: bytes.len() as u32,
      bytes,
    }
  }

  fn undefined(tag: u16, bytes: &[u8]) -> Field<'_> {
    Field {
      tag,
      typ: T_UNDEFINED,
      count: bytes.len() as u32,
      bytes,
    }
  }
}

/// The bytes one TIFF type occupies.
fn type_size(typ: u16) -> usize {
  match typ {
    T_ASCII | T_UNDEFINED => 1,
    T_LONG => 4,
    _ => unreachable!("only ASCII, UNDEFINED and LONG are written"),
  }
}

/// Whether a field's value fits inside the entry's own four bytes.
fn is_inline(field: &Field<'_>) -> bool {
  field.count as usize * type_size(field.typ) <= 4
}

/// The size of an IFD on disk: the count, twelve bytes per entry, and the offset
/// of the next IFD.
fn ifd_len(entries: usize) -> usize {
  2 + 12 * entries + 4
}

/// A big-endian TIFF block: the header, IFD0 with its Exif SubIFD pointer, the
/// SubIFD, and the value data.
///
/// Every offset is relative to the start of this block, which is what makes the
/// block independent of where the APP1 ends up in a JPEG. Two details a reader
/// would not forgive, both owned by this function rather than by a caller: the
/// `0x8769` pointer is IFD0's own entry, and the SubIFD's next-IFD offset must be
/// zero — `kamadak-exif` fails the *whole* read with
/// `InvalidFormat("Unexpected next IFD")` if it is not, taking our packet with it.
fn tiff(ifd0: &[Field<'_>], exif: &[Field<'_>]) -> Vec<u8> {
  // Sorted here rather than trusted from a caller, because "ascending" is a
  // requirement some readers enforce and none of them explain politely.
  let mut ifd0 = ifd0.to_vec();
  ifd0.push(Field {
    tag: TAG_EXIF_IFD,
    typ: T_LONG,
    count: 1,
    // The offset is written by `write_ifd`, once it is known.
    bytes: &[0u8; 4],
  });
  ifd0.sort_by_key(|f| f.tag);
  let mut exif = exif.to_vec();
  exif.sort_by_key(|f| f.tag);

  let exif_at = (8 + ifd_len(ifd0.len())) as u32;
  let (at0, next) =
    offsets(&ifd0, exif_at + ifd_len(exif.len()) as u32);
  let (at1, _) = offsets(&exif, next);

  let mut out = Vec::new();
  out.extend_from_slice(b"MM");
  out.extend_from_slice(&0x002au16.to_be_bytes());
  out.extend_from_slice(&8u32.to_be_bytes());
  write_ifd(&mut out, &ifd0, &at0, Some(exif_at));
  write_ifd(&mut out, &exif, &at1, None);
  for (field, at) in
    ifd0.iter().zip(&at0).chain(exif.iter().zip(&at1))
  {
    if !is_inline(field) {
      // A wrong offset here is not a wrong value: it is a corrupt block, and
      // every reader will blame the photo. Asserted rather than debug-only for
      // the same reason the ceiling is checked — this function writes bytes no
      // later code looks at again.
      assert_eq!(
        out.len(),
        *at as usize,
        "the value of {:#06x} (type {}, count {}) landed at {} but was \
         promised {}",
        field.tag,
        field.typ,
        field.count,
        out.len(),
        at
      );
      out.extend_from_slice(field.bytes);
    }
  }
  out
}

/// Write one IFD. `pointer` is the offset of the Exif SubIFD, for the entry `tiff`
/// added to IFD0; `None` for the SubIFD itself, whose next-IFD offset is zero.
fn write_ifd(
  out: &mut Vec<u8>,
  entries: &[Field<'_>],
  at: &[u32],
  pointer: Option<u32>,
) {
  out.extend_from_slice(&(entries.len() as u16).to_be_bytes());
  for (field, at) in entries.iter().zip(at) {
    let fits = is_inline(field);
    let mut slot = [0u8; 4];
    if fits {
      if field.tag == TAG_EXIF_IFD {
        // The one field whose bytes are not known until the layout is, so it
        // comes in as an offset instead of as bytes.
        slot = pointer.unwrap_or(0).to_be_bytes();
      } else {
        slot[..field.bytes.len()].copy_from_slice(field.bytes);
      }
    }
    out.extend_from_slice(&field.tag.to_be_bytes());
    out.extend_from_slice(&field.typ.to_be_bytes());
    out.extend_from_slice(&field.count.to_be_bytes());
    if fits {
      // Short values live in the offset field itself, left-aligned as a
      // big-endian TIFF wants them.
      out.extend_from_slice(&slot);
    } else {
      out.extend_from_slice(&at.to_be_bytes());
    }
  }
  out.extend_from_slice(&0u32.to_be_bytes());
}

/// Where each out-of-line value goes, in the order the entries are written. Values
/// that fit in the entry itself get 0 and are never looked up.
fn offsets(entries: &[Field<'_>], start: u32) -> (Vec<u32>, u32) {
  let mut at = start;
  let mut out = Vec::with_capacity(entries.len());
  for field in entries {
    if is_inline(field) {
      out.push(0);
    } else {
      out.push(at);
      at += field.bytes.len() as u32;
    }
  }
  (out, at)
}

/// A stretch of JPEG header the walk recognised.
struct Segment {
  marker: u8,
  /// The bytes it covers: for a real segment, marker, length field and payload;
  /// for `FF` padding, just the pad byte; for a standalone marker, the two bytes
  /// of the marker itself.
  range: Range<usize>,
  /// An APP1 carrying a TIFF block — the segment this module owns.
  is_exif: bool,
}

/// Markers with no length field and no payload.
fn is_standalone(marker: u8) -> bool {
  marker == 0x01
    || (0xD0..=0xD7).contains(&marker)
    || marker == SOI
    || marker == EOI
}

/// The marker segments before the first scan, and where the header stopped.
///
/// Only the header is walked. Past `SOS` the bytes are entropy-coded data, where
/// an `FF` is byte stuffing rather than a marker, and nothing here needs to look
/// there. A header that stops making sense stops the *walk* rather than failing
/// it: everything from that point on is copied through untouched, so a file this
/// function cannot read is still a file.
///
/// Every byte the walk consumes lands inside a returned `Segment`, fill bytes and
/// zero-length markers included — they come back as segments of their own rather
/// than being stepped over. That is what makes the writers lossless: they rebuild
/// a file as prefix + segments + tail, so a gap here would be a byte silently
/// deleted from somebody's photo, and "splicing touches nothing but the packet"
/// would be true only of the files our own encoder writes.
fn header(jpeg: &[u8]) -> Result<(Vec<Segment>, usize)> {
  if jpeg.len() < 2 || jpeg[0..2] != [0xFF, SOI] {
    bail!("not a JPEG: no SOI marker at the start");
  }
  let mut at = 2;
  let mut segments = Vec::new();
  while at + 4 <= jpeg.len() {
    if jpeg[at] != 0xFF {
      break;
    }
    let marker = jpeg[at + 1];
    // A run of `FF` fill bytes ahead of a marker is legal padding: keep the one
    // byte as a segment and carry on. `FF 00` is not a marker and not padding —
    // it is byte stuffing, which belongs to scan data — so the walk stops short
    // of the `FF` rather than past it, leaving both to the tail.
    if marker == 0xFF {
      segments.push(Segment {
        marker,
        range: at..at + 1,
        is_exif: false,
      });
      at += 1;
      continue;
    }
    if marker == 0x00 {
      break;
    }
    if marker == EOI || marker == SOS {
      return Ok((segments, at));
    }
    if is_standalone(marker) {
      segments.push(Segment {
        marker,
        range: at..at + 2,
        is_exif: false,
      });
      at += 2;
      continue;
    }
    let len =
      u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]) as usize;
    // The length counts itself, so 2 is the smallest honest value.
    if len < 2 {
      break;
    }
    let end = at + 2 + len;
    if end > jpeg.len() {
      break;
    }
    segments.push(Segment {
      marker,
      range: at..end,
      is_exif: marker == APP1
        && jpeg[at + 4..end].starts_with(EXIF_ID),
    });
    at = end;
  }
  Ok((segments, at))
}

/// Append one marker segment.
fn put_segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
  out.push(0xFF);
  out.push(marker);
  out.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
  out.extend_from_slice(payload);
}

/// Put `block` into `jpeg` as an `Exif\0\0` APP1, after the JFIF APP0, dropping
/// any EXIF APP1 already in the file.
///
/// Splicing rather than encoding is the point. Three things touch a stamped file
/// after the run that made it, and each of them holds a finished JPEG: getting new
/// metadata into it through the encoder would mean decoding and re-encoding, so
/// every metadata touch would be one more lossy recompression — which is exactly
/// how provenance would end up perturbing the pixels a duplicate is matched on.
/// This reads, cuts, inserts, writes: same JPEG, no entropy-coded data touched.
pub fn splice_app1(jpeg: &[u8], block: &[u8]) -> Result<Vec<u8>> {
  let (segments, body) = header(jpeg)?;
  let payload = EXIF_ID.len() + block.len();
  if payload > MAX_SEGMENT_EXIF {
    bail!(
      "an APP1 carries at most {MAX_SEGMENT_EXIF} B of EXIF and this is \
       {payload} B; the payload ceiling is {MAX_PAYLOAD} B, so this is a bug \
       in the ceiling and not a big photo"
    );
  }
  // After the JFIF APP0 when the file opens with one — which is what our encoder
  // writes — and immediately after SOI when it does not.
  let after = match segments.first() {
    Some(first) if first.marker == APP0 => first.range.end,
    _ => 2,
  };
  let mut out = Vec::with_capacity(jpeg.len() + payload + 4);
  out.extend_from_slice(&jpeg[..after]);
  let mut exif = Vec::with_capacity(payload);
  exif.extend_from_slice(EXIF_ID);
  exif.extend_from_slice(block);
  put_segment(&mut out, APP1, &exif);
  for segment in &segments {
    // Everything the file had, in the order it had it: the segments before the
    // insertion point went out with the prefix, and our packet replaces whatever
    // EXIF was there rather than joining it.
    if segment.range.start < after || segment.is_exif {
      continue;
    }
    out.extend_from_slice(&jpeg[segment.range.clone()]);
  }
  out.extend_from_slice(&jpeg[body..]);
  Ok(out)
}

/// The exact inverse of [`splice_app1`]: the same JPEG with no EXIF APP1 in it.
///
/// This is what keeps "the model never sees provenance" true without a flag
/// threaded through three call sites. It matters most for the captioner, whose
/// bytes come off `out_path`: without it a `--re-describe` request would be built
/// out of a source path, and would hand the model its own previous answer to copy.
///
/// Bytes that were never stamped come back as they went in, without a copy. One
/// limitation, stated rather than papered over: the walk stops where a header stops
/// making sense, so a hand-mangled file could keep a packet beyond that point. The
/// files this tool writes are always clean, and a strip that failed on a photo
/// would break the other rule — metadata is never a reason a photo misbehaves.
pub fn strip_app1(jpeg: &[u8]) -> Result<Cow<'_, [u8]>> {
  let (segments, body) = header(jpeg)?;
  if !segments.iter().any(|s| s.is_exif) {
    return Ok(Cow::Borrowed(jpeg));
  }
  let mut out = Vec::with_capacity(jpeg.len());
  out.extend_from_slice(&jpeg[..2]);
  for segment in &segments {
    if segment.is_exif {
      continue;
    }
    out.extend_from_slice(&jpeg[segment.range.clone()]);
  }
  out.extend_from_slice(&jpeg[body..]);
  Ok(Cow::Owned(out))
}

/// What revisiting an already stamped file produced.
#[derive(Debug)]
pub struct Restamped {
  /// Whether the bytes carried a packet that could be read. `false` means the
  /// packet is new and holds only what the caller set — no `sha=`, because a pass
  /// that starts from a finished JPEG has nothing to compute one from. That is a
  /// degraded packet rather than a false one, and the caller says so.
  pub merged: bool,
  /// Fields the caller asked for that did not make it in, and why.
  pub dropped: Vec<(&'static str, Dropped)>,
}

/// Change what `edit` changes about the provenance in `jpeg`, and put it back.
///
/// This is the merge every revisit needs, and the merge is the whole point: a
/// caption pass that built a packet from scratch would blank the `sha=` and
/// `phash=` of every keeper it touched, replacing a record with a caption. So the
/// file is read, handed over, and rewritten through the same [`splice_app1`] that
/// wrote it the first time — which is also why revisits are byte-comparable.
///
/// Nothing is invented on the way through. A packet this build cannot read at all
/// is an `Err`, deliberately: the caller has not written its column either, so the
/// next pass does the work again rather than leaving a file that claims to have
/// been stamped when it was not.
///
/// One packet per file, always: [`splice_app1`] replaces whatever EXIF APP1 was
/// there rather than joining it. For the files this tool writes that is never in
/// play, and it is the behaviour the README promises — no camera metadata survives
/// an output. But it means pointing `--describe` at a folder of camera JPEGs swaps
/// their EXIF for ours, GPS and makernote included, which is worth knowing before
/// the run rather than after.
///
/// Worth knowing before fields are added: `parse` ignores keys it does not know, so
/// a rewrite by an older build drops them. That is why a new field means a new
/// [`PAYLOAD_VERSION`] — an older build then refuses the packet loudly instead of
/// quietly re-writing it shorter.
pub fn restamp(
  jpeg: &[u8],
  edit: impl FnOnce(&mut Provenance),
) -> Result<(Vec<u8>, Restamped)> {
  let (mut prov, merged) = match from_exif(jpeg)? {
    Some(prov) => (prov, true),
    None => (Provenance::default(), false),
  };
  edit(&mut prov);
  let block = prov.to_exif()?;
  let stamped = splice_app1(jpeg, &block.tiff)?;
  Ok((
    stamped,
    Restamped {
      merged,
      dropped: block.dropped,
    },
  ))
}

/// Put stamped bytes back into the file they came from.
///
/// By way of a `.part` file, so a run killed mid-write leaves the old JPEG
/// standing rather than a truncated one that looks stamped — the same pattern as
/// `pipeline::write_output`, for the case where the name is already chosen and
/// only the bytes change. Both passes that revisit a keeper write through here:
/// "one function owns every stamped byte" is a claim about files as well as about
/// the packet inside them, and a half-written JPEG is the way that claim breaks.
pub fn write_stamped(path: &Path, jpeg: &[u8]) -> Result<()> {
  let tmp = path.with_extension("jpg.part");
  std::fs::write(&tmp, jpeg)
    .with_context(|| format!("writing {}", tmp.display()))?;
  std::fs::rename(&tmp, path)
    .with_context(|| format!("replacing {}", path.display()))
}

/// Change the source a stamped file names, and nothing else.
///
/// Asked when the *row* a keeper belongs to has moved: the JPEG stays in `final/`
/// under the same name while the photo it came from lives somewhere else now, and
/// the packet would go on naming a path that no longer exists. `source` is the new
/// spelling of the same file, so this is a correction, not a rewrite of history.
///
/// Three things it deliberately does not do.
///
/// **It keeps the file's own form.** A packet that says `src=` gets a new whole
/// path and one that says `dir=` and `name=` gets a new digest and the same
/// basename; `[output] identity` is not consulted, because a file's form is told by
/// the file. Loosening a library is still a re-encode (`--re-ask`) and nothing here
/// takes that decision away from the operator — least of all as a side effect of a
/// directory rename.
///
/// **It writes nothing when it has nothing to say.** A packet in the `none` form
/// claims nothing about where the photo came from, so there is nothing to correct;
/// a file with no packet at all is left exactly as it is, because a pass that
/// starts from a finished JPEG cannot compute a `sha=` and seeding one here would
/// duplicate what the cluster pass already does with the row in hand.
///
/// **It compares before it writes.** The rename of a parent directory can touch
/// thirty thousand sources at once, and after the first run every one of their
/// packets already says the new path. `wrote == false` means these bytes already
/// told the truth, which is what makes a run that learned nothing leave the
/// library's timestamps alone.
///
/// `size=` and `mtime=` are left alone even when they have gone stale. They are a
/// hint for a rebuild with no source tree mounted, and the row holds the live cache
/// key; rewriting every keeper in the library to keep a *hint* current on a night
/// an rsync moved mtimes about is exactly the write-for-nothing this function's
/// whole design argues against. A rebuild that reads stale ones back costs one read
/// pass on the next run, which is the same bounded tax the salt is worth.
///
/// A rename is the one packet edit that can make a payload *longer*, so it is the one
/// that can cause a drop on its own account — a `plain` path twice the length of the
/// old one pushes `ans` or `alt` over the ceiling. Those come back in [`Retitled`] for
/// the caller to say out loud: degrading is the designed outcome, silence is not.
pub fn retitle(
  path: &Path,
  source: &str,
  salt: &str,
) -> Result<Retitled> {
  let jpeg = std::fs::read(path)
    .with_context(|| format!("reading {}", path.display()))?;
  let Some(prov) = from_exif(&jpeg)? else {
    return Ok(Retitled::default());
  };
  // The form the file is in, or nothing to correct.
  let Some(form) = prov.identity.form() else {
    return Ok(Retitled::default());
  };
  let want = form.identity(salt, Path::new(source));
  if prov.identity == want {
    return Ok(Retitled::default());
  }
  let (stamped, rest) =
    restamp(&jpeg, |p| p.identity = want.clone())?;
  if stamped == jpeg {
    return Ok(Retitled {
      dropped: rest.dropped,
      ..Default::default()
    });
  }
  write_stamped(path, &stamped)?;
  Ok(Retitled {
    wrote: true,
    bytes: Some(stamped.len() as i64),
    dropped: rest.dropped,
  })
}

/// What [`retitle`] did to one keeper.
#[derive(Default)]
pub struct Retitled {
  /// Whether the file was rewritten at all.
  pub wrote: bool,
  /// The keeper's size, when it changed: the row's `out_bytes` is a claim about this
  /// exact file, and a longer path makes a longer packet. The writer knows the number,
  /// so this goes out with the bytes rather than being read back off the disk — the
  /// same shape `cluster::write` and `describe_one` hand back, which is what keeps
  /// "how big is the file I just wrote" one expression across the four passes that
  /// rewrite a finished JPEG.
  pub bytes: Option<i64>,
  /// Fields that no longer fit once the new identity went in. Written rather than
  /// hidden: the photo still exists and still routes the same, but the packet is
  /// shorter than the manifest, and `check` is the only other thing that could say so.
  pub dropped: Vec<(&'static str, Dropped)>,
}

/// The one character a `src_path` starts with when it is not a path at all.
///
/// A real path starts with `/` (or a drive letter), so this prefix cannot collide
/// with one, cannot match the root prefixes `mark_gone` compares against, and is
/// obvious in a `.tsv`, a `check` listing or a `sqlite3` prompt as the thing it is:
/// a photo whose source this tool has not been able to name *yet*.
pub const PENDING: char = '#';

/// Whether this `src_path` is a placeholder rather than a place.
///
/// The cascade treats the two differently on purpose: a real path that has gone
/// missing has to be inside a folder the run read to prove a move, while a
/// placeholder is an admission that nothing is known, so any real path is an
/// improvement on it. See [`crate::pipeline`]'s rename rule.
pub fn is_pending(src: &str) -> bool {
  src.starts_with(PENDING)
}

impl Identity {
  /// The path this identity names, given a way to turn a `dir=` digest back into
  /// the directory it was made from.
  ///
  /// `plain` needs nothing — the path *is* the claim — and `none` can never answer,
  /// which is that mode's named cost rather than a bug to work around.
  ///
  /// This is v3 step 6's other direction: a directory digest resolving to a real
  /// path "without reading a single file", because the digest was computed over the
  /// spelled-out directory and the caller is standing in it.
  ///
  /// Private, with [`Identity::row_key`] the one public way to key a photo: resolving
  /// an identity and falling back when it will not resolve is one decision, and a
  /// caller that reaches the first half on its own has to answer the second one
  /// itself, two readers apart.
  fn source(
    &self,
    dirs: &HashMap<String, PathBuf>,
  ) -> Option<String> {
    match self {
      Identity::Plain(path) => Some(path.clone()),
      Identity::Name { dir, name } => dirs
        .get(dir)
        .map(|parent| parent.join(name))
        .map(|path| path.to_string_lossy().into_owned()),
      Identity::Content => None,
    }
  }

  /// What a row is keyed by when this identity cannot be turned into a path.
  ///
  /// A row needs a unique key and a `rebuild` with no source tree mounted has only
  /// what the JPEG says, which in the default form is a digest and a basename. So
  /// the digest goes into the key verbatim, and the cascade — which resolves sources
  /// by content hash, and is allowed to rename a row keyed by a placeholder precisely
  /// because a placeholder claims nothing — turns it into a path the first time it
  /// sees the real one with a mount available. That is the whole of "the row is
  /// rebuilt carrying the digest and the cascade fills in the path on the next run".
  ///
  /// `sha` is the fallback for the `none` form, which says nothing about where a
  /// photo came from: identity is content only, so content is what the key holds.
  /// `None` for a `plain` identity, which always resolves and so never needs one, and
  /// for a content identity with no hash — the case [`Identity::row_key`] hands to
  /// the caller.
  fn pending(&self, sha: Option<&str>) -> Option<String> {
    match self {
      Identity::Plain(_) => None,
      Identity::Name { dir, name } if name.is_empty() => {
        Some(format!("{PENDING}dir={dir}"))
      }
      Identity::Name { dir, name } => {
        Some(format!("{PENDING}dir={dir}/{name}"))
      }
      Identity::Content => {
        sha.map(|sha| format!("{PENDING}sha={sha}"))
      }
    }
  }

  /// The key a manifest row is written under for a photo this identity describes: the
  /// source path when something resolves one, and the placeholder `pending` spells
  /// when nothing does.
  ///
  /// Every reader of a library keys through here rather than calling `source` and
  /// `pending` itself, because those two are one decision — the JPEG and the
  /// `decisions.tsv` line written about the same photo have to fall back the same way
  /// or the two never meet, and a rebuild reports one photo twice under two keys.
  ///
  /// `None` is the one photo neither half can name: no path, no digest, no content
  /// hash. What that costs is spelled by the caller's last handle on it —
  /// [`pending_out`] for a JPEG, [`pending_record`] for a record line — which is the
  /// only difference between the two readers left.
  pub fn row_key(
    &self,
    sha: Option<&str>,
    dirs: &HashMap<String, PathBuf>,
  ) -> Option<String> {
    self.source(dirs).or_else(|| self.pending(sha))
  }

  /// Where the source came from, spelled for a *record* rather than for a packet:
  /// one `;`-joined cell that says which form it is in — `src=<path>`, or `dir=` and
  /// `name=` — and nothing at all for the `none` form.
  ///
  /// [`parse_identity`], immediately below, is its inverse, and the two are the whole
  /// codec of the `identity` column of `decisions.tsv` and of the tail of a `dup=`
  /// line. Three passes meet on that text: [`crate::export`] writes it for a record,
  /// [`crate::cluster`] writes it for a keeper's duplicates, and [`crate::rebuild`]
  /// reads both — the second through [`crate::cluster::parse_name`]. A drift between
  /// the writer and the reader is the worst kind of bug this tool has: it is invisible
  /// until the manifest is gone, it costs the exclusions in the record rather than
  /// erroring, and it reports success the whole way. So the spelling lives beside the
  /// keys, where the three forms are one `match` rather than three.
  pub fn record(&self) -> String {
    match self {
      Identity::Plain(path) => format!("src={path}"),
      Identity::Name { dir, name } => {
        format!("dir={dir};name={name}")
      }
      // `none` claims nothing about where a photo came from, and an empty cell says
      // that rather than a zero or an "unknown" that reads like a value.
      Identity::Content => String::new(),
    }
  }
}

/// The placeholder for a JPEG that names nothing at all: `#out=<its own file name>`.
///
/// A packet with no path, no digest and no content hash is a file that cannot say
/// where it came from *or* what it is, so the last thing that can make its row unique
/// is the file it was read out of — which at least keeps two such photos apart.
/// [`crate::rebuild`] is the only reader that meets one, and only for a file stamped
/// by a `none` build that had no sha to write.
pub fn pending_out(jpeg: &str) -> String {
  format!("{PENDING}out={jpeg}")
}

/// The placeholder for a `decisions.tsv` line that names nothing at all: `#tsv`.
///
/// The record-side twin of [`pending_out`], with no file name to borrow: a photo that
/// failed before decoding carries no hashes, and in a `none` library its identity cell
/// is empty too. Every such line therefore shares one key, so a rebuild writes the
/// first and drops the rest — and says so as it goes, the way it says so when two
/// files claim one photo, because a failure with neither a hash nor an identity is a
/// row nothing can tell apart from another, least of all itself.
pub fn pending_record() -> String {
  format!("{PENDING}tsv")
}

/// An identity read back out of its `;`-joined spelling: `src=<path>`, or
/// `dir=<digest>` and `name=<basename>`.
///
/// [`Identity::record`] is the writer, and the two spellings this reads — a `dup=`
/// line's tail and a `decisions.tsv` identity cell — are the same text, which is what
/// makes this worth one function rather than two: a reader that drifts from the writer
/// would quietly stop matching its own files. The `d=<hamming>` field a cluster line
/// carries is ignored here — it is the distance, not the identity — and so is any key
/// this build does not know.
///
/// Text that names nothing at all comes back as [`Identity::Content`], which is the
/// `none` form and not a parse failure: nothing here may turn a value it does not
/// recognise into a claim. A basename containing `;` is the one input that does not
/// survive the round trip; the writer has the same limit, so a file and a record built
/// from it are wrong the same way rather than differently.
pub fn parse_identity(text: &str) -> Identity {
  if let Some(path) = text.strip_prefix("src=") {
    return Identity::Plain(path.to_string());
  }
  let mut dir = None;
  let mut name = None;
  for field in text.split(';') {
    match field.split_once('=') {
      Some(("dir", value)) => dir = Some(value.to_string()),
      Some(("name", value)) => name = Some(value.to_string()),
      _ => {}
    }
  }
  match dir {
    Some(dir) => Identity::Name {
      dir,
      name: name.unwrap_or_default(),
    },
    None => Identity::Content,
  }
}

/// How much of a file a provenance read looks at before it decides anything.
///
/// The APP1 sits inside the first sixty-odd bytes — SOI, a twenty-byte JFIF APP0,
/// then ours — so one read of this much finds a packet this tool wrote, and that
/// is what makes reading a library back cheap: thirty thousand keepers is roughly
/// 120 MB of sequential reads, seconds on an SSD or a NAS, and no pixel decode
/// anywhere in it. Three orders of magnitude more than the packet needs, because
/// the alternative to a prefix that cannot miss one is a reader that opens every
/// file twice.
const PREFIX: usize = 64 * 1024;

/// What one read of a file's provenance concluded.
///
/// Three answers, because there are three things a file can be to this tool and
/// only one of them is evidence about the file: ours, not ours, or unreadable.
/// The distinction is the whole reason [`read_provenance`] exists rather than
/// handing callers `from_exif` and a `Vec<u8>` — a share that timed out would
/// otherwise read as "no provenance", and a sweep that believes that is one
/// `rebuild` away from calling a photo library a folder of orphans and starting it
/// over.
#[derive(Debug)]
pub enum Reading {
  /// These bytes carry a packet, and it parsed. Boxed because a provenance is
  /// eleven fields' worth of strings and this enum is returned one per file read:
  /// the difference is 248 bytes a variant or 8, and a sweep over thirty thousand
  /// files is exactly where that shows up.
  Provenanced(Box<Provenance>),
  /// A JPEG whose structure ended inside what we read, holding no packet: an
  /// orphan, a file stamped by a build that wrote none, or somebody else's photo
  /// under one of our names. Evidence about the file.
  Absent,
  /// We could not tell. Never counted as [`Reading::Absent`], and never the
  /// reason a photo is treated as any particular thing.
  Unreadable(Error),
}

/// What the first [`PREFIX`] bytes said, including the one thing a prefix on its
/// own cannot say.
#[derive(Debug)]
enum Probe {
  Found(Box<Provenance>),
  /// The file ended, inside the prefix, with no packet in it.
  Absent,
  /// Our buffer ran out. A fact about the read, so it is never an answer a caller
  /// is given — it is the reason there is a second read after it.
  Short,
  /// The file ended inside the prefix and the packet in it would not parse.
  Broken(Error),
}

/// Read the provenance out of a file on disk: one 64 KiB read for every file this
/// tool stamped, and one more only for the files it did not.
///
/// `kamadak-exif`'s walk starts at `SOI`, steps segment by segment, and hands back
/// the first APP1 whose payload begins `Exif\0\0`, so a stamped file answers
/// within three segments and the buffer is nowhere near exhausted: no pixel
/// decode, no `image` call, no second TIFF parser of our own.
///
/// The escalation is what makes this honest rather than merely fast. That walk
/// does *not* stop at `SOS` — skipping scan data is left to a main loop that this
/// function never enters — so a JPEG with no `Exif` APP1 in it keeps hunting
/// markers through entropy-coded data, where an `FF 00` pair is byte stuffing and
/// falls through the same `continue`. It reports `NotFound`, the one error
/// [`from_exif`] reads as "no packet", only once it has seen `EOI`. A file with
/// more than a prefix of scan data in front of its `EOI` therefore runs off the
/// end of the buffer and answers `InvalidFormat("Broken JPEG file")`, which is
/// precisely what a genuinely truncated file answers. A prefix cannot tell those
/// apart; a whole file can.
///
/// So the cost stays where this plan wanted it. In a stamped library nothing is
/// ever escalated, because nothing is inconclusive: escalation runs on the files
/// that are not ours, which are the minority every later caller is reading
/// anyway.
pub fn read_provenance(path: &Path) -> Reading {
  match probe(path) {
    Ok(Probe::Found(prov)) => Reading::Provenanced(prov),
    Ok(Probe::Absent) => Reading::Absent,
    Ok(Probe::Broken(error)) => Reading::Unreadable(error),
    // The one second read here: at most one full read of each JPEG that is not
    // ours, and none of ours.
    Ok(Probe::Short) => match std::fs::read(path) {
      Err(error) => unreadable(path, error),
      Ok(all) => match from_exif(&all) {
        Ok(Some(prov)) => Reading::Provenanced(Box::new(prov)),
        // The walk saw the whole file end and found nothing: an absent packet,
        // which is what this step exists to be able to say.
        Ok(None) => Reading::Absent,
        Err(error) => Reading::Unreadable(error),
      },
    },
    Err(error) => Reading::Unreadable(error),
  }
}

/// The first [`PREFIX`] bytes of `path`, and what they said about it.
///
/// A read of *fewer* bytes than asked for is the whole file, and that is what
/// separates the two failures: an error after a short read is a photo that cannot
/// be parsed, while an error after a full one only means we stopped reading before
/// the file did.
fn probe(path: &Path) -> Result<Probe> {
  let mut file = File::open(path)
    .with_context(|| format!("opening {}", path.display()))?;
  let mut head = Vec::new();
  let read = file
    .by_ref()
    .take(PREFIX as u64)
    .read_to_end(&mut head)
    .with_context(|| format!("reading {}", path.display()))?;
  match from_exif(&head) {
    Ok(Some(prov)) => Ok(Probe::Found(Box::new(prov))),
    // The walk reports `NotFound` at `EOI` and nowhere else, so the structure
    // really did end inside what we had.
    Ok(None) => Ok(Probe::Absent),
    Err(error) if read < PREFIX => Ok(Probe::Broken(error)),
    Err(_) => Ok(Probe::Short),
  }
}

/// The one sentence for a file that could not be read at all, so an I/O failure
/// and a packet that will not parse reach a caller in the same shape.
fn unreadable(path: &Path, error: IoError) -> Reading {
  Reading::Unreadable(
    Error::new(error).context(format!("reading {}", path.display())),
  )
}

/// A JPEG with a JFIF APP0 and a scan, and no pixels worth the name: enough for
/// the tests that care about segments rather than about decoding one.
#[cfg(test)]
pub(crate) fn fake_jpeg() -> Vec<u8> {
  let mut out = vec![0xFF, SOI];
  let mut app0 = b"JFIF\0".to_vec();
  app0.extend_from_slice(&[1, 2, 0, 0, 1, 0, 1, 0, 0]);
  put_segment(&mut out, APP0, &app0);
  put_segment(
    &mut out,
    SOS,
    &[0x00, 0x0B, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00],
  );
  // Scan data, byte stuffing included: an `FF 00` pair is data, not a marker.
  out.extend_from_slice(&[0x12, 0x34, 0xFF, 0x00, 0x56, 0x78]);
  out.extend_from_slice(&[0xFF, EOI]);
  out
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::phash;
  use exif::Value;
  use image::codecs::jpeg::JpegEncoder;
  use image::RgbImage;
  use std::path::PathBuf;
  use std::sync::atomic::{AtomicUsize, Ordering};

  /// A file on disk for the reader to open, and the promise that it is gone by
  /// the end. The name is unique per call rather than per `name`: tests run in
  /// parallel, and two of them asking for the same one would read each other's
  /// bytes back.
  struct TempFile(PathBuf);

  static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

  impl TempFile {
    fn new(name: &str, bytes: &[u8]) -> Self {
      let path = std::env::temp_dir().join(format!(
        "pc-provenance-{}-{}-{name}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::SeqCst)
      ));
      std::fs::write(&path, bytes).unwrap();
      Self(path)
    }
  }

  impl Drop for TempFile {
    fn drop(&mut self) {
      let _ = std::fs::remove_file(&self.0);
    }
  }

  /// A real JPEG, encoded the way `encode_jpeg` encodes one: raw pixels at
  /// quality 92, and nothing in front but a JFIF APP0.
  fn real_jpeg(side: u32) -> Vec<u8> {
    let img = RgbImage::from_fn(side, side, |x, y| {
      // Noisy rather than a gradient: a smooth one compresses to a few kilobytes
      // and would make the prefix test vacuous.
      let n = x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663);
      image::Rgb([
        (n % 251) as u8,
        (n / 7 % 253) as u8,
        (n / 13 % 257) as u8,
      ])
    });
    let mut buf = Vec::new();
    JpegEncoder::new_with_quality(&mut buf, 92)
      .encode_image(&img)
      .unwrap();
    buf
  }

  fn prov() -> Provenance {
    Provenance {
      fmt: Some("heic".into()),
      size: Some(4_812_390),
      mtime_ns: Some(1_720_980_622_000_000_000),
      sha256: Some("b".repeat(64)),
      phash: Some("a1b2c3d4e5f60718".into()),
      taken: Some("20240714-143022".into()),
      answers: Some(r#"{"blur":0.02,"portrait":0.91}"#.into()),
      alt: Some(
        "Two people lean on a railing with grey water behind them."
          .into(),
      ),
      dup: vec![],
      identity: Identity::Name {
        dir: "9f2c8ab13c4d5e6f".into(),
        name: "DSC_0412.CR3".into(),
      },
    }
  }

  fn stamp_of(p: &Provenance, jpeg: &[u8]) -> Vec<u8> {
    splice_app1(jpeg, &p.to_exif().unwrap().tiff).unwrap()
  }

  /// The payload's lines as they would be written, which is the cheapest way to
  /// assert that a field is *absent* rather than merely empty.
  fn text_of_lines(p: &Provenance) -> String {
    render(&p.lines_to_write().unwrap().pairs)
  }

  /// The round trip the whole step rests on: encode, splice, and parse the
  /// *resulting bytes*. Feeding the parser the block `to_exif` returned instead
  /// would stay green when the writer silently dropped the marker, which is the
  /// one bug this test exists to catch.
  #[test]
  fn a_stamped_jpeg_reads_back_as_the_same_provenance() {
    let unstamped = real_jpeg(96);
    let stamped = stamp_of(&prov(), &unstamped);
    assert!(
      stamped.len() > unstamped.len(),
      "it has to be *in* there"
    );
    assert_eq!(from_exif(&stamped).unwrap().as_ref(), Some(&prov()));

    // The bytes before the stamp carried no packet at all, which is what makes
    // `Ok(None)` mean something rather than "the read went wrong".
    assert_eq!(from_exif(&unstamped).unwrap(), None);
  }

  /// Step 3's reader is going to hand `from_exif` the first 64 KiB of a file and
  /// nothing more. This is the fact that lets it.
  #[test]
  fn the_first_64_kib_is_enough_to_read_the_packet() {
    let unstamped = real_jpeg(700);
    assert!(
      unstamped.len() > 64 * 1024,
      "the prefix has to be a real prefix: {} B",
      unstamped.len()
    );
    let stamped = stamp_of(&prov(), &unstamped);
    assert_eq!(
      from_exif(&stamped[..64 * 1024]).unwrap().as_ref(),
      Some(&prov())
    );
  }

  #[test]
  fn each_identity_form_writes_what_it_names_and_nothing_more() {
    let plain = Provenance {
      identity: Identity::Plain("/photos/source-a/a.jpg".into()),
      ..prov()
    };
    let named = prov();
    let content = Provenance {
      identity: Identity::Content,
      ..prov()
    };

    let text = text_of_lines(&plain);
    assert!(text.contains("src=/photos/source-a/a.jpg\n"), "{text}");
    assert!(
      !text.contains("dir=") && !text.contains("name="),
      "one form per file: {text}"
    );
    let named_text = text_of_lines(&named);
    assert!(named_text.contains("dir=9f2c8ab13c4d5e6f\n"));
    assert!(named_text.contains("name=DSC_0412.CR3\n"));
    assert!(!named_text.contains("src="));
    let bare = text_of_lines(&content);
    assert!(!bare.contains("src=") && !bare.contains("dir="));
    assert!(!bare.contains("name="), "not even an empty one: {bare}");

    // And each reads back as the form it was written in, with no config in sight.
    for p in [&plain, &named, &content] {
      let stamped = stamp_of(p, &real_jpeg(48));
      assert_eq!(from_exif(&stamped).unwrap().as_ref(), Some(p));
    }
  }

  /// One source, three forms, and an argument about which half of the path each
  /// of them hides.
  #[test]
  fn the_three_forms_of_one_source() {
    let salt = "9f2c8ab13c4d5e6f";
    let zoo =
      "/photos/event-b";
    let ann = "/photos/source-b/Pictures";
    // Two sources in one folder: the basename is the only thing that differs,
    // which is exactly why the basename is the part left in the clear.
    let one = Path::new(zoo).join("DSC_0412.CR3");
    let two = Path::new(zoo).join("DSC_0413.CR3");

    assert_eq!(
      IdentityForm::Plain.identity(salt, &one),
      Identity::Plain(format!("{zoo}/DSC_0412.CR3")),
      "`plain` is the whole path, and the whole tree with it"
    );
    assert_eq!(
      IdentityForm::None.identity(salt, &one),
      Identity::Content,
      "`none` claims nothing at all"
    );

    let Identity::Name { dir, name } =
      IdentityForm::Name.identity(salt, &one)
    else {
      panic!("`name` writes the `name` form");
    };
    assert_eq!(name, "DSC_0412.CR3", "a handle you can `find` for");
    assert_eq!(dir, dir_digest(salt, zoo));
    let Identity::Name { dir: same, .. } =
      IdentityForm::Name.identity(salt, &two)
    else {
      panic!("`name` writes the `name` form");
    };
    assert_eq!(
      dir, same,
      "and every photo in one folder carries one digest, because the digest is \
       of the folder and not of the file"
    );
    assert_ne!(
      dir,
      dir_digest(salt, ann),
      "two folders are two digests, so a `dir=` still groups by tree"
    );
    for secret in ["Alan", "Ann", "ExampleLocation", "2008", "mnt"] {
      assert!(
        !dir.contains(secret),
        "the digest is not a spelling of {secret}"
      );
    }
  }

  /// A path with a space and an `=` in it is the reason the payload is line
  /// oriented and the value is everything after the first `=`.
  #[test]
  fn a_value_is_everything_after_the_first_equals_sign() {
    let p = Provenance {
      identity: Identity::Plain(
        "/mnt/share/2024 = best year/DSC 0412.CR3".into(),
      ),
      ..prov()
    };
    let stamped = stamp_of(&p, &real_jpeg(48));
    assert_eq!(from_exif(&stamped).unwrap().as_ref(), Some(&p));
  }

  /// Non-ASCII is allowed to cost the payload its own doubling of bytes, but not
  /// a lie about its charset — which is also what every other tool assumes.
  #[test]
  fn a_non_ascii_path_round_trips_through_the_utf16_charset() {
    let p = Provenance {
      identity: Identity::Plain(
        "/photos/照片/Éxample/示例/DSC_0412.CR3".into(),
      ),
      ..prov()
    };
    let stamped = stamp_of(&p, &real_jpeg(48));
    assert_eq!(from_exif(&stamped).unwrap().as_ref(), Some(&p));

    let lines = p.lines_to_write().unwrap();
    assert!(
      lines.dropped.is_empty(),
      "32 KiB is room for a path: {:?}",
      lines.dropped
    );
    let value = charset_wrap(&render(&lines.pairs));
    assert!(
      value.starts_with(UNICODE_CHARSET),
      "the charset says UTF-16, which is what every other tool assumes"
    );
    assert_eq!(
      charset_unwrap(&value).unwrap().as_deref(),
      Some(&*text_of_lines(&p))
    );
  }

  #[test]
  fn too_long_drops_ans_then_alt_then_dup_and_still_writes_a_photo() {
    // Just over the ceiling with `ans` alone worth dropping.
    let slight = Provenance {
      identity: Identity::Plain("x".repeat(30_000)),
      answers: Some("a".repeat(3_000)),
      ..prov()
    };
    let block = slight.to_exif().unwrap();
    assert_eq!(block.dropped, [("ans", Dropped::TooLong)]);
    let back = from_exif(&stamp_of(&slight, &real_jpeg(48)))
      .unwrap()
      .unwrap();
    assert_eq!(back.alt, slight.alt, "and nothing else went");
    assert_eq!(back.answers, None);

    // Over it by enough to need all three stages.
    let far = Provenance {
      identity: Identity::Plain("x".repeat(20 * 1024)),
      answers: Some("a".repeat(2_048)),
      alt: Some("b".repeat(2_048)),
      dup: vec!["d".repeat(4_096); 4],
      ..prov()
    };
    let block = far.to_exif().unwrap();
    assert_eq!(
      block.dropped,
      [
        ("ans", Dropped::TooLong),
        ("alt", Dropped::TooLong),
        ("dup", Dropped::TooLong)
      ]
    );
    let back =
      from_exif(&stamp_of(&far, &real_jpeg(48))).unwrap().unwrap();
    assert_eq!(back.sha256, far.sha256);
    assert_eq!(back.identity, far.identity);
    assert_eq!(back.alt, None);
    assert_eq!(back.answers, None);
    // Dropping stops the moment the payload fits, so the earliest `dup` entries
    // survive and the tail goes — which is the same shape as the cap v3 step 4 puts
    // on the list, and degrades the same way: an unlisted source is caught by the
    // perceptual hash rather than lost.
    assert!(
      back.dup.len() < far.dup.len(),
      "some of them went: {} of {}",
      back.dup.len(),
      far.dup.len()
    );
    assert_eq!(
      back.dup,
      far.dup[..back.dup.len()],
      "kept from the front"
    );
    assert_eq!(
      back.phash, far.phash,
      "the cheap facts survive the drops"
    );
  }

  /// Hard failure is left for what cannot be dropped, and it names what is left
  /// so the operator can see which field is the unreasonable one.
  #[test]
  fn a_payload_that_will_not_fit_after_the_drops_is_refused() {
    let far = Provenance {
      identity: Identity::Plain("x".repeat(MAX_PAYLOAD + 1)),
      alt: Some("b".repeat(4_096)),
      dup: vec!["d".repeat(4_096)],
      ..prov()
    };
    let err = far.to_exif().unwrap_err().to_string();
    assert!(err.contains("nothing left to drop"), "{err}");
    assert!(
      err.contains("pc fmt size mtime sha phash taken src"),
      "{err}"
    );
  }

  /// A field that cannot be encoded is left out and reported, the way a path that
  /// is not valid UTF-8 is skipped rather than keyed lossily. What must not happen
  /// is a truncated value that reads as a complete one.
  #[test]
  fn a_value_holding_a_newline_is_left_out_and_reported() {
    let p = Provenance {
      alt: Some("two lines\nof caption".into()),
      ..prov()
    };
    let block = p.to_exif().unwrap();
    assert_eq!(block.dropped, [("alt", Dropped::Newline)]);
    let stamped = stamp_of(&p, &real_jpeg(48));
    let back = from_exif(&stamped).unwrap().unwrap();
    assert_eq!(back.alt, None, "absent, not truncated");
    assert_eq!(
      back.sha256, p.sha256,
      "the rest of the packet is intact"
    );
    assert!(
      !stamped
        .windows(b"of caption".len())
        .any(|w| w == b"of caption"),
      "and none of it reached the file"
    );
  }

  /// "No packet in these bytes" and "a packet I could not parse" are an `Option`
  /// and a `Result`, not one collapsed answer: v3 step 3's three-way decision is
  /// drawn from this line, and it has to be drawn here rather than at a call site
  /// that has not been written yet.
  #[test]
  fn no_packet_and_an_unreadable_packet_are_different_answers() {
    // Absent: nothing but a JFIF APP0; a second APP1 that is somebody else's; and
    // a real EXIF packet with no `pc=` line in it.
    assert_eq!(from_exif(&fake_jpeg()).unwrap(), None);
    let mut xmp = fake_jpeg();
    let payload = b"http://ns.adobe.com/xap/1.0/\0";
    xmp.splice(2..2, segment_bytes(APP1, payload));
    assert_eq!(from_exif(&xmp).unwrap(), None);
    assert_eq!(from_exif(&empty_tiff_in_app1()).unwrap(), None);
    // A charset that is not ours is somebody else's comment.
    assert_eq!(
      charset_unwrap(b"UTF-8\0\0\0somebody's holiday").unwrap(),
      None
    );

    // Present and broken: ours, so the answer is an error and not an absence.
    assert!(parse("pc=1\nsize=not-a-number\n").is_err());
    assert!(parse("pc=2\nsha=deadbeef\n").is_err());
    assert!(charset_unwrap(b"ASCII\0\0\0\xff\xfe").is_err());

    // Ours, and a structure a strict reader refuses: `kamadak-exif` fails the
    // *whole* read when the Exif SubIFD's next-IFD offset is not zero, which is
    // why `tiff` writes zero and why this is an error rather than a shrug.
    let mut tiff = prov().to_exif().unwrap().tiff;
    let at = sub_ifd_next(&tiff);
    tiff[at] = 1;
    let stamped = splice_app1(&fake_jpeg(), &tiff).unwrap();
    assert!(
      from_exif(&stamped).is_err(),
      "a stray next-IFD offset takes our packet down with it"
    );
  }

  #[test]
  fn a_line_with_no_equals_sign_is_ignored() {
    // A trailing newline is the ordinary case, not a field.
    assert_eq!(
      parse("pc=1\nsha=deadbeef\n").unwrap().unwrap().sha256,
      Some("deadbeef".into())
    );
    assert_eq!(
      parse("pc=1\ngarbage\n").unwrap().unwrap().sha256,
      None
    );
  }

  #[test]
  fn stamping_twice_is_byte_identical_and_a_second_packet_replaces_the_first(
  ) {
    let block = prov().to_exif().unwrap();
    let once = splice_app1(&real_jpeg(96), &block.tiff).unwrap();
    let twice = splice_app1(&once, &block.tiff).unwrap();
    assert_eq!(
      once, twice,
      "v3 step 4's compare-before-write rests on this"
    );

    let other = Provenance {
      alt: Some("A different caption entirely.".into()),
      ..prov()
    };
    let replaced =
      splice_app1(&once, &other.to_exif().unwrap().tiff).unwrap();
    assert_eq!(from_exif(&replaced).unwrap().as_ref(), Some(&other));
    assert_eq!(
      exif_packets(&replaced),
      1,
      "one packet per file, always"
    );
  }

  #[test]
  fn strip_is_the_exact_inverse_of_splice() {
    let unstamped = real_jpeg(96);
    let stamped = stamp_of(&prov(), &unstamped);
    assert_ne!(stamped, unstamped);
    assert_eq!(&*strip_app1(&stamped).unwrap(), &unstamped[..]);

    // A no-op on bytes that were never stamped, and a no-op that copies nothing.
    let untouched = strip_app1(&unstamped).unwrap();
    assert!(matches!(untouched, Cow::Borrowed(_)));
    assert_eq!(&*untouched, &unstamped[..]);

    // Somebody else's EXIF packet goes too: the rule is "no provenance leaves the
    // machine", and a camera packet is not a reason to make an exception.
    let mut foreign = fake_jpeg();
    foreign.splice(2..2, segment_bytes(APP1, b"Exif\0\0MM"));
    assert_eq!(&*strip_app1(&foreign).unwrap(), &fake_jpeg()[..]);
  }

  /// Splicing may change the packet and nothing else — including in a file this
  /// encoder never wrote. `FF` fill padding and a standalone marker are both legal
  /// in a header, and a writer that rebuilds a file out of the segments it liked
  /// would delete them one byte at a time, on every metadata pass.
  #[test]
  fn a_header_this_tool_did_not_write_comes_back_byte_for_byte() {
    // Two bytes of fill padding and a TEM (`FF 01`, which has no length field),
    // sitting between the JFIF APP0 and somebody else's EXIF packet — right where
    // our own packet is about to go.
    let padding = vec![0xFF, 0xFF, 0xFF, 0x01];
    let mut bare = fake_jpeg();
    bare.splice(20..20, padding.clone());
    let mut odd = fake_jpeg();
    let mut junk = padding;
    junk.extend_from_slice(&segment_bytes(APP1, b"Exif\0\0MM"));
    odd.splice(20..20, junk);

    let stripped = strip_app1(&odd).unwrap();
    assert_eq!(
      &*stripped,
      &bare[..],
      "the packet goes, and the padding nobody recognised stays"
    );

    let restamped =
      splice_app1(&odd, &prov().to_exif().unwrap().tiff).unwrap();
    // Stripping our packet off the spliced file has to land on the stripped
    // original, so equality here says every pad byte, every standalone marker and
    // every byte of scan data came through in the same order they went in.
    assert_eq!(
      &*strip_app1(&restamped).unwrap(),
      &*stripped,
      "a splice moves the packet, not the photo"
    );
  }

  /// `chunks_exact` would drop a trailing odd byte and return something that looks
  /// decoded. Half a UTF-16 unit is a broken packet, not a slightly shorter path —
  /// and a silently shortened source path is the kind of wrong that is never
  /// discovered, only relied on.
  #[test]
  fn half_a_utf16_unit_is_an_error_and_not_a_shorter_string() {
    let mut even = UNICODE_CHARSET.to_vec();
    even.extend_from_slice(&[b'a', 0, b'b', 0]);
    assert_eq!(charset_unwrap(&even).unwrap().as_deref(), Some("ab"));

    let mut odd = even.clone();
    odd.pop();
    assert!(
      charset_unwrap(&odd).is_err(),
      "three bytes is not two characters"
    );
  }

  /// The merge that keeps a revisit from turning into a rewrite. Every later pass —
  /// a caption, a changed cluster, a changed identity form — reads the packet back,
  /// changes one thing, and puts it in again, so a pass that built its packet from
  /// scratch would blank the hashes of every keeper it touched.
  #[test]
  fn restamp_changes_one_claim_and_keeps_every_other() {
    let before = prov();
    let stamped = stamp_of(&before, &real_jpeg(48));

    let (again, rest) =
      restamp(&stamped, |p| p.alt = Some("A new caption.".into()))
        .unwrap();
    assert!(rest.merged, "it had a packet to merge into");
    assert!(rest.dropped.is_empty());

    let back = from_exif(&again).unwrap().unwrap();
    assert_eq!(back.alt.as_deref(), Some("A new caption."));
    assert_eq!(back.sha256, before.sha256, "the hashes survive");
    assert_eq!(back.phash, before.phash);
    assert_eq!(back.identity, before.identity);
    assert_eq!(back.size, before.size);
    assert_eq!(back.answers, before.answers);
    assert_eq!(exif_packets(&again), 1, "and still one packet");
  }

  /// A rename corrects one claim and no others, in the form the file is already in.
  ///
  /// This is the only pass that edits a keeper's packet with no source to read and no
  /// re-encode to hide behind, so each way it could do damage is asserted: loosening a
  /// library written in `name` because config currently says `plain`, losing the
  /// caption and cluster that rode along, and stamping the whole library a second time
  /// on the run *after* the renamed folder, when every packet already tells the truth.
  #[test]
  fn retitling_corrects_the_source_and_nothing_else() {
    let salt = "0123456789abcdef0123456789abcdef";
    let old = "/photos/event-a/DSC_0412.CR3";
    let new =
      "/photos/event-d/DSC_0412.CR3";

    let p = Provenance {
      dup: vec![format!("{};dir=aaaa;name=b.jpg", "c".repeat(64))],
      identity: IdentityForm::Name.identity(salt, Path::new(old)),
      ..prov()
    };
    let file =
      TempFile::new("retitle.jpg", &stamp_of(&p, &real_jpeg(48)));

    let did = retitle(&file.0, new, salt).unwrap();
    assert!(did.wrote, "the packet named a path that is gone");
    assert!(did.dropped.is_empty(), "{:?}", did.dropped);

    let back = from_exif(&std::fs::read(&file.0).unwrap())
      .unwrap()
      .expect("still stamped");
    assert_eq!(
      back.identity,
      IdentityForm::Name.identity(salt, Path::new(new)),
      "a new digest, the same basename, and no `src=` because config said so"
    );
    assert_eq!(back.alt, p.alt, "a rename does not cost a caption");
    assert_eq!(back.dup, p.dup, "nor the cluster it stands for");
    assert_eq!(back.sha256, p.sha256);
    assert_eq!(back.taken, p.taken);

    // The run after the rename finds every packet already correct, and writes none of
    // them: `false` is what keeps a folder rename at one pass over the library rather
    // than one per run forever after.
    let bytes = std::fs::read(&file.0).unwrap();
    let again = retitle(&file.0, new, salt).unwrap();
    assert!(!again.wrote, "these bytes already told the truth");
    assert_eq!(std::fs::read(&file.0).unwrap(), bytes);

    // The `none` form claims nothing about where a photo came from, so there is
    // nothing to correct, and correcting it would invent an identity the library
    // deliberately does not carry.
    let bare = Provenance {
      identity: Identity::Content,
      ..prov()
    };
    let none = TempFile::new(
      "retitle-none.jpg",
      &stamp_of(&bare, &real_jpeg(48)),
    );
    let before = std::fs::read(&none.0).unwrap();
    assert!(!retitle(&none.0, new, salt).unwrap().wrote);
    assert_eq!(std::fs::read(&none.0).unwrap(), before);

    // And a keeper written before there were packets gets none from a rename: a pass
    // that starts from a finished JPEG cannot compute a `sha=`, and half a packet is
    // worse than none.
    let unstamped = TempFile::new("retitle-bare.jpg", &real_jpeg(48));
    assert!(!retitle(&unstamped.0, new, salt).unwrap().wrote);
    assert_eq!(
      std::fs::read(&unstamped.0).unwrap(),
      real_jpeg(48),
      "untouched, not merely unchanged"
    );
  }

  /// A keeper written before there were packets has nothing to merge into, and a
  /// caption pass still has somewhere to put its answer. What it cannot do is invent
  /// a `sha=` — so it says the packet is new, and the caller says so out loud rather
  /// than leaving a file that looks as authoritative as a stamped one.
  #[test]
  fn restamping_an_unstamped_file_reports_a_new_packet() {
    let unstamped = fake_jpeg();
    let (out, rest) =
      restamp(&unstamped, |p| p.alt = Some("A caption.".into()))
        .unwrap();
    assert!(!rest.merged, "there was nothing to merge into");
    let back = from_exif(&out).unwrap().unwrap();
    assert_eq!(back.alt.as_deref(), Some("A caption."));
    assert_eq!(back.sha256, None, "and none was invented");
    assert_eq!(&*strip_app1(&out).unwrap(), &unstamped[..]);
  }

  /// The packet has to be where v3 step 3 says it is: inside the first sixty-odd
  /// bytes, after SOI and the JFIF APP0, before anything else.
  #[test]
  fn the_packet_sits_after_the_jfif_app0() {
    let stamped = stamp_of(&prov(), &real_jpeg(96));
    let (segments, _) = header(&stamped).unwrap();
    let markers: Vec<u8> =
      segments.iter().map(|s| s.marker).collect();
    assert_eq!(markers[0], APP0);
    assert_eq!(markers[1], APP1);
    assert!(segments[1].is_exif);
    assert!(
      segments[1].range.start < 64,
      "and it opens inside the first sixty-odd bytes: {}",
      segments[1].range.start
    );
  }

  /// The claim made elsewhere in the plan, kept as a regression guard. The
  /// argument is elsewhere: `phash::phash` runs on the in-memory image, and no
  /// phash anywhere in this tool comes from a file on disk.
  #[test]
  fn stamping_does_not_move_the_perceptual_hash() {
    let unstamped = real_jpeg(200);
    let stamped = stamp_of(&prov(), &unstamped);
    let of = |bytes: &[u8]| {
      phash::phash(&image::load_from_memory(bytes).unwrap().to_rgb8())
    };
    assert_eq!(of(&stamped), of(&unstamped));
  }

  #[test]
  fn standard_tags_land_in_the_ifd_the_spec_puts_them_in() {
    use exif::{Context, In, Reader, Tag};
    let p = prov();
    let stamped = stamp_of(&p, &real_jpeg(48));
    let parsed = Reader::new()
      .read_from_container(&mut Cursor::new(&stamped))
      .unwrap();

    // Asserted on the tag's `Context` and not on `In`, because `kamadak-exif`
    // reports the Exif SubIFD under `In::PRIMARY` as well: a test written against
    // `In` would be asserting something no reader can see.
    let described = parsed
      .get_field(Tag::ImageDescription, In::PRIMARY)
      .expect("alt in IFD0");
    assert_eq!(described.tag.context(), Context::Tiff);
    assert_eq!(text_of(&described.value), p.alt.clone().unwrap());

    let written = parsed
      .get_field(Tag::Software, In::PRIMARY)
      .expect("Software in IFD0");
    assert_eq!(written.tag.context(), Context::Tiff);
    assert_eq!(text_of(&written.value), software());

    for tag in [
      Tag::DateTimeOriginal,
      Tag::DateTimeDigitized,
      Tag::UserComment,
    ] {
      let field =
        parsed.get_field(tag, In::PRIMARY).unwrap_or_else(|| {
          panic!("{tag} belongs to the Exif SubIFD")
        });
      assert_eq!(field.tag.context(), Context::Exif);
    }
    let when = parsed
      .get_field(Tag::DateTimeOriginal, In::PRIMARY)
      .unwrap();
    assert_eq!(text_of(&when.value), "2024:07:14 14:30:22");
    let comment =
      parsed.get_field(Tag::UserComment, In::PRIMARY).unwrap();
    let Value::Undefined(bytes, _) = &comment.value else {
      panic!("UserComment is UNDEFINED, or our reader has changed");
    };
    assert!(bytes.starts_with(ASCII_CHARSET));

    // And not in the other one, which is what "the split is the whole reason there
    // are two IFDs" has to mean to be true. `get_field` matches the tag *with* its
    // context, which is what makes these two assertions possible at all.
    assert!(parsed
      .get_field(
        Tag(Context::Exif, TAG_IMAGE_DESCRIPTION),
        In::PRIMARY
      )
      .is_none());
    assert!(parsed
      .get_field(Tag(Context::Tiff, TAG_USER_COMMENT), In::PRIMARY)
      .is_none());
  }

  /// A `UserComment` typed ASCII is prose, and prose is not a packet: the declared
  /// type is what picks the parser, so typing it ASCII would have failed the
  /// non-ASCII path in our own reader first.
  #[test]
  fn an_ascii_typed_user_comment_is_not_our_packet() {
    // Built by hand: one IFD0 entry, `UserComment` with type ASCII.
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM");
    tiff.extend_from_slice(&0x002au16.to_be_bytes());
    tiff.extend_from_slice(&8u32.to_be_bytes());
    tiff.extend_from_slice(&1u16.to_be_bytes());
    tiff.extend_from_slice(&TAG_USER_COMMENT.to_be_bytes());
    tiff.extend_from_slice(&T_ASCII.to_be_bytes());
    tiff.extend_from_slice(&3u32.to_be_bytes());
    tiff.extend_from_slice(b"hi\0\0");
    tiff.extend_from_slice(&0u32.to_be_bytes());
    let jpeg = splice_app1(&fake_jpeg(), &tiff).unwrap();
    assert_eq!(from_exif(&jpeg).unwrap(), None);
  }

  fn segment_bytes(marker: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    put_segment(&mut out, marker, payload);
    out
  }

  /// A syntactically valid EXIF packet with nothing in it: what a stripped JPEG or
  /// a stranger's thumbnail looks like to us.
  fn empty_tiff_in_app1() -> Vec<u8> {
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM");
    tiff.extend_from_slice(&0x002au16.to_be_bytes());
    tiff.extend_from_slice(&8u32.to_be_bytes());
    tiff.extend_from_slice(&0u16.to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());
    splice_app1(&fake_jpeg(), &tiff).unwrap()
  }

  fn exif_packets(jpeg: &[u8]) -> usize {
    header(jpeg).unwrap().0.iter().filter(|s| s.is_exif).count()
  }

  /// The byte position of the Exif SubIFD's next-IFD offset, found by following
  /// the same pointer a reader follows.
  fn sub_ifd_next(tiff: &[u8]) -> usize {
    let be16 =
      |o: usize| u16::from_be_bytes([tiff[o], tiff[o + 1]]) as usize;
    let be32 = |o: usize| {
      u32::from_be_bytes([
        tiff[o],
        tiff[o + 1],
        tiff[o + 2],
        tiff[o + 3],
      ]) as usize
    };
    let count = be16(8);
    let mut pointer = None;
    for i in 0..count {
      let entry = 10 + 12 * i;
      if be16(entry) == TAG_EXIF_IFD as usize {
        pointer = Some(be32(entry + 8));
      }
    }
    let sub =
      pointer.expect("`tiff` writes a SubIFD pointer into IFD0");
    let entries = be16(sub);
    let next = sub + 2 + 12 * entries;
    assert_eq!(
      be32(next),
      0,
      "and writes its next-IFD offset as zero"
    );
    next
  }

  fn text_of(value: &Value) -> String {
    match value {
      Value::Ascii(parts) => parts
        .first()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default(),
      Value::Undefined(bytes, _) => {
        String::from_utf8_lossy(bytes).into_owned()
      }
      other => panic!("not a string value: {other:?}"),
    }
  }

  /// Step 3's reader, on a file rather than on a buffer somebody handed it: one
  /// 64 KiB read finds the packet, so the escalation never runs, and the prefix
  /// read agrees with the whole-file one because only the amount changed.
  #[test]
  fn a_stamped_file_reads_back_from_a_prefix_of_itself() {
    let unstamped = real_jpeg(700);
    assert!(
      unstamped.len() > PREFIX,
      "the prefix has to be a real prefix: {} B",
      unstamped.len()
    );
    let file =
      TempFile::new("stamped-long", &stamp_of(&prov(), &unstamped));

    assert!(
      matches!(probe(&file.0), Ok(Probe::Found(_))),
      "one read, and it is the cheap one"
    );
    let read = read_provenance(&file.0);
    let Reading::Provenanced(found) = read else {
      panic!("a file we stamped reads back as ours: {read:?}")
    };
    assert_eq!(&*found, &prov());
    assert_eq!(
      from_exif(&std::fs::read(&file.0).unwrap())
        .unwrap()
        .as_ref(),
      Some(&prov()),
      "the prefix read and the whole-file read are one answer"
    );
  }

  /// The case a naive `take(64 * 1024)` gets wrong: a stamped file *smaller*
  /// than the prefix is read whole, and a reader that treats coming up short as
  /// a failure calls every small photo inconclusive and pays for a second read
  /// of a file it already had.
  #[test]
  fn a_file_smaller_than_the_prefix_reads_back_the_same() {
    let stamped = stamp_of(&prov(), &real_jpeg(48));
    assert!(
      stamped.len() < PREFIX,
      "{} B is already whole to us",
      stamped.len()
    );
    let file = TempFile::new("stamped-short", &stamped);
    assert!(matches!(probe(&file.0), Ok(Probe::Found(_))));
    let read = read_provenance(&file.0);
    let Reading::Provenanced(found) = read else {
      panic!("a file we stamped reads back as ours: {read:?}")
    };
    assert_eq!(&*found, &prov());
  }

  /// The distinction the whole step exists to draw. A JPEG that is not ours,
  /// with more scan data in front of its `EOI` than the prefix holds, answers
  /// "broken" to the prefix and "no packet" to the whole file — and the second
  /// is the truth: an orphan, which is evidence about the file.
  #[test]
  fn a_long_file_with_no_packet_is_absent_after_the_escalation() {
    let unstamped = real_jpeg(700);
    assert!(unstamped.len() > PREFIX);
    let file = TempFile::new("no-packet", &unstamped);
    // What the prefix on its own would have said.
    let head = &unstamped[..PREFIX];
    assert!(
      from_exif(head).is_err(),
      "the walk runs off the end of the buffer, as it does on a truncated file"
    );
    assert!(matches!(read_provenance(&file.0), Reading::Absent));
  }

  /// ...and the file that *is* damaged: no `EOI` anywhere, so both reads fail,
  /// and the answer is `Unreadable`. Never `Absent` — a share that blinked would
  /// otherwise read as a folder of orphans, and a sweep that writes that
  /// conclusion is the outcome this plan refuses to ship.
  #[test]
  fn a_file_truncated_mid_scan_is_unreadable_and_never_absent() {
    let mut cut = real_jpeg(1400);
    assert!(
      cut.len() > PREFIX + 4096,
      "the truncation has to land inside the scan"
    );
    cut.truncate(PREFIX + 4096);
    let file = TempFile::new("truncated", &cut);
    assert!(
      matches!(probe(&file.0), Ok(Probe::Short)),
      "a prefix cannot tell this from a file it merely stopped reading"
    );
    assert!(matches!(
      read_provenance(&file.0),
      Reading::Unreadable(_)
    ));
  }

  /// A second APP1 that is not ours — the XMP a camera or a DAM leaves behind —
  /// is absence rather than confusion. The walk passes it on the way to the
  /// `EOI` that says there is no packet in here.
  #[test]
  fn somebody_elses_app1_is_absent() {
    let mut jpeg = real_jpeg(700);
    assert!(jpeg.len() > PREFIX);
    let xmp = b"http://ns.adobe.com/xap/1.0/\0";
    jpeg.splice(2..2, segment_bytes(APP1, xmp));
    let file = TempFile::new("foreign-app1", &jpeg);
    assert!(matches!(read_provenance(&file.0), Reading::Absent));
  }

  /// A file that is not a JPEG at all is unreadable rather than absent, and it
  /// takes no escalation to say so: the format sniff fails on the first bytes,
  /// which are all of the file we asked for.
  #[test]
  fn a_file_that_is_not_a_jpeg_is_unreadable() {
    let file = TempFile::new(
      "not-a-jpeg",
      b"a text file wearing a photo's name",
    );
    assert!(matches!(probe(&file.0), Ok(Probe::Broken(_))));
    assert!(matches!(
      read_provenance(&file.0),
      Reading::Unreadable(_)
    ));
  }

  /// Each form turns back into the path it was made from, given the digests of the
  /// directories that were walked — and the `none` form does not, which is the mode's
  /// named cost rather than a bug to work around.
  #[test]
  fn an_identity_resolves_to_a_path_only_when_the_tree_is_mounted() {
    let salt = "0123456789abcdef0123456789abcdef";
    let zoo =
      Path::new("/photos/event-b");
    let file = zoo.join("DSC_0412.CR3");
    let name = IdentityForm::Name.identity(salt, &file);
    assert_eq!(name.source(&HashMap::new()), None, "nothing mounted");

    let mut dirs = HashMap::new();
    dirs.insert(
      dir_digest(salt, &zoo.to_string_lossy()),
      zoo.to_path_buf(),
    );
    assert_eq!(
      name.source(&dirs).as_deref(),
      Some(
        "/photos/event-b/DSC_0412.CR3"
      ),
      "and the digest names the folder it was standing in"
    );

    // `plain` never needs a map, because its identity is the path.
    let plain = IdentityForm::Plain.identity(salt, &file);
    assert_eq!(
      plain.source(&HashMap::new()).as_deref(),
      Some(
        "/photos/event-b/DSC_0412.CR3"
      )
    );
    // `none` cannot answer at any mount.
    assert_eq!(
      IdentityForm::None.identity(salt, &file).source(&dirs),
      None
    );
  }

  /// What a row is keyed by when its file cannot name a path — and the guarantee the
  /// cascade leans on, that such a key is never mistaken for one.
  #[test]
  fn a_row_with_no_source_is_keyed_by_what_it_does_know() {
    let salt = "0123456789abcdef0123456789abcdef";
    let file = Path::new("/photos/source-b/Pictures/IMG_1234.HEIC");
    let name = IdentityForm::Name.identity(salt, file);
    // Nothing mounted, so the digest is the whole key.
    let key = name.row_key(Some("ab12"), &HashMap::new()).unwrap();
    assert!(is_pending(&key), "{key}");
    assert!(key.starts_with("#dir="), "{key}");
    // A path-shaped key would let `mark_gone` retire a row under a root it was never
    // inside, and let the cascade's "did this path vanish?" test answer a question
    // the row never asked.
    assert!(!Path::new(&key).starts_with("/"));
    assert!(
      !key.contains("/photos/source-b"),
      "the digest, not the tree"
    );

    // The `none` form falls back to content, which is all it has.
    assert_eq!(
      Identity::Content
        .row_key(Some("ab12"), &HashMap::new())
        .as_deref(),
      Some("#sha=ab12")
    );
    assert_eq!(
      Identity::Content.row_key(None, &HashMap::new()),
      None,
      "no path and no hash is nothing to key by, which is what the two \
       last-resort spellings exist to name"
    );
    // `plain` always resolves, so it never needs a placeholder and never needs a
    // map to resolve against.
    assert_eq!(
      Identity::Plain("/mnt/share/a.jpg".into())
        .row_key(None, &HashMap::new())
        .as_deref(),
      Some("/mnt/share/a.jpg")
    );
  }

  /// The two spellings an export cell and a `dup=` line share come back out the way
  /// they went in — including a `plain` path that holds both a space and an `=`.
  #[test]
  fn an_identity_cell_round_trips_through_its_own_spelling() {
    let salt = "0123456789abcdef0123456789abcdef";
    for path in [
      "/photos/event-a/DSC_0412.CR3",
      "/mnt/share/source-folder/example-event/IMG_1.HEIC",
      "/mnt/share/Καλημέρα/φωτο.jpg",
    ] {
      let file = Path::new(path);
      for form in [IdentityForm::Plain, IdentityForm::Name] {
        let want = form.identity(salt, file);
        assert_eq!(parse_identity(&want.record()), want);
      }
    }
    // The `none` form's empty cell, and the `d=<hamming>` field a cluster line
    // carries, which is a distance and not part of the identity.
    assert_eq!(
      parse_identity(&Identity::Content.record()),
      Identity::Content
    );
    assert_eq!(
      parse_identity("d=3;dir=aaaa;name=b.jpg"),
      Identity::Name {
        dir: "aaaa".into(),
        name: "b.jpg".into()
      }
    );
  }
}
