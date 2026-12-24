//! Read, write, and strip JPEG provenance packets.
//!
//! See [the provenance notes](../docs/internals.md#provenance).

use crate::naming;
use anyhow::{anyhow, bail, Context as _, Error, Result};
use serde::Deserialize;
use std::borrow::Cow;
use std::fmt::{self, Display, Formatter};
use std::fs::File;
use std::io::{Cursor, Error as IoError, Read};
use std::ops::Range;
use std::path::Path;
use std::result::Result as StdResult;
use std::str::FromStr;

/// Encode bytes as lowercase hexadecimal without another dependency.
pub(crate) fn hex(bytes: &[u8]) -> String {
  const DIGITS: &[u8; 16] = b"0123456789abcdef";
  let mut out = String::with_capacity(bytes.len() * 2);
  for b in bytes {
    out.push(DIGITS[(b >> 4) as usize] as char);
    out.push(DIGITS[(b & 0x0f) as usize] as char);
  }
  out
}

/// Version tag for this tool's provenance payload.
pub const PAYLOAD_VERSION: u32 = 1;

/// Payload ceiling, leaving room below the JPEG segment limit.
pub const MAX_PAYLOAD: usize = 32 * 1024;

// JPEG markers, as named in the part of the standard this file cares about.
const SOI: u8 = 0xD8;
const EOI: u8 = 0xD9;
const SOS: u8 = 0xDA;
const APP0: u8 = 0xE0;
const APP1: u8 = 0xE1;

/// The identifier that says an APP1's payload is a TIFF block [EXIF23 4.7.2].
const EXIF_ID: &[u8; 6] = b"Exif\0\0";

/// Maximum EXIF payload after the segment length and identifier.
const MAX_SEGMENT_EXIF: usize = u16::MAX as usize - 2 - EXIF_ID.len();

/// TIFF types, and only the three this file writes: ASCII and UNDEFINED are byte
/// strings, LONG is the Exif SubIFD pointer.
const T_ASCII: u16 = 2;
const T_UNDEFINED: u16 = 7;
const T_LONG: u16 = 4;

// Standard TIFF and EXIF tag numbers; IFD placement is tested with external readers.
const TAG_IMAGE_DESCRIPTION: u16 = 0x010E;
const TAG_SOFTWARE: u16 = 0x0131;
const TAG_EXIF_IFD: u16 = 0x8769;
// Keep tag numbers and IFD placement aligned with the format tests.
const TAG_EXIF_VERSION: u16 = 0x9000;
const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
const TAG_DATETIME_DIGITIZED: u16 = 0x9004;
const TAG_USER_COMMENT: u16 = 0x9286;

/// EXIF `UserComment` charset prefixes.
const ASCII_CHARSET: &[u8; 8] = b"ASCII\0\0\0";
const UNICODE_CHARSET: &[u8; 8] = b"UNICODE\0";

/// Source identity stored in a packet; read from the packet, not current config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Identity {
  /// `src=<path>`: whole, as `roots()` canonicalized it.
  Plain(String),
  /// The `none` mode: identity is content only, so `sha=` is the whole handle.
  #[default]
  Content,
}

impl Identity {
  /// Identity form recorded by the packet, if it names a source.
  pub fn form(&self) -> Option<IdentityForm> {
    match self {
      Identity::Plain(_) => Some(IdentityForm::Plain),
      Identity::Content => None,
    }
  }
}

/// Identity form for newly stamped files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(try_from = "String")]
pub enum IdentityForm {
  /// Store the whole source path.
  #[default]
  Plain,
  /// Store no source path; identity is content only.
  None,
}

impl IdentityForm {
  /// Both, which is what the error naming them is built from.
  const ALL: [IdentityForm; 2] =
    [IdentityForm::Plain, IdentityForm::None];

  /// The word this form is spelled with: in config, in `--identity`, in `stats`,
  /// and in the sentence that refuses anything else.
  pub fn as_str(self) -> &'static str {
    match self {
      IdentityForm::Plain => "plain",
      IdentityForm::None => "none",
    }
  }

  /// Display names for invalid-value errors.
  fn names() -> String {
    Self::ALL
      .iter()
      .map(|form| form.as_str())
      .collect::<Vec<_>>()
      .join(", ")
  }

  /// Build identity from an already canonical source path.
  pub fn identity(self, source: &Path) -> Identity {
    match self {
      IdentityForm::Plain => {
        Identity::Plain(source.to_string_lossy().into_owned())
      }
      IdentityForm::None => Identity::Content,
    }
  }
}

// Config and CLI identity values share this parser.
impl FromStr for IdentityForm {
  type Err = Error;

  fn from_str(word: &str) -> Result<Self> {
    Self::ALL
      .into_iter()
      .find(|form| form.as_str() == word)
      .ok_or_else(|| {
        anyhow!(
          "unknown identity form {word:?}: expected one of {}{}",
          Self::names(),
          if word == "name" {
            " — `name` is gone: it hashed the folder rather than writing it, and a \
             hashed folder cannot be turned back into one without the database, \
             which is what made the manifest something a recovery had to have"
          } else {
            ""
          }
        )
      })
  }
}

// Serde uses the same parser as the CLI.
impl TryFrom<String> for IdentityForm {
  type Error = Error;

  fn try_from(word: String) -> StdResult<Self, Error> {
    word.parse()
  }
}

/// Facts stored in a JPEG's provenance packet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance {
  /// The format the source decoded as: `jpeg`, `heic`, `raw`, ...
  pub fmt: Option<String>,
  /// Source size, used with mtime as the manifest cache key.
  pub size: Option<i64>,
  /// Source mtime in nanoseconds.
  pub mtime_ns: Option<i64>,
  /// Original oriented dimensions before resizing.
  pub width: Option<i64>,
  pub height: Option<i64>,
  /// Source SHA-256; stable across renames and timestamp changes.
  pub sha256: Option<String>,
  /// Perceptual hash of the source.
  pub phash: Option<String>,
  /// Capture time in the manifest's timestamp format.
  pub taken: Option<String>,
  /// Decision answers as JSON, if a model was asked.
  pub answers: Option<String>,
  /// The caption.
  pub alt: Option<String>,
  /// Duplicate source names, stored as opaque lines.
  pub dup: Vec<String>,
  pub identity: Identity,
}

/// Result of building a provenance payload.
#[derive(Debug)]
pub struct Block {
  /// The TIFF block, its offsets relative to its own start, ready for
  /// [`splice_app1`].
  pub tiff: Vec<u8>,
  /// Fields omitted to fit, in drop order.
  pub dropped: Vec<(&'static str, Dropped)>,
}

/// Why a field was omitted from the packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
  /// The payload exceeded its ceiling; fields are dropped in a fixed order.
  TooLong,
  /// The value contains a newline, which this payload cannot carry.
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

/// Format omitted fields for a user-facing warning.
pub fn omitted(fields: &[(&'static str, Dropped)]) -> String {
  fields
    .iter()
    .map(|(key, why)| format!("{key} ({why})"))
    .collect::<Vec<_>>()
    .join(", ")
}

impl Provenance {
  /// Build the EXIF block, dropping fields that do not fit.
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

  /// Build payload lines within the size ceiling.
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

  /// Serialize fields in their packet order.
  fn lines(&self) -> Lines {
    let mut lines = Lines::default();
    lines.add("pc", &PAYLOAD_VERSION.to_string());
    lines.maybe("fmt", self.fmt.as_deref());
    lines.number("size", self.size);
    lines.number("mtime", self.mtime_ns);
    lines.number("w", self.width);
    lines.number("h", self.height);
    lines.maybe("sha", self.sha256.as_deref());
    lines.maybe("phash", self.phash.as_deref());
    lines.maybe("taken", self.taken.as_deref());
    match &self.identity {
      Identity::Plain(path) => lines.maybe("src", Some(path)),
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

/// Identify this tool and version in the JPEG Software tag.
pub(crate) fn software() -> String {
  format!("photo-collect {}", env!("CARGO_PKG_VERSION"))
}

/// One payload line: the key, and the value written after the first `=`.
type Pair = (&'static str, String);

/// Payload lines and fields omitted while assembling them.
#[derive(Default)]
struct Lines {
  pairs: Vec<Pair>,
  dropped: Vec<(&'static str, Dropped)>,
}

impl Lines {
  /// Add a value, rejecting newlines that the line format cannot carry.
  fn add(&mut self, key: &'static str, value: &str) {
    if value.contains('\n') {
      self.give_up(key, Dropped::Newline);
      return;
    }
    self.pairs.push((key, value.to_string()));
  }

  /// Record an omitted field once per key.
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

  /// Drop answers, then captions, then duplicate names one at a time.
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

/// Render one key-value pair per line.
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

/// List the fields left in a payload.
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

// Read-side helpers for parsing provenance packets.

/// Decode the payload text, distinguishing foreign and malformed packets.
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
    // Reject partial UTF-16 units instead of silently shortening the value.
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

/// Parse payload lines into provenance, rejecting unknown packet versions.
fn parse(text: &str) -> Result<Option<Provenance>> {
  let mut out = Provenance::default();
  let mut ours = false;
  for line in text.lines() {
    // Split on the first `=`; ignore lines without one.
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
      // Keep the first value for repeated keys.
      "fmt" => {
        out.fmt.get_or_insert_with(|| value.to_string());
      }
      "size" => {
        out.size.get_or_insert(integer(key, value)?);
      }
      "mtime" => {
        out.mtime_ns.get_or_insert(integer(key, value)?);
      }
      "w" => {
        out.width.get_or_insert(integer(key, value)?);
      }
      "h" => {
        out.height.get_or_insert(integer(key, value)?);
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
      "ans" => {
        out.answers.get_or_insert_with(|| value.to_string());
      }
      "alt" => {
        out.alt.get_or_insert_with(|| value.to_string());
      }
      "dup" => out.dup.push(value.to_string()),
      // Ignore fields added by newer packet versions.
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

/// Read a provenance packet from a complete JPEG or its first 64 KiB.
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
  // Require UserComment in the EXIF SubIFD.
  let Some(field) = parsed.get_field(Tag::UserComment, In::PRIMARY)
  else {
    return Ok(None);
  };
  // Require the typed UNDEFINED payload used by this tool.
  let Value::Undefined(bytes, _) = &field.value else {
    return Ok(None);
  };
  let Some(text) = charset_unwrap(bytes)? else {
    return Ok(None);
  };
  parse(&text)
}

/// One TIFF field and its raw value bytes.
#[derive(Clone)]
struct Field<'a> {
  tag: u16,
  typ: u16,
  count: u32,
  bytes: &'a [u8],
}

impl Field<'_> {
  /// Build an ASCII field, including its terminating NUL.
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

/// Build a big-endian TIFF block with IFD0, an Exif SubIFD, and value data.
///
/// Offsets are relative to the block start, tags are sorted, and the SubIFD's
/// next-IFD offset is zero for compatibility with EXIF readers.
fn tiff(ifd0: &[Field<'_>], exif: &[Field<'_>]) -> Vec<u8> {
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
      // A bad layout must not produce a corrupt packet.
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
  /// Exact source bytes covered by this segment or padding.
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

/// Walk marker segments up to the first scan, returning exact source ranges.
///
/// Stop at malformed headers without failing; callers preserve the unparsed tail,
/// making splicing and stripping lossless outside the EXIF packet.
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
    // Preserve legal `FF` padding; stop at stuffed `FF 00` scan data.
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

/// Replace any EXIF APP1 with `block`, after JFIF APP0 when present.
///
/// Splice bytes directly so metadata updates never re-encode image data.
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
    // Copy every other segment in its original order.
    if segment.range.start < after || segment.is_exif {
      continue;
    }
    out.extend_from_slice(&jpeg[segment.range.clone()]);
  }
  out.extend_from_slice(&jpeg[body..]);
  Ok(out)
}

/// Remove EXIF APP1 before model requests; return borrowed bytes when none exists.
///
/// As with splicing, malformed headers leave the unparsed tail untouched.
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
  /// Whether an existing readable packet was merged; new packets may lack a source hash.
  pub merged: bool,
  /// Fields the caller asked for that did not make it in, and why.
  pub dropped: Vec<(&'static str, Dropped)>,
}

/// Merge an edit into an existing packet and splice it back without re-encoding.
///
/// Unreadable packets return an error. Replacing EXIF also removes other camera
/// metadata; packet schema changes require a new [`PAYLOAD_VERSION`].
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

/// Atomically replace a stamped JPEG through a `.part` file.
///
/// Packet rewrites update file mtime; capture time comes from the packet or filename.
pub fn write_stamped(path: &Path, jpeg: &[u8]) -> Result<()> {
  let tmp = path.with_extension("jpg.part");
  std::fs::write(&tmp, jpeg)
    .with_context(|| format!("writing {}", tmp.display()))?;
  std::fs::rename(&tmp, path)
    .with_context(|| format!("replacing {}", path.display()))
}

/// Update only a stamped file's source path, preserving its identity form.
///
/// Missing packets, content-only identities, and already-correct paths are left
/// untouched. Source cache keys are not rewritten; returned fields report new size
/// and any packet fields dropped because the new path is longer.
pub fn retitle(path: &Path, source: &str) -> Result<Retitled> {
  let jpeg = std::fs::read(path)
    .with_context(|| format!("reading {}", path.display()))?;
  let Some(prov) = from_exif(&jpeg)? else {
    return Ok(Retitled::default());
  };
  // The form the file is in, or nothing to correct.
  let Some(form) = prov.identity.form() else {
    return Ok(Retitled::default());
  };
  let want = form.identity(Path::new(source));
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
  /// New output size when retitling changed the file.
  pub bytes: Option<i64>,
  /// Packet fields dropped because the new source path is longer.
  pub dropped: Vec<(&'static str, Dropped)>,
}

/// Prefix for manifest source keys that do not name a real path.
pub const PENDING: char = '#';

/// Temporary key for rows exchanged within one manifest transaction.
pub const SWAP: &str = "#swap:";

/// Whether a source key is a placeholder rather than a real path.
pub fn is_pending(src: &str) -> bool {
  src.starts_with(PENDING)
}

impl Identity {
  /// Return the source path, or a content-hash placeholder when identity is content-only.
  pub fn row_key(&self, sha: Option<&str>) -> Option<String> {
    match self {
      Identity::Plain(path) => Some(path.clone()),
      Identity::Content => {
        sha.map(|sha| format!("{PENDING}sha={sha}"))
      }
    }
  }

  /// Encode identity as `src=<path>` or an empty string for content-only identity.
  pub fn record(&self) -> String {
    match self {
      Identity::Plain(path) => format!("src={path}"),
      // `none` claims nothing about where a photo came from, and an empty cell says
      // that rather than a zero or an "unknown" that reads like a value.
      Identity::Content => String::new(),
    }
  }
}

/// Fallback row key for a packet with neither source path nor content hash.
pub fn pending_out(jpeg: &str) -> String {
  format!("{PENDING}out={jpeg}")
}

/// Parse `src=<path>`; any other text means content-only identity.
///
/// This is the inverse of [`Identity::record`] and ignores unrelated duplicate-list fields.
pub fn parse_identity(text: &str) -> Identity {
  match text.strip_prefix("src=") {
    Some(path) => Identity::Plain(path.to_string()),
    None => Identity::Content,
  }
}

/// Prefix read before escalating to a full-file provenance read.
const PREFIX: usize = 64 * 1024;

/// Result of reading provenance without confusing I/O failures with absent packets.
#[derive(Debug)]
pub enum Reading {
  /// A readable packet was found.
  Provenanced(Box<Provenance>),
  /// The file ended without a provenance packet.
  Absent,
  /// The file or packet could not be read.
  Unreadable(Error),
}

/// Outcome of a prefix-only provenance probe.
#[derive(Debug)]
enum Probe {
  Found(Box<Provenance>),
  /// The file ended, inside the prefix, with no packet in it.
  Absent,
  /// The prefix ended before the file did.
  Short,
  /// A complete short file had an unreadable packet.
  Broken(Error),
}

/// Read provenance from a file, starting with a 64 KiB prefix and no pixel decode.
///
/// An inconclusive prefix triggers one full-file read to distinguish an absent packet
/// from a truncated or malformed JPEG.
pub fn read_provenance(path: &Path) -> Reading {
  match probe(path) {
    Ok(Probe::Found(prov)) => Reading::Provenanced(prov),
    Ok(Probe::Absent) => Reading::Absent,
    Ok(Probe::Broken(error)) => Reading::Unreadable(error),
    // Escalate only inconclusive prefix reads.
    Ok(Probe::Short) => match std::fs::read(path) {
      Err(error) => unreadable(path, error),
      Ok(all) => match from_exif(&all) {
        Ok(Some(prov)) => Reading::Provenanced(Box::new(prov)),
        Ok(None) => Reading::Absent,
        Err(error) => Reading::Unreadable(error),
      },
    },
    Err(error) => Reading::Unreadable(error),
  }
}

/// Probe the prefix, distinguishing a complete short file from an inconclusive read.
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
      // Deliberately larger than any `[output].long_side` a test sets: these are
      // the pixels that were *measured*, not the ones that survived the resize.
      width: Some(6000),
      height: Some(4000),
      sha256: Some("b".repeat(64)),
      phash: Some("a1b2c3d4e5f60718".into()),
      taken: Some("20240714-143022".into()),
      answers: Some(r#"{"blur":0.02,"portrait":0.91}"#.into()),
      alt: Some(
        "Two people lean on a railing with grey water behind them."
          .into(),
      ),
      dup: vec![],
      identity: Identity::Plain(
        "/photos/source-a/DSC_0412.CR3".into(),
      ),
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
    let bare = text_of_lines(&content);
    assert!(!bare.contains("src=") && !bare.contains("dir="));
    assert!(!bare.contains("name="), "not even an empty one: {bare}");

    // And each reads back as the form it was written in, with no config in sight.
    for p in [&plain, &content] {
      let stamped = stamp_of(p, &real_jpeg(48));
      assert_eq!(from_exif(&stamped).unwrap().as_ref(), Some(p));
    }
  }

  /// The keys the digested-folder form wrote are ignored rather than guessed at.
  ///
  /// Nothing here writes them any more, and a reader that reconstructed a *claim*
  /// from a digest it cannot verify would be inventing a path — the one thing this
  /// file refuses to do with a value it does not understand. So the file says
  /// nothing about its source, which is the `none` reading, and a re-encode writes
  /// it in whichever form is configured.
  #[test]
  fn a_retired_dir_key_is_ignored_rather_than_resolved() {
    let p = parse(
      "pc=1\nsha=deadbeef\ndir=9f2c8ab13c4d5e6f\nname=DSC_0412.CR3\n",
    )
    .unwrap()
    .expect("the packet is ours");
    assert_eq!(p.identity, Identity::Content);
    assert_eq!(
      p.sha256.as_deref(),
      Some("deadbeef"),
      "and the rest of it still reads"
    );
  }

  /// One source, two forms, and the whole argument about what each of them costs.
  #[test]
  fn the_two_forms_of_one_source() {
    let zoo =
      "/photos/event-b";
    let one = Path::new(zoo).join("DSC_0412.CR3");

    assert_eq!(
      IdentityForm::Plain.identity(&one),
      Identity::Plain(format!("{zoo}/DSC_0412.CR3")),
      "`plain` is the whole path, and the whole tree with it"
    );
    assert_eq!(
      IdentityForm::None.identity(&one),
      Identity::Content,
      "`none` claims nothing at all"
    );
    // The line the two forms are a choice between: `plain` says where the photo
    // came from and needs nothing to do it, and `none` says nothing and needs
    // nothing either. What there is no longer any way to ask for is the middle —
    // a folder hashed with a value held somewhere else, which could not be read
    // back without that value.
    let keyed = format!("{zoo}/DSC_0412.CR3");
    assert_eq!(
      Identity::Plain(keyed.clone()).row_key(None).as_deref(),
      Some(keyed.as_str()),
      "a `plain` row is keyed by the path itself, mounted or not"
    );
    assert_eq!(
      Identity::Content.row_key(Some("ab12")).as_deref(),
      Some("#sha=ab12")
    );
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
      err.contains("pc fmt size mtime w h sha phash taken src"),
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
  /// library written in `none` because config currently says `plain`, losing the
  /// caption and cluster that rode along, and stamping the whole library a second time
  /// on the run *after* the renamed folder, when every packet already tells the truth.
  #[test]
  fn retitling_corrects_the_source_and_nothing_else() {
    let old = "/photos/event-a/DSC_0412.CR3";
    let new =
      "/photos/event-d/DSC_0412.CR3";

    let p = Provenance {
      dup: vec![format!("{};src=/mnt/share/b.jpg", "c".repeat(64))],
      identity: IdentityForm::Plain.identity(Path::new(old)),
      ..prov()
    };
    let file =
      TempFile::new("retitle.jpg", &stamp_of(&p, &real_jpeg(48)));

    let did = retitle(&file.0, new).unwrap();
    assert!(did.wrote, "the packet named a path that is gone");
    assert!(did.dropped.is_empty(), "{:?}", did.dropped);

    let back = from_exif(&std::fs::read(&file.0).unwrap())
      .unwrap()
      .expect("still stamped");
    assert_eq!(
      back.identity,
      Identity::Plain(new.into()),
      "the new path, and nothing else touched"
    );
    assert_eq!(back.alt, p.alt, "a rename does not cost a caption");
    assert_eq!(back.dup, p.dup, "nor the cluster it stands for");
    assert_eq!(back.sha256, p.sha256);
    assert_eq!(back.taken, p.taken);

    // The run after the rename finds every packet already correct, and writes none of
    // them: `false` is what keeps a folder rename at one pass over the library rather
    // than one per run forever after.
    let bytes = std::fs::read(&file.0).unwrap();
    let again = retitle(&file.0, new).unwrap();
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
    assert!(!retitle(&none.0, new).unwrap().wrote);
    assert_eq!(std::fs::read(&none.0).unwrap(), before);

    // And a keeper written before there were packets gets none from a rename: a pass
    // that starts from a finished JPEG cannot compute a `sha=`, and half a packet is
    // worse than none.
    let unstamped = TempFile::new("retitle-bare.jpg", &real_jpeg(48));
    assert!(!retitle(&unstamped.0, new).unwrap().wrote);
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

  /// The one kind of wrong tag a reader cannot shrug off and keep the rest is a
  /// tag whose value is an offset: it is told where to go, and it goes.
  ///
  /// `0x8825` is `GPSInfo`, and `ExifVersion` was written under that number here
  /// until it was fixed — four ASCII bytes where a LONG offset belongs, which a
  /// reader that reached them would follow some 800 MB past the end of the file.
  /// Nothing in this tool reads the tag back, so the assertion is deliberately
  /// not about `ExifVersion`: IFD0 holds exactly the tags we mean, including the
  /// one pointer that is real, and the SubIFD holds exactly the tags we write. A
  /// tag parked in either IFD fails this whatever its number, which is the class
  /// the test above only covers for the two IFDs' *named* tags.
  #[test]
  fn a_stamped_block_holds_no_pointer_to_an_ifd_that_is_not_there() {
    use exif::{Context, In, Reader, Tag};

    let ifds = ifd_tags(&prov().to_exif().unwrap().tiff);
    assert_eq!(
      ifds[0],
      [TAG_IMAGE_DESCRIPTION, TAG_SOFTWARE, TAG_EXIF_IFD],
      "IFD0: the description, who wrote the bytes, and the one real sub-IFD \
       pointer"
    );
    assert_eq!(
      ifds[1],
      [
        TAG_EXIF_VERSION,
        TAG_DATETIME_ORIGINAL,
        TAG_DATETIME_DIGITIZED,
        TAG_USER_COMMENT
      ],
      "the Exif SubIFD, and nothing else"
    );

    // Spelled out, because it is the finding the two sets above are there to
    // prevent. We write no GPS IFD, so nothing may claim to point at one.
    assert!(
      !ifds[0].contains(&0x8825) && !ifds[1].contains(&0x8825),
      "`GPSInfo` means 'go and read the GPS IFD'"
    );

    // And read the way some other tool reads it, since being readable by a
    // reader that has never heard of this one is the reason the standard tags
    // exist at all.
    let stamped = stamp_of(&prov(), &real_jpeg(48));
    let parsed = Reader::new()
      .read_from_container(&mut Cursor::new(&stamped))
      .unwrap();
    let version = parsed
      .get_field(Tag(Context::Exif, TAG_EXIF_VERSION), In::PRIMARY)
      .expect("`ExifVersion` is an Exif SubIFD tag, at 0x9000");
    assert_eq!(version.tag.context(), Context::Exif);
    assert_eq!(text_of(&version.value), "0232");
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

  /// The tags of IFD0 and of the Exif SubIFD, read straight out of the block
  /// `tiff` writes rather than through a library — an entry a reader would not
  /// think to name still has to be counted, which is the whole point.
  fn ifd_tags(block: &[u8]) -> Vec<Vec<u16>> {
    let be16 =
      |o: usize| u16::from_be_bytes([block[o], block[o + 1]]);
    let be32 = |o: usize| {
      u32::from_be_bytes([
        block[o],
        block[o + 1],
        block[o + 2],
        block[o + 3],
      ])
    };
    let tags_at = |at: usize| -> Vec<u16> {
      (0..be16(at) as usize)
        .map(|i| be16(at + 2 + 12 * i))
        .collect()
    };
    let pointer = (0..be16(8) as usize)
      .map(|i| 10 + 12 * i)
      .find(|entry| be16(*entry) == TAG_EXIF_IFD)
      .expect("`tiff` writes a SubIFD pointer into IFD0");
    vec![tags_at(8), tags_at(be32(pointer + 8) as usize)]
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

  /// What a row is keyed by, for each of the two forms — and the guarantee the
  /// cascade leans on, that a key which is not a path is never mistaken for one.
  ///
  /// The `plain` half is what step 6 bought: the answer no longer depends on whether
  /// a source tree is mounted to resolve anything against, so two rebuilds of one
  /// library write the same keys whatever is plugged in. The `none` half is that
  /// mode's price, stated rather than smoothed over.
  #[test]
  fn a_row_is_keyed_by_its_path_or_by_admission_that_it_has_none() {
    let file = "/photos/source-b/Pictures/IMG_1234.HEIC";
    assert_eq!(
      IdentityForm::Plain
        .identity(Path::new(file))
        .row_key(Some("ab12"))
        .as_deref(),
      Some(file),
      "`plain` answers with the path, mounted or not, with or without a hash"
    );
    // The `none` form falls back to content, which is all it has.
    assert_eq!(
      Identity::Content.row_key(Some("ab12")).as_deref(),
      Some("#sha=ab12")
    );
    // A path-shaped key would let `mark_gone` retire a row under a root it was never
    // inside, and let the cascade's "did this path vanish?" test answer a question
    // the row never asked.
    assert!(is_pending("#sha=ab12"));
    assert!(!Path::new("#sha=ab12").starts_with("/"));
    assert_eq!(
      Identity::Content.row_key(None),
      None,
      "no path and no hash is nothing to key by, which is what the \
       last-resort spelling exists to name"
    );
  }

  /// The spelling a `dup=` line is written in comes back out the way it went in —
  /// including a `plain` path that holds a space, an `=` and a `;`.
  #[test]
  fn an_identity_cell_round_trips_through_its_own_spelling() {
    for path in [
      "/photos/event-a/DSC_0412.CR3",
      "/mnt/share/source-folder/example-event/IMG_1.HEIC",
      "/mnt/share/Καλημέρα/φωτο.jpg",
      "/mnt/share/two;halves/one.jpg",
    ] {
      let want = IdentityForm::Plain.identity(Path::new(path));
      assert_eq!(parse_identity(&want.record()), want, "{path}");
    }
    // The `none` form's empty cell, and the `d=<hamming>` field a cluster line
    // carries, which is a distance and not part of the identity.
    assert_eq!(
      parse_identity(&Identity::Content.record()),
      Identity::Content
    );
    assert_eq!(
      parse_identity("d=3"),
      Identity::Content,
      "a distance is not an identity"
    );
    // And a cell written by the retired digested form is not a claim about a path:
    // there is no value left that could turn the digest back into one, so the line
    // names nothing rather than something unverifiable.
    assert_eq!(
      parse_identity("dir=aaaa;name=b.jpg"),
      Identity::Content
    );
  }
}
