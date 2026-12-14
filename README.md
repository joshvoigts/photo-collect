# photo-collect

Turns a sprawling photo library into one flat folder of curated JPEGs.

It reads your originals — never copying or modifying them — converts each new photo to a 2048px oriented JPEG, drops exact and near duplicates, and asks a small local model sixteen yes/no questions about what's in the picture. Keepers land in `final/`, and everything else — what the model would throw out, what the size floor threw out, what a person vetoed — lands in `exclude/`. A photo a run couldn't decide gets no file at all and is asked again next time.

```
final/    keepers — one flat folder, named for when the photo was taken
exclude/  out of the library, every one of them with a JPEG
```

Correcting the tool is a drag and a drop: the folder a JPEG ends up in is the answer. No SQL to fix a wrong call, and nothing to re-enter.

There is no queue. A photo whose answers clear no bar is excluded rather than parked, because a folder someone has to work through is a decision that never gets made — and an exclusion is cheap to undo: its JPEG is in `exclude/`, and dragging it into `final/` is the whole appeal.

Runs on macOS and Linux, one binary, no runtime system dependencies (SQLite is compiled in). Deciding needs a [llama-server](https://github.com/ggml-org/llama.cpp) running [d1-2B](https://huggingface.co/LiquidAI/d1-2B) somewhere on your network. Captions need a second, vision-language model on the same server.

## Quick start

```sh
cargo build --release
photo-collect init                                        # writes $XDG_CONFIG_HOME/photo-collect/config.toml
$EDITOR ~/.config/photo-collect/config.toml               # set [paths] and [model].url
photo-collect ingest --dry-run                            # what would be processed
photo-collect ingest                                      # convert, dedupe, decide, place
```

Then, whenever you feel like it: open `exclude/` in a file manager, move the ones you disagree with into `final/`, and run `ingest` again. It reads your moves before it does anything else, and asks nobody about them.

## Triage: the folders are the interface

Move a JPEG and the folder it ends up in is the answer. `ingest` reconciles the folders at the start of the next run and updates the manifest.

| file ends up in | meaning | manifest |
|---|---|---|
| `final/` | accepted | `status=placed`, `decision=keep` |
| `exclude/` | out of the library | `status=excluded`, `decision` unchanged |

There are two folders, and you can write to either. A model exclusion goes to `exclude/`, and so does a photo you drag there; `decision` is what tells them apart — `exclude` means the model said no, anything else means you did.

A failure gets no folder, and that is deliberate: "the model did not answer" is not an answer about the photo, so there is nothing to file. The source is untouched, the reason is on the row, `stats` lists the failures with it, and the next run asks again.

- The model's probabilities are left untouched by your moves. A `decision` that disagrees with the answers behind it is how you see where you overruled it, and how `--re-ask` knows to warn you before overwriting it.
- Both gestures work, and neither costs a model call. `exclude → final` is a rescue and `final → exclude` is a veto; the row keeps the probabilities either way, so the disagreement stays visible in the file that travels with the photo.
- **One rule about deleted files: a target that is not there is made.** Both folders are the record, so a missing JPEG in either is a hole in the record rather than a tidied-up one, and the next run encodes it again — from the row, without asking the model. Space is reclaimed by deleting the *original*, which this tool never touches.
- One exclusion the tool makes without asking anyone: a photo whose long side is under `[output].min_long_side` (default 640, judged on the original before any resize; `0` turns the rule off) is a thumbnail, not a photograph. It goes to `exclude/` with `too small: 600x800` as its reason. Drag it into `final/` and the next run leaves it a keeper.

## Commands

| command | what it does |
|---|---|
| `init` | write a starter config file |
| `ingest` | the whole pipeline: reconcile your hand moves, convert, dedupe, decide, place, regroup occasions |
| `stats` | manifest counts — statuses, decisions, categories, sizes, what's excluded |
| `check` | audit: manifest vs files, and each JPEG vs its own provenance. Read-only |
| `rebuild` | write a fresh manifest out of the JPEGs and the two records beside them |
| `export` | rewrite `decisions.tsv` and `occasions.tsv` (every run does this anyway) |
| `occasions` | list the sessions the capture times spell; `--name`, `--suggest` |
| `grep WORDS…` | find keepers by the words in their captions |

`ingest` flags:

| flag | effect |
|---|---|
| `--dry-run` | report what would be processed, touch nothing |
| `--retry-errors` | re-attempt files that errored on a previous run |
| `--re-ask` | ask the model again about photos it already decided, and overwrite what it said. This is how a new question set or a retuned threshold reaches a library ingested under the old one |
| `--describe` | write alt text for keepers afterwards, with the `[describe]` model. `--re-describe` includes ones already described |
| `--from-files` | build the dedup index by reading the output folders instead of the manifest — the flag for a manifest you have stopped trusting |
| `--workers N` | worker threads (default: one per CPU) |
| `--source`, `--final`, `--exclude`, `--server`, `--model`, `--identity` | override the matching config value for this run |

Two things about `--re-ask`: it deliberately does not touch exclusions or duplicates, because re-asking is about the *questions* and a photo that is out was not put there by the model alone; and it overwrites a photo you rescued by hand, so it counts those first and warns you — `warning: 43 of the photos queued hold a decision that disagrees with the answers behind it`.

`ingest` needs a model to decide with: `[model].url`, or `--server`. There is no flag that converts a library without one, because there is no folder left to put the undecided results in honestly. `--dry-run` is the run that asks for nothing and so needs nothing.

The manifest lives at `$XDG_STATE_HOME/photo-collect/db.sqlite3`. It keys each source by `(path, size, mtime)`, so a re-run only processes what is new or changed, and a killed run resumes where it stopped — a `.part` file left behind by the kill is cleared by the next run. A source tree that has been renamed, remounted, or restored from backup follows its rows instead of being re-ingested ([the cascade](docs/design.md#why-re-running-is-cheap-the-cache-key-and-the-cascade)).

A run prints one summary line, in the order it earns the numbers:

```
scanned 34104 · queued 604 · placed 590 (keep 512 · exclude 78) · dup_exact 8 · dup_near 6 · small 0 · unsupported 0 · errors 0 · gone 0
cascade: 41 renamed · 306 re-keyed
```

An idle run ends `nothing to do · 3140 rows this build cannot read` when a stripped binary is sitting on formats it can't decode — it never says nothing is left to do when the build is what's short.

`stats` reads the same library back out:

```
status:   placed=33480  dup_exact=1204  dup_near=611  excluded=9021  error=3
decision: keep=33480  exclude=9021
categories: portrait=8123  occasion=951  nature=4402
excluded: blur sensitive document screenshot
near-duplicate flagged: 611
placed: 8211.4 MiB of JPEGs, from 41022.9 MiB of originals
failures: 3
  /mnt/share/Photos/2024/DSC_0417.CR3: the model refused this photo
  /mnt/share/Photos/2024/DSC_0418.CR3: read timed out after 30s
  /mnt/share/Photos/2023/IMG_2201.jpg: reply held no probabilities at all
identity: name (what the next run writes; files already stamped keep their own form)
library: payload 1 · path salt hidden (stats --show-salt) — neither is ever regenerated…
```

Nothing lists photos waiting on you, because nothing is: the pile you would work through is `exclude/`, and every file in it carries the probabilities that put it there. A failure is the one thing with no file to look at, so `stats` prints it with the reason the row recorded — and the original is always one `open` away. (The exception is a `--re-ask` that could not reach the model: the photo keeps the JPEG an earlier run placed, so `check` reports it as `unfiled` — the file says keeper, the row says unfinished — and `ingest --retry-errors` is what squares them.)

## Auditing

`photo-collect check` compares the folders and the manifest without changing anything, and exits non-zero if they disagree, so it works from a script. `ingest` applies the same reconciliation itself and prints `folders: accept 4 · exclude 11` when it does.

`check` also reads the first 64 KiB of every output — no pixel decode — and asks each JPEG whether the provenance inside it agrees with the row pointing at it. A filename can carry a hash, but only the packet says where the file came from:

| finding | what it means |
|---|---|
| `swapped` | the file's `sha=`, `phash=` or source identity disagrees with the row pointing at it |
| `unstamped` | the file holds no packet, so nothing in it vouches for it |
| `unreadable` | it could not tell, and says why |

"No packet" is evidence about a photo; "I could not read it" is evidence about the read — a share that timed out is not a folder of unprovenanced files. A disagreement is settled by your hand, or by `ingest --re-ask`, which re-encodes from the source and writes a fresh packet. The audit never fixes anything.

## Configure

`photo-collect init` writes `$XDG_CONFIG_HOME/photo-collect/config.toml` with every key commented out and every default spelled out; `--config` points at a different file.

```toml
[paths]
sources = ["/mnt/share/path/to/photos"]   # originals, scanned recursively
final   = "/mnt/usb/photos/final"         # keepers, one flat folder
exclude = "/mnt/usb/photos/exclude"       # out of the library; every exclusion keeps a JPEG here

[model]
url  = "http://192.0.2.50:8080"         # llama-server base URL; a trailing /v1 is tolerated.
                                          # ingest needs it: a run that cannot ask cannot decide
name = "d1-2B"
exclude_categories = ["blur", "sensitive", "document", "screenshot"]
review_lo = 0.35                          # at or above this, an excluded answer takes the photo out
review_hi = 0.65                          # past this the model was not unsure; the number says which
                                          # questions carried an exclusion
category_min = 0.5                        # the floor at which an answer counts as a category

[dedup]
near = "skip"                             # "skip" keeps the first of a burst; "keep" places all
near_threshold = 6                        # Hamming distance of 64

[output]
long_side = 2048
quality = 92
min_long_side = 640                       # under this, exclude it as a thumbnail; 0 disables
identity = "name"                         # what a JPEG says about where it came from

[occasions]
gap_hours = 4                             # the longest gap that is still the same occasion
min_photos = 5                            # a shorter run gets no session

[workers]
# count = 8                               # omitted or 0 = one per CPU

# [describe]                              # a SECOND model: a vision-language model that can write
# url = "http://192.0.2.50:8080"        # deliberately not defaulted from [model].url
# name = "lfm-vl"
# workers = 4                             # match this to llama-server's --parallel
```

Notes worth reading once:

- `sources` takes as many roots as you have drives, shares, or import folders, and they are **one library**: dedup is global. A root nested inside another is walked once. A root that could not be scanned — unmounted, asleep, or mounted-but-empty — is skipped with a warning and its rows are left alone, so the drives that *are* there still get ingested and nothing is recorded as deleted.
- `exclude_categories = []` excludes nothing by content; only the size floor still applies. A typo there fails at startup, naming the known questions.
- Taking a category *off* `exclude_categories` changes what happens to the next receipt, not the four hundred already in `exclude/`. The way to get those back is to drag them into `final/`.

## The model servers

The decision model answers sixteen `noul` questions per photo and generates no tokens, which is what makes a 30,000-photo library cheap. Point `llama-server` at it and set `[model].url`:

```sh
llama-server -hf LiquidAI/d1-2B-GGUF:Q8_0 -b 8192 -ub 8192 --port 8080
```

The questions, which are also the library's categories. Fourteen describe what a photo is **of**:

`portrait` `child` `selfie` `pet` `food` `nature` `urban` `architecture` `vehicle` `occasion` `sports` `art` `screenshot` `document`

Two judge the photo itself, and are stored as probabilities and never listed as categories: `blur` `sensitive`.

Every one is answerable from the frame alone, by someone who has never met the photographer — which is why there is no `travel` question, and why `occasion` asks whether a celebration is *visible* rather than whether the photo was taken at one.

Calibrate before trusting the defaults: the model ships calibrated in general, not for your library, and `review_lo` is where a bad number bites — set it too low and keepers start landing in `exclude/`. Run a few hundred labeled photos through and read what came back: `exiftool -UserComment` prints one photo's probabilities out of its own file, and `decisions.tsv` names the question behind every exclusion.

Two server-side details are worth confirming before a long run, because if either is wrong it fails *every* photo rather than a few: `/v1/systemone` reads label probabilities, so llama-server may need `--logprobs-mode raw_logprobs`; and every request sends `"state": null` with the image as the whole state, which some checkpoints reject. The cheap test is an `ingest` over a handful of photos — a server that has this wrong fails all of them, and the summary line says so in seconds.

Captions need a generative model, which d1-2B is not:

```sh
llama-server -hf LiquidAI/LFM2.5-VL-1.6B-GGUF:Q4_0 -c 4096 --port 8080 --jinja
```

`[describe].url` is a separate key rather than a default from `[model].url`, because pointing it at the deciding model would fail every photo in a way that looks like a broken server. If you do get that pairing wrong, the caption pass notices — it stops after eight failures with nothing succeeded, rather than spending the afternoon failing thirty thousand times.

Why sixteen independent questions rather than one multiple choice, and why exclusion is a configured list rather than a keeper score: [docs/design.md](docs/design.md#the-decision-model).

## What gets written

**Filenames** are `20240714-143022_a1b2c3d4.jpg` — EXIF capture time (file mtime as fallback), plus the first 32 bits of the perceptual hash. Names sort chronologically and the suffix is a visible dedup handle. A taken name becomes `-2`, `-3` rather than overwriting.

**Every output JPEG carries an EXIF packet** describing the photo it came from, so a keeper is readable by something that has never heard of this tool:

| tag | what |
|---|---|
| `DateTimeOriginal`, `DateTimeDigitized` | the capture time the filename is spelled from |
| `ImageDescription` | the caption, once `--describe` has written one |
| `Software` | `photo-collect` and the version that wrote the file |
| `UserComment` | a line-oriented `key=value` packet: `pc=1`, `fmt=`, `size=`, `mtime=`, `sha=`, `phash=`, `taken=`, the source identity, `ans=` (the model's probabilities as JSON), and one `dup=` line per source folded in by dedup |

`exiftool -UserComment final/20240714-143022_a1b2c3d4.jpg` prints it. Three things follow from the packet being written rather than copied:

- **The models are never sent any of it.** The bytes POSTed for a decision are the JPEG with no EXIF segment in them at all, so `[model].url` can name a machine that is not yours.
- **Nothing about the camera survives.** No makernote, serial, lens data or GPS reaches an output. What is embedded is what this tool measured.
- **The source's metadata is replaced, not merged.** The packet is spliced into the finished JPEG, so stamping touches no pixels and a stamped photo hashes exactly as the unstamped one did.

**`[output].identity` controls what a file says about where it came from.**

| | in the JPEG |
|---|---|
| `name` *(default)* | `name=DSC_0412.CR3` and `dir=9f2c8ab13c4d5e6f` — a salted digest of the parent folder |
| `plain` | `src=/photos/source-c/DSC_0412.CR3` |
| `none` | nothing; `sha=` is the only handle |

A library assembled from four people's drives puts four names and their folder habits into every path, and none of that is yours to publish in a JPEG that leaves the house. The salt is what stops a `dir=` being reversed by someone holding one keeper — which is why `stats` hides it, and why `stats --show-salt` exists so you have one place to back it up from. Losing the salt costs one read pass over the sources, not a library.

A file keeps whichever form it was written in until it is rewritten for a reason that already existed, so changing this key moves the library forward lazily. ([More](docs/design.md#why-name-is-the-default-identity))

**The manifest is a cache, not the only record.** Everything it knows about a photo lives either inside that photo's file or in the two records beside the folders, and `photo-collect rebuild` is the proof: it writes a fresh database out of the output folders, `decisions.tsv` and `occasions.tsv` alone, and prints what it could not recover.

```sh
photo-collect rebuild                    # over the configured folders
photo-collect rebuild --from /mnt/backup # out of a copy, nothing configured
```

It inherits the library's salt rather than minting one, and refuses without `--salt` when there is nothing to inherit from. The database it replaces is kept beside the new one under a timestamped name. [What does and doesn't come back](docs/design.md#what-does-not-come-back).

## The records beside the photos

Exclusions, failures, and the names you gave your sessions have no keeper to carry them, so they are written out as two tab-separated files in the parent of `exclude/`, at the end of every run:

```
exclude/../decisions.tsv   one line per excluded or errored photo
exclude/../occasions.tsv   one line per session anyone has named or guessed
```

```
status    sha256  phash             identity                                       reason                recorded
excluded  3f9a…   deadbeefdeadbeef  dir=9f2c8ab13c4d5e6f;name=IMG_4471.HEIC        too small: 600x800    2024-07-14T14:30:22Z
excluded  81be…   1122334455667788  dir=9f2c8ab13c4d5e6f;name=DSC_0412.CR3         exclude(blur)         2024-07-16T09:12:44Z
excluded  c404…   9a8b7c6d5e4f3a2b  dir=22aa11bb33cc44dd;name=IMG_2011.HEIC        keep by hand          2024-08-02T20:05:10Z
error                               dir=22aa11bb33cc44dd;name=notes.pdf            unsupported image data 2024-08-02T20:05:11Z
```

`reason` says *who* acted: `exclude(blur)` is the model, `keep by hand` is you, `too small: 600x800` is the size floor, and a failure prints its own error text rather than a decision from an earlier attempt that did decide. The hashes are written in full (64 and 16 digits) and are empty only on a failure that never got as far as decoding. Lines starting with `#` are comments. Both files follow `[output].identity`, same as a JPEG does.

They are generated, never maintained — one query and one write per run, and neither is rewritten unless its bytes changed. `photo-collect export` does it on demand. Back these two files up with the library: they are the only piece of state that has to be. What they cannot do is remember a decision nobody recorded.

## Occasions

An **occasion** is a run of placed photos whose capture times have no gap longer than `[occasions].gap_hours` (default 4) and number at least `min_photos` (default 5). Everything else is an ordinary Tuesday. The grouping is recomputed from capture times at the end of every `ingest`, in milliseconds, and it decides nothing: no photo changes folder or category because of the session it landed in.

```sh
photo-collect occasions                            # the newest 30 sessions
photo-collect occasions --since 2024-06-15 --limit 200
photo-collect occasions --refresh                  # recompute, then list
photo-collect occasions --session 20240615-180000  # one afternoon, in full
```

```
20240615-180000    312 photos  18:00→21:10   Sample wedding              portrait,occasion,food  20240615-180000_a1b2c3d4.jpg .. 20240615-211012_9f8e7d6c.jpg
20240609-120233     18 photos  12:02→13:05   ? picnic, dog, park         nature,pet              20240609-120233_5c3d2e1f.jpg .. 20240609-130510_77aa00bb.jpg

412 sessions · 30112 of 33480 placed photos grouped · gap 4h · min 5 photos · 3 named, 12 suggested and unconfirmed
```

Naming a session is the one thing in this tool only a human does:

```sh
photo-collect occasions --session 20240615-180000 --name "Sample wedding"
photo-collect occasions --suggest                    # a guess for every session on the page
```

A leading `?` means nobody agreed to that label. `--suggest` asks the description model once per session — from its categories and captions, no images — fills `suggested`, and skips anything already named or guessed, so a 400-session sweep can be interrupted and finished later. `--name` and `--suggest` together is refused: the model would name the afternoon and you'd approve it sight unseen. `--suggest` covers the page you were shown, so a whole-library sweep wants `--limit 10000`.

Why sessions are derived rather than asked, and how the tool resolves EXIF-vs-mtime timezones without a timezone database or a config key: [docs/design.md](docs/design.md#occasions).

## Captions and search

Sixteen yes/no questions cannot say anything that isn't one of those sixteen, so alt text is a second model on the same server:

```sh
photo-collect ingest --describe          # every keeper never described
photo-collect ingest --re-describe       # every keeper again, for a changed prompt
photo-collect ingest --dry-run --describe  # how big that job is, generating nothing
```

The purpose is accessibility first: alt text for a screen reader, and a sentence that survives a photo being emailed somewhere its filename can't follow. The pass is opt-in because it generates tokens, it runs over keepers only, and it runs last — captioning the pile about to be excluded is pure waste. `photos.alt` is its own resume marker, and a backfill works oldest-first so an interrupted sweep covers your history rather than last weekend. The prompt refuses to guess at names, brands, or relationships. Read a dozen captions of your own photos before trusting it: an invented detail gets read aloud to someone who cannot see the photo.

```sh
photo-collect grep sandcastle dusk
photo-collect grep "harbour bridge" --limit 200
```

It is called `grep` rather than `search` on purpose: it matches the words the captioner happened to choose, every term has to appear, and `%` is a character rather than a wildcard. It cannot find a sandcastle captioned "a child digging in the sand".

## Dedup

- **Exact duplicates** (identical sha256) are always skipped and recorded.
- **Near-duplicates** (perceptual hash within `near_threshold`, default Hamming 6 of 64) cover bursts, re-encodes, and the same shot stored as JPEG and RAW. `near = "skip"` keeps the first photo and records the rest; `near = "keep"` processes everything and flags them.

Duplicates are skipped before the model call, so bursts cost zero inference. Nothing is ever deleted — duplicates are queryable rows. A duplicate has no JPEG, so the keeper carries one `dup=` line per folded source instead, refreshed at the end of every run ([which row is the keeper, and why the list is capped](docs/design.md#dedup)).

Which photo of a burst wins is whichever one a worker reached first, not the sharpest or the earliest shot.

## Building

```sh
cargo build --release                        # JPEG, PNG, TIFF, HEIC
cargo build --release --no-default-features  # without HEIC support
cargo build --release --features raw         # and RAW (CR2, NEF, DNG, ARW, …)
```

Building needs a C compiler for the bundled SQLite.

| feature | default | why you'd change it |
|---|---|---|
| `heic` | on | `zune-heic` is a pure-Rust decoder whose output is bit-identical to libheif, but HEVC *patents* are unsettled — build without it if you hand the binary to anyone else |
| `raw` | off | `rawler` is LGPL-2.1 (a distribution obligation) and pulls in a whole RAW pipeline. It also raises the Rust you need to 1.89 |

A format this build can't decode is recorded as `unsupported` and skipped, counted on the summary line. Rebuilding with the feature *is* the migration: the next `ingest` picks those rows up on its own. And stripping a feature never undoes what a build with it placed — a photo already in `final/` keeps its JPEG, its decision and its capture time when a stripped binary walks over it ([why](docs/design.md#why-a-build-with-fewer-decoders-never-costs-a-photo)).

## Known rough edges

- RAW orientation is read from EXIF and applied here; if a RAW ever comes out double-rotated, rawler is already applying it and the `apply_orientation` call in `decode.rs` should go.
- HEIC rotation is applied by `zune-heic` and the EXIF date is read separately — verify on a sample that iPhone photos come out upright exactly once. 10-bit HEIC is rejected and recorded as an error.
- Review-folder promotion is manual: move the file, and the manifest keeps recording the model's original decision.
- Timestamps mix two bases: EXIF capture times are local, the mtime fallback is UTC. Inside the tool the difference is voted out of the library itself; outside it, a `sqlite3` query over `taken_at` is still comparing two clocks.
- Filenames that are not valid UTF-8 are skipped and reported, not ingested: rows are keyed by path text, and a lossy conversion would let two files claim the same row.
- Rows written by the three-question build keep their decision but lose their probabilities, and that migration is a one-way door: copy `db.sqlite3` before the first run of a new build if you want the option of going back.
- Categories and captions are descriptive only — nothing routes a photo on either, so a wrong one costs you a bad query and never a photo. `photos.landmark` is the sharpest form of that: a place name in `grep` output is a small model's claim.
- An occasion's label can outlive the session id it was written against if a later refresh regroups that afternoon. Nothing prunes those rows; [the query and the fix](docs/design.md#why-an-orphaned-label-is-kept-rather-than-pruned).

## Documentation

- [docs/design.md](docs/design.md) — why it works this way. The reasoning behind every choice above, including the ones that look like quirks.
- `docs/plan-v1.md` … `docs/plan-v4.md` — the retired records of the four phases. All four are shipped and no plan is in progress; a new one starts at `PLAN.md`. When a document and the code disagree, the code is right.
