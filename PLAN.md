# photo-collect — plan: the files are the record

Six steps on top of shipped v1 (`docs/plan-v1.md`) and shipped v2 (`docs/plan-v2.md`, where the deferred faces step still lives). The goal is to make `final/`, `review/` and `exclude/` self-describing, so the manifest becomes a cache that can be rebuilt rather than the only record of what the tool did.

Load-bearing ordering: step 2 lands with step 1, because the identity form is baked into every file and rewriting a library to change it is precisely the work this plan exists to avoid. The rest are separable. `ingest` has not been run against a real library yet, so provenance is present from file one and no stamp pass is needed — which also means the output format is still free to change while changing it is cheap.

**The rule this plan inherits from v2: provenance never decides anything.** A JPEG's folder and the decision model own placement. What is written inside the file is where it came from and what was learned about it; nothing downstream reads an embedded field to route a photo.

**The test that makes the claim real is `photo-collect rebuild`.** If deleting the manifest and re-deriving it produces the same library, the files are the truth and the database is a cache. Where it does not, the gap is a bug — and step 4 is where the gap shows up.

## Step 1 — the EXIF writer

- **No new dependency.** `JpegEncoder` in `image` 0.25.10 overrides `set_exif_metadata` (`codecs/jpeg/encoder.rs:757`), and `write_exif` (`:514`) prepends `Exif\0\0` and writes the APP1 after SOI and the JFIF APP0. `encode_jpeg` (`pipeline.rs:1193`) gains three lines. Reading reuses `kamadak-exif`, already in `Cargo.toml`, so the round trip closes inside the crates we already carry. `little_exif` does all of this and is not needed.
- **Cap the payload ourselves.** `write_segment` (`:284`) writes `data.len() as u16 + 2`, so past 65533 bytes the length silently wraps and the file is a corrupt JPEG. Our ceiling is 32 KiB — half the real one, with room for fields not requested yet — and exceeding it is an error naming the field, never a truncation.
- **The block is hand-built and small.** A big-endian TIFF header, IFD0 sorted ascending, an ExifIFD pointer at `0x8769`, ASCII and LONG values only, offsets relative to the start of the TIFF block — which is what makes the block independent of where the APP1 ends up. Around eighty lines plus tests. Everything in it is a string or an integer; there is no second data model here.
- **Standard tags where a standard tag exists.** `Software` = `photo-collect <version>`, `DateTimeOriginal` and `DateTimeDigitized` from `taken_at`, `ImageDescription` = `alt` when there is one. The `DateTimeOriginal` half is a fix on its own: today's output carries no capture time at all, because the encoder starts from raw pixels, so a keeper emailed out of `final/` shows the date it was copied to every viewer that does not read filenames.
- **One custom blob for the rest, in `UserComment`.** ExifIFD `0x9286`, an eight-byte charset prefix (`ASCII\0\0\0`, or `UNICODE\0` when a path needs it), then a line-oriented `key=value` payload — one pair per line, the value being everything after the first `=`. Paths contain spaces and `=`, which is why this is not whitespace-separated. A newline cannot appear in a value, so a source path containing one is skipped and reported by the same rule `walk::WalkResult::non_utf8` already applies, rather than quietly corrupting the payload of a file we already wrote.
- **Fields**: `pc=1` (payload version), `fmt=`, `size=`, `mtime=`, `sha=` (source sha256), `phash=` (all sixteen hex digits, not the eight in the filename), `taken=`, `ans=` (v2's answers JSON), `alt=`, `dup=` (step 3), and the source identity from step 2. An absent optional field is an absent line, not an empty one: `alt=` with nothing after it would read as "described it, had nothing to say".
- **Tests**: encode → `kamadak-exif` → parse → struct equality; a payload over the ceiling is refused; a JPEG with no EXIF reads back as `None` rather than an error; a non-ASCII path round-trips; and the one that protects a claim made elsewhere in this plan — the phash of the encoded JPEG is identical with and without the APP1, because provenance must not perturb the pixels a duplicate is matched on.
- **README.** The opening paragraph calls the output "oriented, EXIF stripped". That becomes "oriented, with the source's metadata replaced by provenance". The claim that nothing about the camera survives stays, and stays loud: the encoder starts from raw pixels, so no makernote, camera serial, lens data or GPS reaches an output. Step 2 is the only personal information this plan adds.

## Step 2 — what a source is called inside a file

The one decision that cannot be revised without rewriting files, so it is settled before anything is written.

- **`sha=` is always on.** It is the field that makes the others unnecessary for correctness: it survives a rename, a moved parent directory, and a copy that lost its timestamps, and checking it costs one read with no decode. Everything else in the payload is a speed-up over it.
- **`[output] identity = "name"` is the default**, with `plain` and `none` either side.
  - `plain` — `src=<canonical path>`. Debuggable, and as private as a file that never leaves the shelf.
  - `name` — `name=<basename>` plus `dir=<digest of the parent>`. Keeps the human handle, so `exiftool` still shows `DSC_0412.CR3`, and keeps exact-match identity, while the tree that actually carries the personal information — `/photos/example-event/…` — becomes a digest.
  - `none` — neither. Identity is content only; a rebuilt library still knows a photo is already in it, and simply cannot name the original.
- **Salted, not bare.** A bare path digest is reversible by dictionary attack, and photo paths are close to the worst input for that: whoever holds one keeper needs your username plus ordinary words — `Pictures`, `Dropbox`, `2024` — to confirm a candidate, and the year is already in the filename. Salted, reversing one requires having your database, which is the trade worth making. `sha256(salt ‖ canonical parent dir)`, first sixteen hex digits.
- **The salt lives in a new `meta(key, value)` table**, generated on first open of the manifest and printed by `stats` so there is one place to back it up from, and `init` never has to know about it. Losing it costs a read pass rather than a library: every source looks new, every sha matches, and the cascade in step 6 writes the new digest back into the file. The same table holds the payload version, which is where a later step looks to decide whether these files predate a format change.
- **Canonical spelling, always.** macOS rewrites `/var` and `/home`, and `roots()` already canonicalizes; the payload must carry the same string the walk produced or every comparison mismatches on every run.

## Step 3 — the keeper names every source folded into it

Duplicates have no file today, so "read the files" would leak ten to thirty percent of a library back into every run. The keeper carries the cluster instead, and a duplicate needs no record of its own.

- **`dup=` lines** list the other sources folded into this photo: sorted, each one a `sha` plus the identity fields for the configured mode, with `d=<hamming>` on a near-duplicate. Only sources that produced no file of their own — with `dedup.near = "keep"` the near-duplicate has its own JPEG, and naming it on two files creates two claims about who owns it.
- **A post-pass, not a worker.** A worker today creates its own new file and never touches another's; appending to a keeper would be a concurrent read-modify-write on a file another worker may be writing. `Record::near_of` already points at the keeper, so the cluster is assembled from the manifest and written single-threaded at the end of the run, beside `settle_occasions` and `describe_keepers`. A forty-frame burst then rewrites its keeper once per run rather than thirty-nine times.
- **Compare bytes before writing.** Build the payload, compare it with the APP1 already in the file, skip the write when they are equal. A run that learned nothing touches nothing, which is what makes this pass safe to run every single time.
- **Capped at sixteen entries plus `+N more`, and the truncation degrades instead of breaking.** An unlisted source looks new, gets read, and is caught as a duplicate by the phash — no encode, no model call, no file. That is the difference between a cache and a record: the cluster list is a cache of identity, and the perceptual hash is the backstop underneath it.
- **It rides through a re-created keeper.** Delete a keeper by hand and `needs_processing` re-encodes it from its source row, with the cluster assembled from `near_of` at that moment, so the list is rebuilt rather than lost. Delete the manifest as well and the sources re-meet each other at the next ingest and cluster again.

## Step 4 — reading it back

- **Head-only.** The APP1 sits inside the first sixty-odd bytes (SOI, a twenty-byte JFIF APP0, then ours), so reading provenance is one 64 KiB read per file and a marker walk: no pixel decode, no `image` call. Thirty thousand files is roughly 120 MB of reads — seconds on an SSD or NAS, a minute or two on a spinning USB drive, parallel across the existing worker pool. The in-memory result is tens of thousands of small structs, single-digit megabytes. `HashIndex` is already that shape and already brute-forced once per photo, so memory is not what this plan is trading away.
- **`check` gets teeth.** `audit()` compares rows against *filenames* — moves, missing outputs, orphans. With provenance in the file it compares a row against what the file says it came from: same sha, same phash, same source. A JPEG swapped for a different photo out under `final/` is invisible to `check` today, as long as the name still looks right.
- **`photo-collect rebuild [--from DIR]`** reads the three folders and step 5's exports, writes a fresh manifest, and prints what it found: `rebuild: 33480 keepers · 412 excluded · 1993 duplicate paths · 0 unreadable`. It renames an existing database aside rather than deleting it, and refuses a folder holding no provenance instead of writing an empty library — a rebuild that succeeds against files predating this plan and reports a healthy empty library is the one outcome worse than a crash.
- **A directory digest resolves back to a real path without reading a single file**, when the sources are mounted: hash `salt ‖ parent` for every directory the walk saw and match those against the digests in the files. Rebuild then knows `dir=9f2c…` is `/photos/example-event` because it was standing in it. With nothing mounted, the row is rebuilt carrying the digest and the cascade fills in the path on the next run that has a mount.
- **What a rebuild cannot recover** — and this is a short list, which is the point: exclusions whose JPEG was emptied and photos that errored (step 5), occasion names (step 5), `confirmed_at`, and the answers for a keeper whose file is gone.

## Step 5 — the residue, in generated files beside the photos

The only decisions with no file are exclusions and errors. Duplicates self-heal through step 3, and an `unsupported` file costs nothing to re-encounter.

- **`photo-collect export` writes `decisions.tsv`** next to the output folders: status, sha, phash, source identity, reason, timestamp — one line per excluded or errored photo, which is the whole set.
- **Generated, not maintained.** Rewritten atomically from the manifest (`.part` + rename, the `write_output` pattern) at the end of every run, so there is no merging, no ordering, and no second thing that can drift out of step with the first. `rebuild` reads it back. A file nobody can edit by hand is worth more than one they can.
- **Why beside the photos**: it is the one piece of state that has to be backed up with the library, it is a few thousand lines of tab-separated text, and `grep exclude decisions.tsv` answering a question the tool never got around to is the point of the exercise.
- **Occasion names go in the same place, and deliberately not into the JPEGs.** One label per session of three hundred photos means a rename is three hundred file writes, and a sweep that dies halfway leaves a library disagreeing with itself with no way to tell which copy is right — the failure `manifest.rs:200` already names about a column, with three hundred times the fan-out and worse ergonomics. `occasion_id` itself needs no storage anywhere: it is derived from a `taken_at` that now lives in the filename, the manifest, and `DateTimeOriginal`.
- **`exclude/` can still be emptied.** With `decisions.tsv` beside it, an exclusion outlives its file the way the README promises and `mark_gone` already assumes. Without it, emptying that folder means re-decoding, re-encoding and re-paying the model for photos you already said no to, and re-creating files that were deleted on purpose. That is why this step is not garnish on step 4.

## Step 6 — the cascade: the files answer what the manifest answers

What makes this rsync-shaped is not reading the files every run. It is not having to, and knowing exactly when to.

1. `(path, size, mtime)` matches the row → skip. Zero bytes read, exactly today's cost.
2. Row missing or mismatched → sha the source. If that sha is in the embedded set, or on a `dup=` line, it is the same photo with a nudged timestamp, a renamed parent, or a restored copy that lost its mtime: update the row, rewrite the file's identity fields if the mode asks for it, stop. One read, no decode, no encode, no model call.
3. Nothing matched → process it for real.

- **The mtime is demoted, as it should be.** It is a cache key and one input to v2's derived timezone offset, never an identity. Step 2 is what makes that cheap enough to afford: without it, a restore that does not preserve timestamps makes the whole library look changed and re-pays the model for all of it.
- **`ingest --from-files`** builds the index from the output folders instead of the manifest, and runs. It is the flag for a manifest you have stopped trusting, and the shape `rebuild` takes when you want an answer rather than a new database. More usefully, it is how the two are kept honest in CI: the same run against both, asserting they pick the same work.
- **Tests worth having**: touch a source's mtime, assert no re-encode and no decision request; move a source's parent directory, assert the same plus one identity rewrite and no second JPEG; run the cluster pass twice, assert the keeper is written once; rebuild into a temp database and assert `stats` comes out identical.

## Decisions taken

- **The files are the record and the manifest is a cache**, with `rebuild` as the test of that claim rather than a rhetorical one. Whatever cannot be rebuilt is enumerated in step 4 and exported in step 5, so the gap is a list rather than a surprise.
- **No new dependency.** `image` writes the EXIF, `kamadak-exif` reads it, and the TIFF block is ours and small.
- **Our own payload ceiling**, because `write_segment` truncates the segment length silently past 65533 bytes and would write a corrupt JPEG on our behalf.
- **Standard tags where they exist, one custom blob where they do not.** The custom part is `UserComment`, and it is line-oriented because paths contain spaces.
- **XMP stays a later step.** `dc:description` is what accessibility tooling reads, and `dc:subject` is what a DAM and Spotlight would index — categories as keywords being the file-level form of `decide::tally` — but it is a second APP1 packet to manage and nothing in this plan needs it. `ImageDescription` covers a human opening the file.
- **`sha256` is always embedded; the path is a choice**, defaulting to basename plus salted directory digest. Unsalted path hashes are reversible by dictionary attack, and photo paths are the case where the hash hides nothing.
- **The salt lives in the manifest's `meta` table**, created once, printed by `stats`, and losing it costs a read pass rather than a library.
- **Cluster paths are a capped cache of identity** with the perceptual hash underneath, which is why truncating at sixteen is a degradation and not a hole.
- **Only three things ever rewrite a JPEG**: `--re-ask`, `--re-describe`, and a changed cluster. Everything else is write-once, and the byte-compare in step 3 stops even those three from rewriting files that did not change. That short list is the reason "put it in the file" is affordable here at all.
- **Occasion names stay out of the files**, for the reason already written in `manifest.rs` about a column.
- **`decisions.tsv` is generated from the database at the end of every run**, never maintained. It is a rendering, so it cannot disagree.
- **Faces, deferred from v2, obeys the same rule when it lands**: boxes go into the file as `faces=`, because they are per-photo, immutable, and derived from pixels the JPEG already holds — and `--re-face` will work from `out_path` with no source mounted, which was v2's reason for deferring that step without taking on debt.

## What this does not buy

- **The database stays.** `grep`, `stats` and `occasions` want an index, and rebuilding one from thirty thousand small reads on every run would be slower than the thing it replaced. What changes is that the index is now disposable.
- **Memory was never the constraint.** Seventy-five thousand source paths is about 10 MB, and the derived index is single-digit megabytes. The cost in the old scheme was the decode, and that is what this plan attacks.
- **The library is still not a record of everything.** An exclusion whose JPEG and whose `decisions.tsv` line are both gone is a decision nobody made any more, and the next run re-derives it from the model. The README should say so plainly rather than let `rebuild` imply a completeness it does not have.
