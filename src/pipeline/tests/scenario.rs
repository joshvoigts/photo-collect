//! v4 step 3: the library in a box.
//!
//! The plan these five steps come from is `docs/plan-v4.md`, now retired; a bare
//! "step N" anywhere in this file is one of that plan's five, not a v3 one.
//!
//! Every other test in this crate changes one thing and asks what moved. These drive
//! a whole library the way an operator does — ingest a mixed tree, correct the tool
//! three times in a file manager, ingest again, report, lose the manifest,
//! `rebuild` — and ask whether the library that comes back is the library that was
//! lost.
//!
//! It is the net step 4 falls into. That step moves 2.1k lines out of `pipeline.rs`
//! on the promise that nothing a run does changes, and the only proof of a promise
//! like that is a test which does not care how the work is organised: this one
//! touches the source tree, the two output folders and the manifest file, and judges
//! a run by what ends up where.
//!
//! Two seams carry it, both from step 1: a fake judge whose verdicts come from a
//! table keyed by filename, and a fake writer whose caption names the photo it was
//! shown. So a scenario here reads as a list of photos and what happened to them, and
//! the claim that matters most — *nothing was asked that did not need asking* — is a
//! count rather than an absence of evidence.

use super::*;
use crate::model::FakeWriter;

/// `[output].min_long_side` for the box: above the thumbnail below, below the
/// fixture's 96px squares, so the size rule has something to throw out and nothing
/// else to catch.
const FLOOR: u32 = 64;

/// A web-sized copy: the thing the floor exists to throw out.
const THUMB: u32 = 40;

/// Every photo in the box.
///
/// One list rather than ten assertions scattered through the scenario, because the
/// same roster answers three different questions: where each photo landed, which of
/// them a rebuild brought back, and how many of them any run ever asked about.
///
/// The names of the two copies are load-bearing. A worker takes its next file with
/// `Vec::pop`, so a run works through the walk *backwards* and the first photo of a
/// cluster to be processed is the one that becomes its keeper — so `portrait.jpg` has
/// to sort after both of them (`-` is below `.`) to be the one standing in `final/`.
/// Asserted by `shelves` below rather than trusted, because the ordering rule is an
/// accident of the queue's type rather than anything a reader would predict.
const PHOTOS: [&str; 10] = [
  "blur.jpg",
  "dodgy.jpg",
  "portrait.jpg",
  "portrait-copy.jpg",
  "portrait-reexport.jpg",
  "receipt.jpg",
  "scan.cr2",
  "sunset.jpg",
  "thumb.jpg",
  "wobbly.jpg",
];

/// The library: one photo of every kind a source tree actually holds.
///
/// Each member is here for a rule the box has to survive:
///
/// - `sunset.jpg`, `portrait.jpg` — keepers, and the two the caption pass describes.
/// - `wobbly.jpg` — inside the band, so out on a wobble rather than on an objection,
///   and the reason `exclude/` holds two kinds of no. The rescue a hand makes.
/// - `blur.jpg`, `receipt.jpg` — the model's exclusions, one of which a hand
///   rescues: the pair a moved criteria has to tell apart and get right.
/// - `thumb.jpg` — under the size floor, so excluded by rule before a request for it
///   is ever built.
/// - `portrait-copy.jpg` — byte-identical to a keeper: what the content hash answers
///   for, and the cheap half of dedup.
/// - `portrait-reexport.jpg` — the same picture in a different file, so only the
///   perceptual hash can answer for it. `dup_near`, and the reason a keeper carries a
///   list of names inside its own JPEG: a photo with no file of its own is remembered
///   entirely by the keeper standing in for it.
/// - `scan.cr2` — a RAW in a build without the `raw` feature, which is the
///   default build. It is refused before its bytes are read and recorded
///   `unsupported`, which makes it the one row in the box that is a claim about
///   *this binary* rather than about the photo. Like `dodgy.jpg` it owns no file, so
///   a rebuild has nothing to read it back from and the row is simply gone — and like
///   `dodgy.jpg` the next `ingest` makes it again, off one `stat` here rather than a
///   model call there. Compile `raw` in and the same fixture is an ordinary `error`,
///   so every expectation below reads the feature instead of assuming either answer.
/// - `dodgy.jpg` — refused by the model, so it is in neither folder and owns no
///   file at all. Its row is the only thing that says it was ever looked at, which
///   is what the `errors/` folder used to be for.
struct Library {
  sc: Scenario,
  cfg: Config,
}

impl Library {
  fn new() -> Self {
    let mut sc = Scenario::tagged("box");
    sc.photo("blur.jpg", Verdict::Say(BLUR));
    sc.photo("dodgy.jpg", Verdict::Dead);
    sc.photo("portrait.jpg", Verdict::Say(KEEP));
    sc.copy("portrait-copy.jpg", "portrait.jpg");
    sc.same_photo("portrait-reexport.jpg", "portrait.jpg");
    sc.photo("receipt.jpg", Verdict::Say(RECEIPT));
    sc.unsupported("scan.cr2");
    sc.photo("sunset.jpg", Verdict::Say(KEEP));
    sc.sized("thumb.jpg", THUMB, Verdict::Say(KEEP));
    sc.photo("wobbly.jpg", Verdict::Say(UNSURE));

    let mut cfg = sc.config();
    cfg.output.min_long_side = FLOOR;
    // The box needs a session to exist for the naming test at the end, and a
    // session needs two placed photos, which the default threshold of five forbids
    // in a fixture this size.
    cfg.occasions.min_photos = 2;
    // One source that is not mounted, because that is the ordinary state of a
    // library on a machine that also has a NAS: it costs a run a warning and a
    // count, and it must cost it nothing else — including the rebuild below,
    // which reads the two folders and no third thing.
    cfg.paths.sources.push(sc.fx.s.with_file_name("asleep"));
    Self { sc, cfg }
  }

  /// A caption naming the photo it was shown, off that photo's own pixels.
  ///
  /// Naming it is the point: a caption pass that mixed two files up would still leave
  /// a plausible sentence somewhere, and only a caption that says which photo it
  /// describes proves the merge went into the right packet. Two files holding the same
  /// photo get the same sentence, because that is the only answer a writer with no
  /// provenance to read can honestly give.
  ///
  /// One keeper claims a recognisable place, so the one column a rebuild cannot
  /// recover has a value to lose; the rest answer with the prompt's `none`, which is a
  /// decline and so never reaches that column.
  fn caption(
    &self,
  ) -> FakeWriter<
    impl Fn(usize, &Prompt) -> Result<String> + Send + Sync,
  > {
    let place = self.sc.mode("sunset.jpg");
    FakeWriter::new(move |_, prompt| {
      let jpeg = prompt.jpeg().expect(
        "a caption is written about a photo, not a paragraph",
      );
      let photo = mode_of(jpeg);
      let claim = if photo == place {
        "Example location"
      } else {
        "none"
      };
      Ok(format!(
        "ALT: photo {photo} at golden hour\nLANDMARK: {claim}"
      ))
    })
  }

  /// A run over this library, through the same seam every run in the box uses.
  fn run(
    &self,
    opts: Options,
    writer: Option<&dyn Writer>,
  ) -> Result<Summary> {
    self.sc.judged(&self.cfg, opts, writer)
  }

  /// One run with the caption pass on.
  ///
  /// That is a config key and not a flag, so the key is set for the run and taken
  /// back after it: every other run in the box has no writer in the room, and
  /// `[describe].enabled` with nobody to ask is refused — correctly, since the
  /// alternative is a run that stored no captions and said nothing about it. The box
  /// is a script of an operator's evening, and an operator does not leave a
  /// thirty-thousand-photo generation pass on for a run that only meant to settle
  /// three folder drags.
  fn captioned(
    &mut self,
    writer: Option<&dyn Writer>,
  ) -> Result<Summary> {
    self.cfg.describe.enabled = true;
    let out = self.run(OFF, writer);
    self.cfg.describe.enabled = false;
    out
  }

  /// What `photo-collect rebuild --dry-run` prints: the folders, the rows and the
  /// packets compared, and nothing written.
  fn report(&self) -> rebuild::Report {
    rebuild::run(
      &self.cfg,
      &self.sc.fx.db,
      rebuild::Options {
        dry_run: true,
        ..Default::default()
      },
      // A report names nothing: it writes no rows, so it has no sessions to label
      // and nobody to ask about them.
      None,
    )
    .unwrap()
  }

  /// Where every photo in the box is, as the folders spell it.
  fn shelves(&self) -> Vec<(&'static str, &'static str)> {
    PHOTOS.iter().map(|n| (*n, self.sc.landed_in(n))).collect()
  }

  /// What a human does with a file manager: drag a photo's JPEG somewhere else.
  ///
  /// The move starts from the *row's* path, which is the whole point — the tool has
  /// to notice a file that is no longer where the row says it is, and a JPEG dragged
  /// out of `exclude/` is an answer the model was never given.
  fn move_file(&self, name: &str, into: Folder) {
    let from =
      self.sc.row(name).out_path.expect("a photo with a file");
    let dirs = Dirs::resolve(&self.cfg).unwrap();
    move_to(&from, dirs.dir_of(into));
  }

  /// What a person hiding a photo actually does, which is not what [`Library::move_file`]
  /// does: the file changes *name* as well as folder, because the destination already
  /// holds one of that name. `photo-frame`'s × is a rename into a hidden folder, and a
  /// file manager numbers a collision (`IMG_1 (1).jpg`); either way the basename stops
  /// identifying the photo while the file goes on doing so.
  fn hide(&self, name: &str, into: Folder) {
    let from =
      self.sc.row(name).out_path.expect("a photo with a file");
    let dirs = Dirs::resolve(&self.cfg).unwrap();
    let dest = dirs.dir_of(into);
    let original = Path::new(&from)
      .file_name()
      .unwrap()
      .to_string_lossy()
      .into_owned();
    let stem = original.strip_suffix(".jpg").unwrap_or(&original);
    let numbered = format!("{stem} (1).jpg");
    let _ = std::fs::copy(&from, dest.join(&numbered)).unwrap();
    std::fs::remove_file(&from).unwrap();
  }

  /// Every JPEG in the two folders, bytes and all: the thing a run must not touch
  /// when it has nothing to say, and the only proof of "the folders are as they were"
  /// that a re-encoded file cannot sneak past.
  fn contents(&self) -> Vec<(String, Vec<u8>)> {
    let dirs = Dirs::resolve(&self.cfg).unwrap();
    let mut out = Vec::new();
    for dir in dirs.present() {
      for path in jpeg_files(dir) {
        out.push((
          path.file_name().unwrap().to_string_lossy().into_owned(),
          std::fs::read(&path).unwrap(),
        ));
      }
    }
    out.sort();
    out
  }

  /// Every row that claims a JPEG whose `out_bytes` is not the size of that file.
  fn stale_sizes(&self) -> Vec<String> {
    stale_sizes(&self.sc.fx.db)
  }

  /// A third frame of a burst arriving after the fact: a byte-identical copy of a
  /// photo already in the library. The run has one more duplicate, and the keeper
  /// standing for it has one more name to carry — which is a keeper rewritten by the
  /// cluster pass alone, with no caption pass behind it to resize the row.
  fn admit_copy(&mut self, name: &str, of: &str) {
    self.sc.copy(name, of);
  }

  /// Every row in the manifest, as one list per photo of the columns a rebuild has
  /// to reproduce to the name it prints them under.
  ///
  /// Spelled as strings rather than compared as a `Record` so a difference names
  /// itself: the failing line is the column that drifted, not a `Debug` dump a reader
  /// has to decode. `out_path` and `near_of` keep only their basenames, because which
  /// *folder* a photo is in is a separate claim made at full length against the two
  /// folders; the source path is the list's own label, so a rebuild that re-keyed a
  /// row shows up as a row lost and a row gained rather than as a diff inside a row
  /// nobody can line up.
  ///
  /// A photo with no row at all is `None` rather than a one-column list saying so:
  /// "there is no row" is not a column, and handing it back as one meant
  /// [`drift`] had to recognise a made-up value before it could read the real ones.
  fn columns(
    &self,
  ) -> Vec<(String, Option<Vec<(&'static str, String)>>)> {
    let m = Manifest::open(&self.sc.fx.db).unwrap();
    let mut out = Vec::new();
    for name in PHOTOS {
      let key =
        self.sc.fx.s.join(name).to_string_lossy().into_owned();
      let Some(r) = m.get(&key).unwrap() else {
        out.push((name.into(), None));
        continue;
      };
      // Read by name rather than through the caption listing: this column is
      // one row's `alt`, and asking for it by keyword would tie the assertion
      // to a word in the fixture's caption. The day that sentence changes, a
      // keyword read finds nothing on both sides of the rebuild and the column
      // quietly stops being compared.
      let alt = m.caption_of(&key).unwrap().unwrap_or_default();
      out.push((
        name.into(),
        Some(vec![
          ("status", r.status.as_str().to_string()),
          ("size", measured(r.size)),
          ("mtime", measured(r.mtime_ns)),
          ("sha", or(r.sha256)),
          ("phash", or(r.phash)),
          ("format", or(r.format)),
          ("taken_at", or(r.taken_at)),
          ("decision", or(r.decision)),
          ("answers", or(r.answers)),
          ("near_of", or(r.near_of.as_deref().map(base))),
          (
            "near_dist",
            r.near_dist.map(|d| d.to_string()).unwrap_or_default(),
          ),
          ("out", or(r.out_path.as_deref().map(base))),
          ("out_bytes", r.out_bytes.to_string()),
          ("error", or(r.error)),
          ("alt", alt),
        ]),
      ));
    }
    out
  }

  /// The id of the one session this library makes: three keepers in `final/`
  /// taken minutes apart, over the box's `min_photos` of two.
  fn only_session(&self) -> String {
    self
      .listing()
      .first()
      .expect("the box makes one session")
      .id
      .clone()
  }

  /// The sessions `photo-collect occasions` would print, newest first.
  fn listing(&self) -> Vec<Session> {
    Manifest::open(&self.sc.fx.db)
      .unwrap()
      .sessions(
        &Listing {
          limit: 30,
          ..Default::default()
        },
        0.5,
      )
      .unwrap()
      .sessions
  }

  /// The session on the listing under `id`.
  ///
  /// `None` means the grouping no longer makes that afternoon at all, which is a
  /// different loss from an afternoon nobody has named — and asking for the name
  /// alone cannot tell the two apart, which is exactly the pair a rebuild is
  /// supposed to get right.
  fn session(&self, id: &str) -> Option<Session> {
    self.listing().into_iter().find(|s| s.id == id)
  }

  /// Delete the manifest the way losing one does: database and sidecars both.
  fn lose_manifest(&self) {
    for suffix in ["", "-wal", "-shm"] {
      let mut name = self.sc.fx.db.as_os_str().to_os_string();
      name.push(suffix);
      let _ = std::fs::remove_file(PathBuf::from(name));
    }
    assert!(!self.sc.fx.db.exists(), "the database is really gone");
  }

  /// A naming model, for the one test that turns `[occasions].name` on.
  ///
  /// It is picky on purpose, from inside the reply: a label has to be asked for with
  /// no photo (the frames were already read by the pass that wrote the captions this
  /// brief quotes), and the brief has to carry the caption the rebuild recovered out
  /// of `sunset.jpg`'s own packet. So a name that lands on the afternoon proves the
  /// sentence it was made from came back with the rows, which is the whole claim step
  /// 5 made about a lost database.
  fn namer(
    &self,
  ) -> FakeWriter<
    impl Fn(usize, &Prompt) -> Result<String> + Send + Sync,
  > {
    let caption =
      format!("photo {} at golden hour", self.sc.mode("sunset.jpg"));
    FakeWriter::new(move |_, prompt| {
      assert!(
        prompt.jpeg().is_none(),
        "a session is named off the library, not off a photograph"
      );
      let brief = prompt.instruction();
      assert!(
        brief.contains(&caption),
        "the recovered caption is what the label is made of: {brief}"
      );
      assert!(brief.contains("portrait"), "and the tally: {brief}");
      Ok("NAME: zoo, late afternoon".to_string())
    })
  }

  /// `photo-collect rebuild`, over the configured folders. `writer` is the naming
  /// model, which only matters with `[occasions].name` on. Nothing else: a rebuild
  /// takes no arguments beside the folders and `--dry-run`, because there is no
  /// value left the photos do not carry.
  fn rebuild(&self, writer: Option<&dyn Writer>) -> rebuild::Report {
    rebuild::run(
      &self.cfg,
      &self.sc.fx.db,
      rebuild::Options {
        ..Default::default()
      },
      writer,
    )
    .unwrap()
  }

  /// How the description pass stands: keepers, how many have alt text, how many
  /// claim a place.
  fn captions(&self) -> (i64, i64, i64) {
    let c = Manifest::open(&self.sc.fx.db)
      .unwrap()
      .caption_counts()
      .unwrap();
    (c.keepers, c.described, c.landmarks)
  }
}

/// The columns that are facts about a *source file* rather than about a photo.
///
/// A row with no JPEG of its own is recovered from exactly one thing: the `dup=` line
/// on the keeper that stands for it, which names a content hash and a distance and
/// nothing else. So the four facts about the source itself — its size, its mtime, the
/// format it was read as, and the perceptual hash, which is measured off pixels and so
/// lives in a file or nowhere — are gone with it. That is the list `drift` forgives,
/// and `a_library_survives_losing_its_manifest` pays the whole of it back on the run
/// after the rebuild rather than leaving the leniency resting on a sentence in the
/// README.
const FILE_FACTS: [&str; 4] = ["size", "mtime", "phash", "format"];

/// Every column that came back different, one line each as
/// `photo · column · was → is`.
///
/// Written out as text rather than compared row-by-row so the expectation reads as
/// the list of things a rebuild does not recover — which is the claim this test is
/// really making, and the one README states in prose. A drift the format does not
/// predict fails by printing itself.
///
/// **A row with a JPEG of its own has to come back exactly**, and that is most of the
/// library: the packet in the file carries its hashes, its capture time, the size and
/// mtime of the source it came out of, and the sentence somebody paid for. A row like
/// that coming back different is a bug — in the pass that rewrote the file without
/// saying so, or in the reader that recovered it.
///
/// **A row with no JPEG of its own comes back with only what spoke for it**: the
/// keeper standing in for a duplicate. A `dup=` line has never read the source it
/// names, so the four facts about a source in [`FILE_FACTS`] are gone with it. The
/// loss is a read rather than a judgement — the next ingest re-meets the source,
/// re-derives all four for the cost of one decode, and files the photo against the row
/// already waiting for it — and it is only ever forgiven in that direction: a missing
/// value where a file had one. A rebuild that *changed* one of them, or lost one its
/// own JPEG claimed, prints here like any other bug.
///
/// **A row that owns no file at all is allowed to be gone entirely, and two are.**
/// `unsupported` is a claim about this binary — what it cannot decode — and `error` is
/// a claim that nobody answered, and neither ever wrote a JPEG for a recovery to read.
/// Nothing is lost with them, because both re-derive by running again: the next
/// `ingest` writes an `unsupported` row off one `stat`, and re-asks about a photo that
/// failed, which *is* the free retry. `a_library_survives_losing_its_manifest` asserts
/// both gaps exist, then shows the run that fills them.
fn drift(
  before: &[(String, Option<Vec<(&'static str, String)>>)],
  after: &[(String, Option<Vec<(&'static str, String)>>)],
) -> Vec<String> {
  let mut out = Vec::new();
  for (name, was) in before {
    // `before` is the library as it stood, so every photo in it has a row. One
    // without is the fixture's problem rather than the rebuild's, and blaming
    // the rebuild for it would send a reader to the wrong half of the test.
    let Some(was) = was else {
      panic!("{name} had no row to begin with, so nothing here can be drift");
    };
    let (_, now) =
      after.iter().find(|(n, _)| n == name).unwrap_or_else(|| {
        panic!("{name} is not in the listing at all")
      });
    // Two rows are allowed to be gone, and both for the same reason: a status that
    // names no folder owns no JPEG, so nothing in the library describes it and a
    // recovery reading only JPEGs has nothing to read. `error` is the photo the model
    // refused; `unsupported` is a claim about the *binary*, and only in the builds
    // that cannot decode the file. Neither is a decision anybody made, and the next
    // `ingest` of a mounted tree makes the row again — for an `unsupported`, off one
    // `stat`; for an `error`, by asking again, which is the free retry. Any other row
    // that comes back missing is the loss this test exists to catch, and says so here.
    let Some(now) = now else {
      let missing = cell(was, "status", name);
      assert!(
        [Status::Error, Status::Unsupported]
          .iter()
          .any(|s| *missing == s.as_str()),
        "{name} has no row after the rebuild, and only a row that owns no file \
         is allowed to lose one, not {missing}"
      );
      continue;
    };
    let owns_a_file = !cell(now, "out", name).is_empty();
    for (column, was) in was {
      let is = cell(now, column, name);
      if was == is
        || (!owns_a_file
          && is.is_empty()
          && FILE_FACTS.contains(&column))
      {
        continue;
      }
      out.push(format!("{name} · {column} · {was} → {is}"));
    }
  }
  out
}

/// One column of one row, naming both when it is not there.
fn cell<'a>(
  row: &'a [(&'static str, String)],
  name: &str,
  photo: &str,
) -> &'a String {
  &row
    .iter()
    .find(|(c, _)| *c == name)
    .unwrap_or_else(|| panic!("no column {name} for {photo}"))
    .1
}

/// The JPEGs a folder holds — the same set a run's read and a `rebuild` read.
fn jpeg_files(dir: &Path) -> Vec<PathBuf> {
  let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
    .unwrap()
    .flatten()
    .map(|e| e.path())
    .filter(|p| {
      p.is_file() && p.extension().is_some_and(|e| e == "jpg")
    })
    .collect();
  out.sort();
  out
}

fn base(path: &str) -> String {
  Path::new(path)
    .file_name()
    .map(|n| n.to_string_lossy().into_owned())
    .unwrap_or_else(|| path.to_string())
}

fn or(value: Option<String>) -> String {
  value.unwrap_or_default()
}

/// One half of a row's cache key, spelled blank where the column spells it zero.
///
/// `size` and `mtime_ns` are the only columns whose zero means "nothing was measured"
/// rather than "measured, and this" — which is what a row for a photo with no file of
/// its own holds, and every other row's source is never zero bytes. `drift` forgives a
/// rebuild exactly what a rebuild cannot know, and reading a missing fact as missing is
/// what lets it tell that from a changed one.
fn measured(value: i64) -> String {
  (value != 0).then(|| value.to_string()).unwrap_or_default()
}

/// The claim the whole design rests on, run against a library that has every shape a
/// library has: delete the manifest, read the library back out of its own files, and
/// get the same library.
///
/// The sequence is an operator's, which is the only way it catches anything: ingest,
/// correct the tool three times in a file manager, ingest again, report, then delete
/// the database and rebuild.
#[test]
fn a_library_survives_losing_its_manifest() {
  let mut lib = Library::new();

  // ── The first run: ten photos, each one a different rule. ────────────────
  let captions = lib.caption();
  let first = lib.captioned(Some(&captions)).unwrap();
  assert_eq!(first.scanned, 10);
  assert_eq!(
    first.skipped_roots, 1,
    "the share that was not mounted is a count, not a smaller library"
  );
  assert_eq!(
    (first.wrote, first.keepers, first.exclusions),
    (6, 2, 3),
    "five photos the folders sorted, and the thumbnail the floor sorted"
  );
  assert_eq!(
    first.keepers + first.exclusions + first.too_small,
    first.wrote,
    "the parenthesised group on the line is the whole of `wrote`"
  );
  assert_eq!(
    first.untouched(),
    0,
    "a first run opened every photo it found, so it has nothing to report \
     as untouched"
  );
  assert_eq!(
    (first.dup_exact, first.dup_near, first.too_small),
    (1, 1, 1),
    "the two copies and the thumbnail: none of them a decision, and none of \
     them asked"
  );
  assert_eq!(
    first.errors + first.unsupported,
    2,
    "the RAW and the refused photo, whichever way this build reads a RAW"
  );
  // Which of the two counts the RAW lands in is a fact about the binary: with
  // `raw` compiled in it is refused by the decoder after its bytes are read,
  // without it by the build before they are.
  assert_eq!(
    first.unsupported,
    usize::from(!cfg!(feature = "raw")),
    "`unsupported` is exactly the RAW, and exactly in the builds that cannot \
     decode it"
  );
  assert_eq!(
    lib.sc.asked(),
    6,
    "the five the folders sorted, plus the one the model refused"
  );
  assert_eq!(
    captions.asked(),
    2,
    "and only the keepers were described"
  );
  assert_eq!(
    lib.shelves(),
    vec![
      ("blur.jpg", "exclude"),
      // Refused, so it is in neither folder and owns nothing: an error is a to-do
      // item, and the only place it is written down is its row.
      ("dodgy.jpg", "none"),
      ("portrait.jpg", "final"),
      ("portrait-copy.jpg", "none"),
      ("portrait-reexport.jpg", "none"),
      ("receipt.jpg", "exclude"),
      ("scan.cr2", "none"),
      ("sunset.jpg", "final"),
      ("thumb.jpg", "exclude"),
      ("wobbly.jpg", "exclude"),
    ]
  );

  // The row's `out_bytes` is a claim about the file it points at, and two passes
  // have already rewritten that file since the encoder wrote it.
  assert_eq!(
    lib.stale_sizes(),
    Vec::<String>::new(),
    "no row quotes a size its JPEG disagrees with"
  );

  // A keeper's packet has to name the two photos it stands for, or the rebuild at
  // the end of this test loses both of them.
  let keeper = std::fs::read(
    lib.sc.row("portrait.jpg").out_path.expect("placed"),
  )
  .unwrap();
  let packet = provenance::from_exif(&keeper)
    .unwrap()
    .expect("a keeper is stamped");
  assert_eq!(packet.dup.len(), 2, "{:?}", packet.dup);
  let captioned =
    format!("photo {} at golden hour", lib.sc.mode("portrait.jpg"));
  assert_eq!(
    packet.alt.as_deref(),
    Some(captioned.as_str()),
    "the caption in the keeper's file is the sentence written about that \
     keeper, and not one written about some other photo"
  );
  assert_eq!(lib.captions(), (2, 2, 1), "one of them claims a place");

  // ── The three corrections a person makes in a file manager. ──────────────
  lib.move_file("wobbly.jpg", Folder::Final);
  lib.move_file("receipt.jpg", Folder::Final);
  lib.move_file("portrait.jpg", Folder::Exclude);

  // ── The second run: it settles the folders and asks about one photo. ──────
  let before_moves = lib.contents();
  let second = lib.run(OFF, None).unwrap();
  assert_eq!(
    second.queued, 1,
    "a folder move is not a decision to redo — the one photo queued is \
     `dodgy.jpg`, retried because a failed target is a missing one"
  );
  assert_eq!(
    lib.sc.asked(),
    7,
    "and nothing reached the model to find out what three drags already said: \
     the sixth question and the seventh are the same refused photo, asked again"
  );
  assert_eq!(second.errors, 1, "asked again, and failed again");
  assert_eq!(
    lib.contents(),
    before_moves,
    "and settling the folders re-encoded nothing: the file a hand moved is the \
     file the row goes on pointing at, which is the whole reason rescuing a \
     pile out of `exclude/` is free"
  );
  assert_eq!(
    lib.shelves(),
    vec![
      ("blur.jpg", "exclude"),
      ("dodgy.jpg", "none"),
      // A veto of a photo the model had already kept: out, terminal, and the
      // one row in the box whose `decision` says `keep` under an `excluded`
      // status.
      ("portrait.jpg", "exclude"),
      ("portrait-copy.jpg", "none"),
      ("portrait-reexport.jpg", "none"),
      // Rescued: the model said receipt, a person said keep, and the folder
      // won — with the probabilities left behind to say so.
      ("receipt.jpg", "final"),
      ("scan.cr2", "none"),
      ("sunset.jpg", "final"),
      ("thumb.jpg", "exclude"),
      ("wobbly.jpg", "final"),
    ]
  );
  // The two copies were folded into `portrait.jpg`, and it just left the
  // library. Nothing re-files them: a duplicate is a fact about bytes, not a
  // decision about a folder, and the keeper that stands for them is still the
  // row that answers for them wherever it is.
  assert_eq!(
    lib.sc.row("portrait-copy.jpg").status,
    Status::DupExact
  );
  assert_eq!(
    lib.sc.row("portrait-reexport.jpg").status,
    Status::DupNear
  );
  // The rescue is exactly the shape the reclassification guard exists to leave
  // alone: the folder says `keep`, the probabilities still say *receipt*, and both
  // are true at once. What holds that apart from a threshold that moved is the
  // recorded criteria, and `moving_the_criteria_does_not_undo_a_rescue` runs the
  // guard over this box; what matters here is the raw material, which has to survive
  // into the JPEG too or a rebuilt library stops honouring a hand it never saw.
  let criteria = lib.cfg.model.criteria();
  let calls = |name: &str| {
    Answers::from_json(
      lib.sc.row(name).answers.as_deref().unwrap_or_default(),
    )
    .map(|a| decide::classify(&a, &criteria))
  };
  assert_eq!(calls("receipt.jpg"), Some(Decision::Exclude));
  assert_eq!(
    lib.sc.row("receipt.jpg").decision.as_deref(),
    Some("keep"),
    "the model's objection is on the row under a folder that overruled it"
  );
  assert_eq!(
    calls("blur.jpg"),
    Some(Decision::Exclude),
    "and the exclusion nobody argued with is in the folder its answers name"
  );
  assert_eq!(
    lib.sc.row("blur.jpg").decision.as_deref(),
    Some("exclude")
  );

  // A session name: the one value in this database that used to be unrecoverable,
  // and the one a rebuild therefore used to lose. It is a cache entry now — derived
  // from the categories and the captions, both of which come back out of the JPEGs —
  // so `[occasions].name` goes on here, between the run and the loss, and the
  // recovery is expected to name the library with no manifest to have held a label
  // and nobody in the loop to type one.
  lib.cfg.occasions.name = true;
  let session = lib.only_session();

  // ── The read: folders, rows and packets in agreement. ───────────────────
  //
  // And this is the same read step 4 made one: `rebuild --dry-run` reports what the
  // cheap pass and the packets say, and an ordinary `ingest` reconciles the same way
  // before it queues a photo. `a_dry_run_and_a_run_report_the_same_drift` is the run
  // twice over; what is asserted here is that after a run settled the three drags
  // there is nothing left to report, and that the sweep read the files rather than
  // skipping past them.
  let report = lib.report();
  assert!(
    report.is_settled(),
    "the folders and the rows agree after a run: {:?}",
    report.findings
  );
  assert_eq!(
    report.agreed, 6,
    "every file a row claims was asked — three in each folder, and the refused \
     photo is not among them because it has no file to ask"
  );

  // ── The manifest goes, and the library is read back out of itself. ───────
  let before = lib.columns();
  lib.lose_manifest();
  let namer = lib.namer();
  let rebuilt = lib.rebuild(Some(&namer));
  assert_eq!(
    (
      rebuilt.keepers,
      rebuilt.excluded,
      rebuilt.duplicates,
      rebuilt.unresolved().len(),
      rebuilt.unnamed
    ),
    // Three keepers because the veto moved `portrait.jpg` out of `final/`. No
    // failure count at all: a rebuild reads the two folders, and a failure owns no
    // file, so the photo the model refused is simply not in what comes back — which
    // is the free retry, not a hole. The RAW is the same story in exactly the builds
    // that cannot decode one; with the feature it is an ordinary error row too.
    //
    // And nothing left to fix, which is a different claim from the six orphan findings
    // this pass *started* from: with the manifest gone, every file in the library was a
    // photo no row stood behind, and a recovery that reported each one as a finding
    // after writing its row would print six lines to say it had done its job.
    (3, 3, 2, 0, 0),
    "{}",
    rebuilt.line()
  );
  // Two claims, and only a test that asks them apart can hold both: the afternoon
  // comes back, because a session is a function of `taken_at` and every stamped file
  // carries one; and it comes back *named*, because a label is derived from the
  // categories and the caption under it, both of which travelled inside the same
  // JPEGs. Asking for the name alone cannot tell a lost grouping from an unnamed one
  // — which is how a rebuild that lost the grouping entirely used to pass a test
  // about losing a label.
  let grouped = lib.session(&session).expect(
    "the rebuild re-grouped the afternoon out of the capture times in its own files",
  );
  assert_eq!(
    grouped.photos, 3,
    "the three keepers `final/` holds, grouped again with nothing asked"
  );
  assert_eq!(
    grouped.name.as_deref(),
    Some("zoo, late afternoon"),
    "…and named, out of what the recovered rows say: the fake refused any brief \
     that did not quote the caption `sunset.jpg`'s own packet brought back"
  );
  assert_eq!(
    namer.asked(),
    1,
    "one afternoon in the library, one request about it, and nobody asked to type it"
  );

  // The whole claim, column by column. The one rule that decides what may differ
  // lives in `drift` — a row with a JPEG of its own comes back exactly — so what is
  // left to assert here is nothing at all, and any difference the format cannot
  // account for has to print itself.
  let after = lib.columns();
  assert_eq!(
    drift(&before, &after),
    Vec::<String>::new(),
    "the rebuilt library is the library that was lost"
  );

  // …and the things `drift` forgave were really forgivable, or the claim above
  // is vacuous. These two rows have no JPEG of their own: they speak for their
  // keeper's list, and neither the list nor the keeper ever read a source file.
  for name in ["portrait-copy.jpg", "portrait-reexport.jpg"] {
    let r = lib.sc.row(name);
    assert_eq!(
      (r.size, r.mtime_ns),
      (0, 0),
      "{name} came back not knowing what its source was, which is the loss \
       the run below exists to pay for"
    );
  }
  // …and two rows are not merely ignorant but gone: the refused photo, and the RAW
  // in exactly the builds that could not read it. That is the absence `drift` was
  // told to allow, and the one thing a rebuild may lose outright — neither owns a
  // file, so nothing in the library describes either one, and both are claims that
  // re-derive by running again rather than decisions anybody made. Compile `raw` in
  // and the RAW is an error like any other, so the same rule reaches it.
  let gone_after_rebuild = |name: &str| -> bool {
    let path = lib.sc.fx.s.join(name).to_string_lossy().into_owned();
    Manifest::open(&lib.sc.fx.db)
      .unwrap()
      .get(&path)
      .unwrap()
      .is_none()
  };
  assert!(
    gone_after_rebuild("dodgy.jpg"),
    "a failure wrote no file, so a rebuild has nothing to recover but the fact \
     that it failed"
  );
  assert_eq!(
    gone_after_rebuild("scan.cr2"),
    !cfg!(feature = "raw"),
    "the one row about the binary is a row not recovered only where the binary \
     really cannot read it"
  );

  // ── And the rebuilt library agrees with its own files. ───────────────────
  //
  // The read is the next command an operator runs after a rebuild, and the rebuilt
  // rows are new claims about files this tool did not just write: a keeper whose
  // packet contradicts the row recovered from it means the reader and the writer of
  // the packet disagree. The refused photo is not asked at all, in either sense: it
  // has no file, and a row with no file is a missing target or nobody's, never a
  // disagreement about a photo.
  let report = lib.report();
  assert!(
    report.is_settled(),
    "the recovered library reports against itself: {:?}",
    report.unresolved()
  );
  assert_eq!(
    report.agreed, 6,
    "the six files the two folders hold, and nothing else"
  );

  // ── The next ingest pays the loss back. ──────────────────────────────────
  //
  // The four facts `drift` forgives are forgiven because they cost a read, not
  // because they are gone: every photo whose source came back under a mount is
  // re-met, re-measured and filed against the row that was waiting for it. Without
  // this, the leniency above is a claim about the format that nothing checks.
  //
  // Three of the four are answered without a model — a hash answers for a duplicate
  // and the build's own decoder answers for a RAW it cannot read. The fourth is
  // `dodgy.jpg`, and it *is* asked again, which is the design and not a leak: it has
  // no file, so a rebuild had nothing to recover but the fact that it failed, and a
  // failure is a to-do item. Retrying it is the free retry step 2 promises, and it
  // fails again here because the fixture's judge never changed its mind.
  // The namer comes back for this run, because `[occasions].name` is on and a run
  // that means to name has to be able to — and it is *called* here for the same
  // reason: a rebuild that named the afternoon should leave the next run with
  // nothing to ask, which is the idempotence the key promises an overnight ingest.
  let third = lib.run(OFF, Some(&namer)).unwrap();
  assert_eq!(
    third.queued, 4,
    "the two copies, the RAW and the refused photo: every photo whose row the \
     rebuild could not finish — and in a build without `raw`, the RAW had no row \
     at all to correct until this run wrote one"
  );
  assert_eq!(
    third.errors, 1,
    "the refused photo, asked again because nothing about it survives a rebuild"
  );
  assert_eq!(
    lib.sc.asked(),
    8,
    "two more questions in three runs, and they are the same refused photo \
     asked once per run: it owns no file, so a rebuild had nothing to recover, \
     and everything else the library was asked out of its own rows and JPEGs"
  );
  assert_eq!(
    drift(&before, &lib.columns()),
    Vec::<String>::new(),
    "so the recovered library *becomes* the library that was lost, column for \
     column, on the run after the one that recovered it"
  );
  assert_eq!(
    namer.asked(),
    1,
    "and the run after the recovery asked about nothing: the rebuild named the \
     afternoon, a named session is off the queue, and a nightly ingest does not \
     pay twice for the same label"
  );

  // The landmark is the loss README names and `Record` cannot show: it is not a
  // column a row fetch returns, so it is asserted where the count lives.
  //
  // One described keeper rather than three, which is the fixture and not a loss: of
  // the three photos `final/` holds now only `sunset.jpg` was ever captioned, and
  // `wobbly.jpg` and `receipt.jpg` — rescued by hand two minutes ago — are what the
  // next run with `[describe].enabled` writes.
  assert_eq!(
    lib.captions(),
    (3, 1, 0),
    "the keeper that had a caption kept it out of its own file, and the one \
     place a claim went down with the database it only ever lived in"
  );

  // And the one reason no decision column spells: the size floor's. It used to come
  // back out of `decisions.tsv`, by matching this row's key to a line beside the
  // folder. Now the JPEG's own packet says what was measured, and the recovery re-says
  // the sentence the run wrote. `every_identity_form_keys_one_photo_the_same_two_ways`
  // in `rebuild.rs` is the case where the two numbers provably differ — a source
  // resized on the way out — and this is the ordinary one.
  assert_eq!(
    lib.sc.row("thumb.jpg").error.as_deref(),
    Some("too small: 40x40"),
    "the floor's reason survives a deleted manifest out of the photo itself"
  );
}

/// The guard at the size it matters, over a shelf that holds every shape a library
/// holds.
///
/// Ten photos and one config edit: `review_lo` goes up, so nothing the model
/// objected to any more. Four rows disagree with the new criteria and they split
/// exactly down the line the guard is drawn on — the one photo the model excluded and
/// nobody argued with comes in, and the two rescues and the veto stay exactly where
/// the person left them. Nothing about those four reaches a model to find that out
/// (the run's single call is `dodgy.jpg`, which owes a JPEG either way). This is the
/// guard at library size, where the folders are the evidence; the one moved and the
/// three left to a hand are counted and printed by the pass itself, asserted there by
/// `reclassifying_moves_the_rows_the_criteria_moved_and_not_the_others`.
///
/// What makes the split provable rather than lucky is that `receipt.jpg`,
/// `wobbly.jpg` and `blur.jpg` carry answers that classify the *same way* under the
/// recorded criteria, and end up in two different folders. A rule that only compared
/// `decision` against `answers` — all the retired `--re-ask` warning could do —
/// cannot tell those four apart at all, so it had to warn instead of promising. The
/// folder, read against the criteria that were in force when it was filled, can.
#[test]
fn moving_the_criteria_does_not_undo_a_rescue() {
  let mut lib = Library::new();
  let captions = lib.caption();
  lib.captioned(Some(&captions)).unwrap();

  // Two rescues and one veto, settled by an ordinary run.
  lib.move_file("receipt.jpg", Folder::Final);
  lib.move_file("wobbly.jpg", Folder::Final);
  lib.move_file("portrait.jpg", Folder::Exclude);
  lib.run(OFF, None).unwrap();
  let before = lib.shelves();
  let asked = lib.sc.asked();

  // Nothing the default list objected to any more.
  lib.cfg.model.review_lo = 1.0;
  lib.run(OFF, None).unwrap();

  assert_eq!(
    lib.sc.asked(),
    asked + 1,
    "and the one call is `dodgy.jpg`, which owes a JPEG whatever the criteria \
     say: nothing about the four rows below reached a model, because their \
     probabilities were already on the rows"
  );
  assert_eq!(
    lib.shelves(),
    vec![
      // The model's own exclusion, and the only one the new criteria move in.
      ("blur.jpg", "final"),
      ("dodgy.jpg", "none"),
      // The veto: the recorded criteria kept it, and so does the run.
      ("portrait.jpg", "exclude"),
      ("portrait-copy.jpg", "none"),
      ("portrait-reexport.jpg", "none"),
      // Both rescues, untouched: same answers as `blur.jpg`, opposite outcome,
      // because a hand is what put them here.
      ("receipt.jpg", "final"),
      ("scan.cr2", "none"),
      ("sunset.jpg", "final"),
      // No answers at all: the floor's row is not the arithmetic's to read.
      ("thumb.jpg", "exclude"),
      ("wobbly.jpg", "final"),
    ],
    "the folders before were {before:?}"
  );

  // The moved photo's JPEG travelled with its row, or the next `rebuild` would move
  // the row straight back out of the folder the pass had just chosen.
  let moved = lib.sc.row("blur.jpg");
  assert_eq!(moved.status, Status::Placed);
  assert_eq!(moved.decision.as_deref(), Some("keep"));
  assert!(
    Path::new(moved.out_path.as_deref().unwrap()).exists(),
    "the file is where the row says it is"
  );
  // And the criteria are on record, so the pass is over: a second run re-prints
  // nothing, re-moves nothing and re-encodes nothing.
  let contents = lib.contents();
  lib.run(OFF, None).unwrap();
  assert_eq!(
    lib.contents(),
    contents,
    "the same criteria twice move nothing and re-encode nothing"
  );
}

/// There is no queue, which is not the same as there being nothing to look at: a
/// photo whose answer was a wobble is excluded *by* that wobble, keeps its
/// probabilities in the file beside it, and is not asked about again — only a
/// question it never answered, or a hand on its JPEG, takes it back.
///
/// What this replaces is the bug the retired plan has on record. A `review` standing in
/// `review/` meant "where the model left it" to one reader and "a look that is owed" to
/// the other, so an ordinary run re-derived an undecided row out of a folder the photo
/// had never left, called that unfinished work, re-encoded the photo, re-asked the model,
/// and printed the whole pile to the report as a gesture nobody had made. Every day
/// the pile waited, and forever. One folder and one word leave nothing to re-derive.
#[test]
fn a_wobble_is_an_answer_and_nobody_asks_again() {
  let lib = Library::new();
  lib.run(OFF, None).unwrap();
  assert_eq!(lib.sc.landed_in("wobbly.jpg"), "exclude");

  // `rebuild --dry-run` is the command that tells an operator what to look at, so
  // it is the one that must not report a placement as a gesture: `ingest` applies
  // the very same read, and a move reported here is a model call spent there.
  let report = lib.report();
  assert!(
    report.is_settled(),
    "an untouched library has nothing to report: {:?}",
    report.unresolved()
  );

  let asked = lib.sc.asked();
  let jpeg =
    std::fs::read(lib.sc.row("wobbly.jpg").out_path.expect("a JPEG"))
      .unwrap();
  let second = lib.run(OFF, None).unwrap();
  assert_eq!(
    second.queued,
    1,
    "an exclusion is terminal, wobble or not — the one item on the list is the \
     refused photo, which is owed a JPEG on every run"
  );
  assert_eq!(
    lib.sc.asked(),
    asked + 1,
    "and that one question is `dodgy.jpg`'s: nothing was asked about the wobble"
  );
  let row = lib.sc.row("wobbly.jpg");
  assert_eq!(row.status, Status::Excluded);
  assert_eq!(
    row.decision.as_deref(),
    Some("exclude"),
    "unsure is an answer, and an answer is a decision"
  );
  assert_eq!(
    decide::classify(
      &decide::Answers::from_json(
        row.answers.as_deref().expect("asked, so answers were stored")
      )
      .expect("readable"),
      &lib.cfg.model.criteria()
    ),
    Decision::Exclude,
    "and the row can still prove it: re-running the stored probabilities is now \
     the only way anything reads which answer put a photo out"
  );
  // …and so does the JPEG. Step 1's claim is that an unsure photo carries its own
  // record, and `exclude/` is the appeal path: the file a person is holding has to
  // be able to say why it is out, or the drag back into `final/` is a guess. The
  // keeper-side half of this is `a_placed_jpeg_carries_the_provenance_the_row_claims`;
  // this is the half where losing it actually costs something.
  assert_eq!(
    packet(&lib, "wobbly.jpg").answers.as_deref(),
    row.answers.as_deref(),
    "the probabilities that excluded it are inside the file, not only in the row"
  );
  assert_eq!(
    std::fs::read(row.out_path.expect("still there")).unwrap(),
    jpeg,
    "and its JPEG was not re-encoded to say the same thing"
  );
}

/// A keeper rewritten by exactly one pass, with nothing behind it to tidy up after.
///
/// The cluster names and the caption both grow a finished JPEG, and they run in that
/// order on the same file — so checking the row's `out_bytes` at the end of a run sees
/// the *caption's* number and never notices the cluster leaving a stale one behind: the
/// caption sizes whatever it just rewrote, cluster names included. A third frame of the
/// burst arriving makes the cluster pass the last hand on the file, which is the only
/// way to ask the question at all.
#[test]
fn a_third_frame_moves_the_size_the_keeper_quotes() {
  let mut lib = Library::new();
  let captions = lib.caption();
  lib.captioned(Some(&captions)).unwrap();
  assert_eq!(
    lib.stale_sizes(),
    Vec::<String>::new(),
    "every row that claims a JPEG quotes its real size"
  );

  lib.admit_copy("portrait-third.jpg", "portrait.jpg");
  let third = lib.run(OFF, None).unwrap();
  assert_eq!(
    (third.scanned, third.dup_exact, third.queued),
    (11, 1, 2),
    "one new source, answered by a content hash, and the refused photo asked \
     again because a failed target is a missing one"
  );
  assert_eq!(
    lib.sc.asked(),
    7,
    "the new copy costs no inference — the keeper already speaks for those bytes — \
     and the sixth is `dodgy.jpg`, retried on every run"
  );
  assert_eq!(
    packet(&lib, "portrait.jpg").dup.len(),
    3,
    "the keeper now answers for three sources, and says all three names in its \
     own packet"
  );
  assert_eq!(
    lib.stale_sizes(),
    Vec::<String>::new(),
    "and the pass that grew the file moved the number the row quotes: a rebuild \
     reads the file, so a stale row here is a recovered library that disagrees \
     with the one it replaced"
  );
}

/// Every row that claims a JPEG whose `out_bytes` is not the size of that file.
///
/// The rule in one line, and the reason four statements exist to keep it: the encoder
/// writes `out_bytes`, and the cluster names, the caption and the retitle after a source
/// moved each go on rewriting the finished file. It is asserted against the disk rather
/// than across a rebuild because those passes share a file — the caption sizes whatever
/// it just rewrote, so it repairs a number the cluster left behind, and a before/after
/// comparison alone never notices the pass that ran first.
fn stale_sizes(db: &Path) -> Vec<String> {
  let m = Manifest::open(db).unwrap();
  m.outputs()
    .unwrap()
    .into_iter()
    .filter_map(|r| {
      // A row whose file has gone is the read's finding, not this one.
      let out = r.out_path.as_deref()?;
      let on_disk = std::fs::metadata(out).ok()?.len();
      (r.out_bytes != on_disk as i64).then(|| {
        format!(
          "{} · row {} · file {on_disk}",
          base(out),
          r.out_bytes
        )
      })
    })
    .collect()
}

/// What a photo's own file says about itself.
fn packet(lib: &Library, name: &str) -> provenance::Provenance {
  let out = lib.sc.row(name).out_path.expect("a photo with a file");
  provenance::from_exif(&std::fs::read(out).unwrap())
    .unwrap()
    .unwrap_or_else(|| panic!("{name} is not stamped"))
}

/// A source renamed as a file, which is the one rewrite of a finished packet that
/// never re-encodes the photo — so it is the one whose size the encoder's number says
/// nothing about, and the one the box cannot reach: nothing in a ten-photo script
/// renames a source, and renaming the source *root* is an unmounted drive, not a move.
#[test]
fn a_renamed_source_retitles_its_keeper_and_its_size() {
  let mut sc = Scenario::tagged("rename");
  sc.photo("sunset.jpg", Verdict::Say(KEEP));
  let cfg = sc.config();
  sc.run(&cfg, OFF).unwrap();
  let out = sc.row("sunset.jpg").out_path.expect("placed");
  let stamped = std::fs::metadata(&out).unwrap().len() as i64;

  // One file, renamed. Nothing else in the library moved, and the bytes did not.
  std::fs::rename(
    sc.fx.s.join("sunset.jpg"),
    sc.fx.s.join("example-location-zoo.jpg"),
  )
  .unwrap();
  let again = sc.run(&cfg, OFF).unwrap();
  assert_eq!(
    (again.scanned, again.queued, again.renamed, again.restamped, again.wrote),
    (1, 1, 1, 1, 0),
    "the cascade followed the row by content hash, rewrote the packet that names \
     the source, and encoded nothing"
  );
  assert_eq!(
    sc.asked(),
    1,
    "and a rename asks the model nothing about a photo it already decided — which \
     is the half the front of the run could not know, since it called this photo \
     `no row` before anything had been hashed. See Reason::New."
  );

  let row = sc.row("example-location-zoo.jpg");
  assert_eq!(
    row.out_path.as_deref(),
    Some(out.as_str()),
    "the same JPEG, with no second copy written where the new name would put it"
  );
  let now = std::fs::metadata(&out).unwrap().len() as i64;
  assert!(
    now > stamped,
    "a longer basename makes a longer packet, which is the whole reason this \
     pass owes the row a number"
  );
  assert_eq!(
    stale_sizes(&sc.fx.db),
    Vec::<String>::new(),
    "and it recorded the size of the file it just rewrote"
  );
}

/// Step 4: one reader of the library, at two costs, reporting the same thing.
///
/// `rebuild --dry-run` opens every JPEG and reports; `ingest` stats the rows, opens
/// only the files whose name no row claims, and applies. Two costs, not two opinions —
/// and "three readings of the same packet block with three vocabularies for what
/// disagreed" is the thing this step deletes, so it is asserted rather than trusted:
///
/// - Every finding the report makes that is not about a packet's contents is one the
///   run sees too. A report naming a gesture no run will act on sends somebody to a
///   file manager for nothing.
/// - Every finding the run has is one the report made. A run quietly settling what the
///   report never mentioned is a report that hides a gesture — and after it, a hide
///   nobody can explain.
/// - What the report has and the run does not is exactly the half a packet has to
///   answer for itself: a file that disagrees with its row, a file with no packet, a
///   file that would not open. The cheap pass does not read the files its rows already
///   account for, so it has no opinion about them — a price, not a disagreement.
///
/// The drift is the whole set a folder can produce, chosen so no bullet here is
/// vacuous: three drags, a hide that renumbers the name, a JPEG gone, a foreign photo
/// put in by hand, and one photo whose packet lies about its bytes while its name goes
/// on matching its row — the one claim a filename cannot make, and so the one finding
/// the cheap pass cannot see at all.
#[test]
fn one_reader_reports_the_same_drift_at_both_costs() {
  let lib = Library::new();
  lib.run(OFF, None).unwrap();

  // One photo whose packet claims bytes that are not its own: the one claim a name can
  // never make, and the only finding here the cheap pass cannot see at all, because
  // its file goes on standing under exactly the name its row claims. Rewritten first,
  // since the drag below is what moves it out from under the path the row names.
  let lied = PathBuf::from(
    lib.sc.row("receipt.jpg").out_path.expect("a JPEG"),
  );
  let (rewritten, _) =
    provenance::restamp(&std::fs::read(&lied).unwrap(), |p| {
      p.sha256 = Some("0".repeat(64))
    })
    .unwrap();
  std::fs::write(&lied, &rewritten).unwrap();

  lib.move_file("wobbly.jpg", Folder::Final);
  lib.move_file("receipt.jpg", Folder::Final);
  lib.move_file("portrait.jpg", Folder::Exclude);
  lib.hide("sunset.jpg", Folder::Exclude);
  std::fs::remove_file(
    lib.sc.row("blur.jpg").out_path.expect("a JPEG"),
  )
  .unwrap();
  // Somebody else's photo, under a name of ours: a file the folders hold and no row
  // stands behind, with nothing inside it saying otherwise. The one drift here a
  // cheap pass has to open a packet for — which is why it sees it too.
  make_jpeg(
    &lib
      .cfg
      .paths
      .final_dir
      .as_ref()
      .unwrap()
      .join("somebody-elses.jpg"),
    3,
  );

  let reported = lib.report();
  let run = lib.run(OFF, None).unwrap();

  // The report is not empty, and it saw the packet-side shapes: without this the
  // comparison below could pass on two empty lists.
  let packet_only = |finding: &Finding| {
    matches!(
      finding,
      Finding::Disagrees { .. }
        | Finding::Unstamped { .. }
        | Finding::Unreadable { .. }
    )
  };
  assert!(
    reported.findings.iter().any(packet_only),
    "the full read saw the lying packet and the foreign JPEG: {:?}",
    reported.findings
  );

  // The two lists, minus what only a packet can show, are the same list.
  let lines = |findings: &[Finding]| -> Vec<String> {
    findings
      .iter()
      .filter(|f| !packet_only(f))
      .map(Finding::line)
      .collect()
  };
  assert_eq!(
    lines(&run.folders.findings),
    lines(&reported.findings),
    "the run and the report disagree about what the drift is"
  );
  assert!(
    !lines(&reported.findings).is_empty(),
    "and there was drift for them to agree about"
  );

  // The far side of the same claim: after the run applied what it found, the only
  // thing left to report is what no run can reach.
  let after = lib.report();
  assert!(
    after.findings.iter().all(packet_only),
    "every folder finding is gone: {:?}",
    after.findings
  );
  assert_eq!(
    after.findings.len(),
    2,
    "the packet that lies about its bytes, and the photo that is not ours — neither \
     is a thing a run may guess at: {:?}",
    after.findings
  );

  // The hide stuck, which is the `photo-frame` promise and the case where the name no
  // longer identifies the photo: had the cheap pass read only names, that file would
  // have been an orphan and the keeper would have been re-written into `final/`
  // beside it — a veto undone by a run that never said it decided anything.
  let vetoed = lib.sc.row("sunset.jpg");
  assert_eq!(vetoed.status, Status::Excluded);
  assert_eq!(
    lib.sc.landed_in("sunset.jpg"),
    "exclude",
    "in the folder the person dragged it to, which its name no longer mentions"
  );
  let kept = base(&vetoed.out_path.expect("a JPEG"));
  assert!(
    kept.ends_with(" (1).jpg"),
    "and under the numbered name a file manager makes on a collision: {kept}"
  );
  assert_eq!(
    vetoed.decision.as_deref(),
    Some("keep"),
    "with the model's own word still on the row: a folder says where a photo is, \
     never who decided"
  );
  assert_eq!(
    run.wrote, 1,
    "the one JPEG that was owed, re-rendered out of its row"
  );
  assert_eq!(
    lib.sc.asked(),
    7,
    "and only the refused photo reached the model, retried because a failed \
     target is a missing one: three drags, a hide, a hole, a foreign file and a \
     lying packet, all answered out of the rows and the packets"
  );
}
