# photo-collect

One binary that turns a sprawling photo library into a curated flat folder. It walks one or more source trees, converts every new photo to a 2048px JPEG (oriented, with the source's metadata replaced by provenance), deduplicates by content and perceptual hash, asks a local decision model ([d1-2B](https://huggingface.co/LiquidAI/d1-2B) via llama-server's `/v1/systemone`) sixteen yes/no questions about what the photo is of, and files keepers into a flat folder, exclusions into an exclude folder, everything it could not call into a review folder, and anything that fails into an errors folder. Those answers are also the library's categories, kept in the manifest as metadata. Originals are only ever read, never copied or modified, so the destination only holds the converted JPEGs.

Runs on macOS and Linux. No runtime system dependencies — SQLite is compiled in. Building needs a C compiler for that bundled SQLite. A second model, [lfm-vl](https://docs.liquid.ai/deployment/on-device/llama-cpp/multimodal), is optional and only asked when you pass `--describe`: it writes the alt text that the decision model, which generates no tokens at all, cannot.

## Build

```sh
cargo build --release                        # JPEG, PNG, TIFF, HEIC
cargo build --release --no-default-features  # without HEIC support
cargo build --release --features raw         # and RAW (CR2, NEF, DNG, ARW, …)
```

HEIC/HEIF decoding is on by default (the library needs it), using `zune-heic` — a pure-Rust decoder whose output is bit-identical to libheif. HEVC *patents* are unsettled, so build with `--no-default-features` if you hand the binary to anyone else; without the feature, HEIC files are recorded as `unsupported` in the manifest and skipped, counted as `unsupported N` on the run's summary line. Rebuild with the feature and the next `ingest` picks those files up on its own. Note: `zune-heic` decodes 8-bit HEIC only (10-bit images are rejected and recorded as errors), and the software decoder is forced so output is deterministic across machines.

RAW decoding is off by default and opt-in: `rawler` is LGPL-2.1 (copyleft, so it is a distribution obligation rather than a taste) and pulls in a whole RAW pipeline, which is worth keeping out of a build that never reads a CR2. Turn it on with `--features raw` — it also raises the Rust you need to 1.89, since rawler is edition 2024. Without it, every RAW extension is still recognised and walked (CR2, CR3, CRW, NEF, NRW, DNG, ARW, ARQ, SRF, SR2, RAF, ORF, RW2, PEF, DCR, KDC, MOS, MEF, MRW, SRW, IIQ, ERF, 3FR), and each is recorded `unsupported` *before its bytes are read*, so a library full of RAW costs a default build a row per file and nothing else. The row says which format it could not read, which is how a later run — and a later binary — knows that a HEIC row waits on `heic` and a RAW row on `raw`: `ingest` retries each exactly when this build can decode it, so rebuilding with the feature is the whole migration.

Either feature only ever adds. A build with one decoder fewer never undoes what a build with it placed: a photo already sitting in `final/` keeps its JPEG, its decision and its capture time when a stripped binary walks over it, `--re-ask` included — that flag requeues every placed row, so it would otherwise hand every HEIC and every RAW in the library to a decoder that is not there, which is a fact about the reader rather than about the photo. The count of what is waiting is kept in the rows, not in the run that noticed, so it survives to the runs that did nothing: an idle ingest ends `nothing to do · 3140 rows this build cannot read`, and `stats` prints it in its `status:` line. Without that, the steady state of a library this build cannot fully read is a tool that says nothing is left to do.

## Configure

```sh
photo-collect init          # writes $XDG_CONFIG_HOME/photo-collect/config.toml
$EDITOR $_                  # fill in [paths] and [model].url
```

```toml
[paths]
sources = ["/mnt/share/path/to/photos"] # originals, scanned recursively
final   = "/mnt/usb/photos/final"      # keepers, one flat folder
review  = "/mnt/usb/photos/review"     # awaiting a human: unsure or undecided
exclude = "/mnt/usb/photos/exclude"    # out of the library: the model's no, or yours
errors  = "/mnt/usb/photos/errors"     # converted copies of photos that failed (optional)

[model]
url = "http://192.0.2.50:8080"       # llama-server -hf LiquidAI/d1-2B-GGUF:Q8_0 -b 8192 -ub 8192
name = "d1-2B"                         # sent as the request's "model"; llama-server rejects a request without one
exclude_categories = ["blur", "sensitive", "document", "screenshot"]
                                       # the only answers that throw a photo out; [] excludes nothing by content

[occasions]
gap_hours = 4                          # the longest gap between two photos that is still the same occasion
min_photos = 5                         # a shorter run gets no session at all

[output]
identity = "name"                       # what each JPEG says about where it came from: "plain" (the whole
                                        # source path), "name" (the filename in the clear, its folder as a
                                        # salted digest), or "none". See "What a JPEG says about itself".

# [describe]
# url = "http://192.0.2.50:8080"    # a SECOND model: a vision-language model that can write. Deliberately not defaulted to [model].url
# name = "lfm-vl"                      # sent as the request's "model". One loaded model ignores it; a server that routes on it wants the name it serves
# workers = 4                          # concurrent captions — raise only to match llama-server's --parallel
```

Every path can be overridden per-run with `--source`, `--final`, `--review`, `--exclude`, `--errors`, `--server`, `--model`, and `[output].identity` with `--identity`. The base URL is enough for `[model].url`; a pasted trailing `/v1` is accepted rather than doubled into `/v1/v1/systemone`, which 404s every photo.

`sources` takes as many roots as you have drives, shares, or import folders, and they are one library: dedup is global, so the same photo sitting on two of them is a duplicate like any other copy. Repeat `--source` to override the list from the CLI. A root nested inside another is walked once — name `/photos` and `/photos/2024` and 2024's files are not scanned twice. A root that could not be scanned is skipped with a warning and its rows are left alone, so the drives that *are* mounted still get ingested and nothing is recorded as deleted. That covers a root that is not there (an unmounted share, a sleeping USB drive) and one that is there but empty (a mountpoint with nothing mounted on it) — an empty root is not evidence that you deleted the drive. The run's summary line grows a `sources skipped 1` tail when it happened.

## Run

```sh
photo-collect ingest --dry-run    # what would be processed?
photo-collect ingest              # convert, dedupe, decide, place
photo-collect stats               # manifest counts, including categories
photo-collect check               # audit the manifest against the files, and the files against their own provenance
photo-collect review              # what is in the review folder, with the questions behind each
photo-collect occasions           # the days the capture times already spell
photo-collect occasions --suggest # a proposed label for each, from its categories and captions
photo-collect grep sandcastle     # find keepers by the words in their captions
photo-collect export              # rewrite decisions.tsv and occasions.tsv beside the photos
photo-collect rebuild             # write a fresh manifest from the folders themselves
photo-collect ingest --from-files # dedup off the JPEGs instead of off the manifest
```

The manifest lives at `$XDG_STATE_HOME/photo-collect/db.sqlite3`. It keys every source file by `(path, size, mtime)`, so re-running `ingest` only processes what is new or changed. Killing the run and starting it again resumes where it left off, and `.part` files from a killed run are cleared on the next one.

That key is a cache, and a cache goes stale in three different ways, which is what the cascade costs each one separately. A folder restored from a backup with its mtimes moved, a share mounted somewhere new, a directory renamed in the Finder: none of them changed a photograph, and none of them used to be cheap.

| what changed | what it now costs |
|---|---|
| nothing but `(size, mtime)` | one read and one hash, then the row is re-keyed |
| the source's path | the same hash, the row that owns the JPEG follows it, and the packet is rewritten. No re-encode, no model call |
| the bytes, or nothing matched | the real pass: decode, encode, decide |

The hash is asked only of a file that is here because its row's *cache key* moved. `--re-ask`, an undecided keeper, a missing JPEG, a photo that errored: those are answers a matching hash cannot give, and they are never talked out of the work. The middle row is the one that used to be a silent loss — the renamed folder, where the dedup index answered to the row under the old path and the photo was filed `dup_exact` of a row the same run then retired. `ingest` prints `cascade: 41 renamed · 306 re-keyed` when any of it happened, and nothing at all when it did not, with `· 41 re-stamped` added on the runs where keepers were rewritten to name the path their source moved to — the only files the cascade touches, and worth seeing because a folder rename means a full read and a full write of every keeper in it even though not one photo was re-encoded.

A row follows its source whether or not it already has its JPEG. An earlier rule insisted the row be finished first, and that left the same loss open by a third door: a photo whose only row was a failure with no JPEG (the ordinary case, since `[paths].errors` is optional) declined the move for want of a file to show, and the index answered for its bytes with that very row a moment before it was retired. Now a provable move is always taken, and the row's state decides only what happens next — a keeper is done, a row still owed a photo gets it written in the same run, keeping its hashes, its caption and its session instead of trading them for a duplicate row.

Renaming is answered by name as much as by hash: a folder rename changes every directory and nobody's file name, and a keeper shares its content hash with the copies folded into it, so the row that ends in the same name is the row the file left. A row that admits it does not know where its source is — the key a rebuild writes when the share was not mounted — is exempt from the proof below, because a real path is always better than a placeholder.

And a move is only believed when the run can vouch for the folder it left. A root that is missing, or exists with nothing mounted on it, holds every path in it "missing" as far as this run can see, so neither a rename nor a `gone` is read out of that silence: an unmounted drive is not a library that moved, and it is not a library that was deleted either.

`--from-files` is for the week you have reason to doubt the manifest itself: the dedup index is built by reading the output folders — each keeper's own `sha=` and `phash=` — instead of the `photos` table. Nothing else changes; the rows are still read and written, because they hold the decisions and the captions and there is no cheaper place for them. It costs one read pass over the keepers and prints `index: 29841 sources read out of the output folders`.

The number is not the file count, and the second half of that line says why. Files whose packet cannot name a source — a `none` library, or a `dir=` digest with nothing mounted to resolve it — are still indexed, under the placeholder key they resolve to, because leaving them out would re-encode the very library you ran the flag to avoid re-encoding. And the `dup=` lines are deliberately not read: an exact copy shares its keeper's hash, so it is already answered for, while a near-duplicate's own hash is not in the line at all — only its distance from the keeper, which describes a pair and cannot be a lookup key. A near-duplicate source turned up under `--from-files` is caught by the perceptual hash instead, one decode and no model call.

`--no-decide` converts and dedupes without touching the model. Since nothing was decided, the JPEGs land in the **review** folder, never in `final/` — a later `ingest` with `[model].url` set recognises them as still undecided and finishes them. That means a decision pass re-encodes those files, so it is cheaper to have the server running from the start.

`--re-ask` asks the model again about photos it already decided, and overwrites what it said. It exists because the answers are the whole record of why a photo is in the library: change the questions, or retune a threshold against a labeled sample, and a library ingested under the old settings is described by numbers nobody asked for any more. It re-encodes those photos, and it deliberately does not touch exclusions or duplicates — an excluded photo's JPEG may have been deleted on purpose, and re-creating it would undo a decision the folder is keeping. That is worth knowing when you edit `exclude_categories`: taking `document` off the list changes what happens to the *next* receipt, not the four hundred already in `exclude/`, and `stats` will look entirely unimpressed. The way to retrieve those is to move them back to `review/`, which is the gesture below. A photo you rescued by hand is the other thing it overwrites: once it is out of `exclude/` its row says `keep` like any keeper, and a re-ask asks it again like one too. It counts those before it starts — `warning: 43 of the photos queued hold a decision that disagrees with the answers behind it` — rather than refusing to, because a row cannot tell your overrule apart from answers recorded under thresholds you have since retuned, and that ambiguity is worth a warning rather than a flag that no longer works. (`--re-ask` and `--no-decide` together is refused: one flag says ask again, the other says never ask, and letting the second win would rewrite every row in the library with no decision and no answers.)

`--describe` is a different model, a different endpoint, and a different order of cost — see [Descriptions](#descriptions-alt-text-for-the-keepers). It runs last, after placement and after the folders are settled, over keepers only, so what gets a sentence is what is actually in `final/` at the end of the run. `--re-describe` implies it and drops the "never described yet" filter. `--dry-run --describe` quotes the queue and generates nothing, which is the one way to size the pass before a server is configured at all.

A file that fails is recorded and skipped (retry those with `--retry-errors`). If it failed after it was already converted — a model error, not a decode error — its JPEG is written to the **errors** folder instead of vanishing, so you can see which photos the run dropped; that copy is removed by the next attempt that places the photo for real. Configuring `[paths].errors` is optional: without it a failure leaves only a manifest row.

Failing never costs you work already done: a photo that was placed on an earlier run keeps its JPEG and its manifest row even if a later attempt on it fails, and it gives back its slot in the dedup index so its burst-mates are not filed as duplicates of a photo that was never placed.

The disk outranks the manifest. A row that says `placed` is only skipped while its JPEG is actually there, so files you move or delete by hand are re-created on the next run instead of being quietly missing forever. `photo-collect review` reads the same way: it lists what is sitting in the review folder (by output path), not what the decisions say, so it cannot disagree with `ls`.

## Triage: the folders are the interface

You never need SQL to correct the tool. Move a JPEG and the folder it ends up in is the answer:

| file ends up in | meaning | manifest |
|---|---|---|
| `final/` | accepted | `status=placed`, `decision=keep` |
| `review/` | the question is still open | `status=placed`; a keeper here flips to `review`, anything else to undecided |
| `exclude/` | out of the library | `status=excluded`, `decision` unchanged |
| `errors/` | the run could not decide | `status=error` |

The tool writes three of these. A model exclusion goes to `exclude/`, and so does a photo you drag there; `decision` is what still tells them apart — `exclude` means the model said no, anything else means you did. `errors/` is the one folder you can put a file in and have nothing decided. The rest are yours.

One exclusion the tool makes without asking anyone: a photo whose long side is under `[output].min_long_side` (default 640, judged on the original before any resize; 0 turns the rule off) is a thumbnail or a web-sized copy, not a photograph worth keeping. It goes to `exclude/` with `status=excluded`, no `decision` at all, and `too small: 600x800` in `error` — the reason shows up next to the file when you list the folder. Being excluded by rule means it is never terminal in the sense of a bad call: move it to `review/` and the next run looks at it again.

Moves are read at the start of the next `ingest`, before it works out what to process, and the model's probabilities are left untouched — a `decision` that disagrees with the answers behind it is how you see where you overruled it, and how `--re-ask` knows to warn you before overwriting it. The gestures are reversible: `final → review` sends a keeper back to the queue, and `exclude → review` un-decides the row, so the next run asks the model about a photo you disagreed with.

Two rules that follow from this:

- **Deleting means "lost" unless the photo is in `exclude/`.** A deleted output elsewhere is re-created on the next run, because the manifest cannot tell a mistake from a tidy-up. In `exclude/` it stays deleted, which is what makes emptying that folder the way to confirm an exclusion.
- **An exclusion outlives its file.** It is a decision about the contents, so `exclude/` can be emptied to reclaim space and the rows stay `excluded`; deleting the original does not undo it either. And it outlives the *manifest* too, because every exclusion is also written to `decisions.tsv` beside the folder — see [The records beside the photos](#the-records-beside-the-photos).

`photo-collect check` compares the two without changing anything: folder moves it would apply, rows whose JPEG is in no folder (ingest re-creates those), and files in the output folders with no row behind them. It exits non-zero if it found any of them, so it works from a script or a cron job. `ingest` applies the same reconciliation itself and prints `folders: accept 4 · exclude 11 · reopen 0` when it did.

Then it asks every JPEG a question its filename cannot answer. A keeper's name carries the capture second and 32 bits of the perceptual hash, so a file swapped in by hand still has to be a photo that hashes close enough to deserve the name it was given — but the packet inside says *where the file came from*, and that is a claim a name can never carry. `check` reads the first 64 KiB of each file a row points at, with no pixel decode anywhere in it — keepers, exclusions, and the JPEGs a failed run left in `errors/`, so roughly 120 MB over thirty thousand photos — and reports three separate things:

| finding | what it means |
|---|---|
| `swapped` | the file's `sha=`, `phash=` or source identity disagrees with the row pointing at it |
| `unstamped` | the file holds no packet, so nothing in it vouches for it — output from a build that wrote none, or a photo renamed into one of the folders |
| `unreadable` | it could not tell, and says why |

The last two are kept apart on purpose. "No packet" is evidence about a photo; "I could not read it" is evidence about the read, and a share that timed out is not a folder of unprovenanced files. Nothing is treated as absent because it failed to parse. A disagreement needs two claims, so the same care applies in the other direction: a row that records a failure and no hashes contradicts nothing, which is what keeps a model server that was down for an afternoon from being reported as a folder of swapped keepers. `check` reads only, so a keeper that disagrees with its row is settled by a hand or by `ingest --re-ask`, which re-encodes from the source and writes a fresh packet — never by the audit itself, and never by an ordinary run. It is also the only command that opens the keepers to ask what they say: `ingest` still decides what to process from `(path, size, mtime)` alone.

And it reports `unread row` for a `status` this build has no name for, which is the same instinct one column over. Seven values are the whole vocabulary — `placed`, `dup_exact`, `dup_near`, `unsupported`, `error`, `gone`, `excluded` — and a row outside them is left exactly as it is rather than read as one of them: not weighed by `stats`, not grouped into an occasion, not retired as `gone`, not moved. Nor does one of them stop a run. Reading such a row fails, so `ingest` asks which rows it cannot read once, up front, steps over those and finishes the rest of the library — a stale value a retired build left behind costs a run a photo, not the run. Three of the seven are terminal — the two duplicates and `excluded` — meaning no later run requeues them and `--re-ask` will not reopen them, and that is a type now (`manifest::Status`, with `is_terminal`, `claims_file` and `is_groupable`) rather than seven strings each caller was supposed to remember. The column is unchanged: still the same TEXT `sqlite3` has always answered to.

## How photos are named

`20240714-143022_a1b2c3d4.jpg` — EXIF capture date (file mtime as fallback), plus the first 32 bits of the perceptual hash. Names sort chronologically, and the hash suffix is a visible dedup handle. Two near-identical photos taken in the same second can want the same name, so a taken name becomes `-2`, `-3`, and so on rather than overwriting.

## What a JPEG says about itself

Every output carries an EXIF packet describing the photo it came from, so a keeper is readable by something that has never heard of this tool:

| tag | what |
|---|---|
| `DateTimeOriginal`, `DateTimeDigitized` | the capture time the filename is spelled from — the reason a keeper emailed out of `final/` shows the date it was *taken* rather than the date it was copied |
| `ImageDescription` | the caption, once `--describe` has written one |
| `Software` | `photo-collect` and the version of the binary that wrote the file |
| `UserComment` | a line-oriented `key=value` packet: `pc=1`, `fmt=`, `size=`, `mtime=`, `sha=` (sha256 of the source), `phash=` (all sixteen digits, not the eight in the name), `taken=`, the source's identity (`src=`, or `dir=` and `name=` — see below), `ans=` (the model's probabilities as JSON) when a decision was asked for, and one `dup=` line per source folded into this photo by dedup |

`exiftool -UserComment final/20240714-143022_a1b2c3d4.jpg` prints it, and anything that reads EXIF sees the dates and the caption. The packet is *spliced into* the finished JPEG instead of handed to the encoder, so stamping touches no pixel data: re-stamping a file is not re-compressing it, and the perceptual hash of a stamped photo is exactly the hash of the unstamped one. That is what lets a pass revisit a keeper it already wrote — the caption pass, and the cluster pass that names a keeper's duplicates — merging what it learned into the packet rather than replacing it, so the hashes already in there survive the visit. Both compare bytes before writing, so a run that learned nothing leaves a file alone rather than rewriting it with what it already said.

Four things worth knowing about it.

**The models are never sent any of it.** The packet goes in on the way to disk. `[model].url` can name a machine that is not yours, so the bytes POSTed for a decision — and the bytes `--describe` reads back off `out_path` — are the JPEG with no EXIF segment in them at all.

**Nothing about the camera survives.** The encoder starts from raw pixels, so no makernote, camera serial, lens data or GPS reaches an output, and nothing in a file is a claim about the device that took the photo. What is embedded is what this tool measured.

**Where a file says its source is, is `[output] identity`.**

| | what lands in the JPEG |
|---|---|
| `name` *(default)* | `name=DSC_0412.CR3` and `dir=9f2c8ab13c4d5e6f` |
| `plain` | `src=/photos/source-c/DSC_0412.CR3` |
| `none` | nothing; `sha=` is the only handle |

`none` has one cost beyond the obvious one, and it only shows up in `rebuild`: a duplicate's whole identity in that form is its content hash, which for an exact copy *is* the keeper's hash, so the two cannot be told apart and a rebuilt `none` library comes back with keepers and no duplicate rows. Nothing is invented to break that tie. The next ingest re-meets those sources and files them by hash again, which costs a read and no model call — but `rebuild`'s `duplicate paths` count is 0 for such a library, and that is the mode's price, not a bug to report.

`dir=` is `sha256(salt ‖ absolute parent directory)`, first sixteen hex digits. The asymmetry is the whole argument for the default: a library assembled from `Ann`, `Alan`, `Rebecca` and `Alan` puts four people's names and folder habits into the path, along with event names like `example-event-c`, and none of that is yours to publish in a JPEG that leaves the house — while the part left in the clear is a camera counter that says nothing. `plain` is one flag away (`ingest --identity plain`) for the run where you want to see where things came from.

The salt is why a `dir=` cannot be worked back into a path by somebody holding one keeper: photo paths are close to the worst input for a dictionary attack — a username plus ordinary words like `Pictures`, `Dropbox`, `2024` confirms a candidate — and salted, reversing one requires having your database. Which is why plain `photo-collect stats` does not print it: that output is exactly what gets pasted into a bug report beside the JPEG it is about, and the digest hides a path only while the salt is somewhere else. `photo-collect stats --show-salt` prints it, because there does have to be one place to back it up from. Losing it is not losing photos: every source looks new, every `sha=` still matches, and one pass of reads (no decode, no encode, no model call) rewrites the digests that no longer resolve. Moving or renaming the share costs the same pass — that tax is accepted rather than papered over. Both recoveries are what [`ingest`](#run) does on its own: a source whose `(path, size, mtime)` no longer matches is hashed once, and the hash either names a row that already owns a JPEG — which the row then follows, rename and no re-encode — or it does not. And a `dir=` with no source tree mounted to resolve against is written down as the digest it is, waiting for the run that finds the folder.

Whichever form a file was written in is told by the keys inside it, never by what config currently says, so changing `[output] identity` moves the library forward lazily: files keep what they say until they are rewritten for a reason that already existed. Worth knowing which rewrites those are — a caption pass merges into the packet already in the file, so `--describe` never adopts a newly configured form, while `--re-ask` re-encodes from the source and does. That is also why the default is the form that loosens for free and not the one that tightens for free — `name` today can become `plain` next year without touching a file, and `plain` today is already inside every JPEG you wrote, and inside every one you mailed.

**What the manifest still holds alone.** Two things, and both are library-wide values with no photo to live in: the path salt, and the payload version beside it — which is why `stats` reports both, the salt only when asked. Everything it knows about a *photo* is either inside that photo's file or written out beside the folders: the exclusions and failures in `decisions.tsv`, the occasion names in `occasions.tsv` (see [The records beside the photos](#the-records-beside-the-photos)). The one exception is `photos.landmark`, which is a small model's guess about a place and lives only in the database — recoverable only by paying for the caption again, and not worth a field in a JPEG for something that should never be trusted as a fact.

The manifest is therefore a cache rather than the only record, and `photo-collect rebuild` is the proof: it writes a fresh database out of the output folders, `decisions.tsv` and `occasions.tsv` alone, and prints what it could not recover.

```sh
photo-collect rebuild                    # over the configured folders
photo-collect rebuild --from /mnt/backup # out of a copy, nothing configured
```

It inherits the salt rather than minting one — a second salt would orphan every `dir=` in the library — so a rebuild with no database to inherit from refuses until `stats --show-salt`'s value is handed to it with `--salt`. That flag is also an override when a database exists and disagrees, and says so when it is used: `--from` is precisely the case where the manifest on disk may describe a different library than the folders being read, and taking the flag while quietly using the other value would leave your stated intent with no record. The database it replaces is kept beside the new one under a timestamped name, and a folder holding nothing this tool wrote is refused rather than recorded as an empty library. It also refuses a `decisions.tsv` line whose `status` is not one it knows, rather than skipping that line: the file is the only place an exclusion whose JPEG has since been deleted still exists, so a dropped line is a decision lost under a count that printed fine. That is the one way an older binary can refuse a library a newer one wrote — rebuild with the build that knows the status. What does not come back: the answers for a keeper whose file is gone, an exclusion whose JPEG *and* `decisions.tsv` line went together, `landmark` — which lives nowhere but the database and is not worth a JPEG field for something that should never be trusted as a fact — and, for a photo with no JPEG of its own (a duplicate its keeper answers for, a failure that left no file), the numbers of the source file itself: its size, its mtime, and the format it was read as. A content hash survives both ways, because the keeper's list carries one for every copy it stands for and `decisions.tsv` has a column for it, and a failure's perceptual hash comes back with it while a duplicate's does not. Nothing beside the folders ever read those sources, so nothing beside the folders can say what they were; the next ingest re-meets each one, puts the row back the way it was, and costs one read per photo and no model call.

Between rebuilds, `photo-collect check` is the command that compares the two: file by file, asking each keeper whether what it says about its own source matches the row that points at it.

## The records beside the photos

A keeper carries its own record. Three things have no keeper to carry them: the exclusions, the failures, and the names you gave your sessions. So they are written out as two tab-separated files in the parent of `exclude/`, at the end of every run:

```
exclude/../decisions.tsv   one line per excluded or errored photo
exclude/../occasions.tsv   one line per session anyone has named or guessed
```

```
status	sha256	phash	identity	reason	recorded
excluded	3f9a…	deadbeefdeadbeef	dir=9f2c8ab13c4d5e6f;name=IMG_4471.HEIC	too small: 600x800	2024-07-14T14:30:22Z
excluded	81be…	1122334455667788	dir=9f2c8ab13c4d5e6f;name=DSC_0412.CR3	exclude(blur)	2024-07-16T09:12:44Z
excluded	c404…	9a8b7c6d5e4f3a2b	dir=22aa11bb33cc44dd;name=IMG_2011.HEIC	keep by hand	2024-08-02T20:05:10Z
error	 	 	dir=22aa11bb33cc44dd;name=notes.pdf	a text file wearing a photo's name: unsupported image data	2024-08-02T20:05:11Z
```

Above the column names sits one `#` line naming the build that wrote the file; a reader skips lines starting with `#`.

`reason` is the part worth reading, and it says *who* acted: `exclude(blur)` is the model, spelled out of the stored probabilities exactly as `photo-collect review` spells it; `keep by hand` is a photo you dragged into `exclude/` yourself, with the model's opinion left visible beside it; `too small: 600x800` is the size floor; and a failure prints its own error text rather than a decision from an earlier attempt that did decide. The two hashes are written in full, 64 and 16 digits, and they are empty only on a failure that never got as far as decoding — a photo that failed *after* a good pass keeps its hashes, because those hashes still describe a JPEG that exists somewhere. The identity is on every row including a failure, since a file that made the tool give up is precisely the one you want to be able to go and look at.

**Generated, never maintained.** Both files are a rendering of the manifest — one query and one write each, at the end of every run, by `photo-collect export` on demand, and by `occasions` when that is the command that wrote a label. There is nothing to merge and nothing to keep in step by hand. Neither is rewritten unless its bytes changed, so a run that learned nothing leaves both files' mtimes where they were, and `exclude/` can still be emptied without taking the decisions with it:

```sh
photo-collect export                 # rewrite both from the manifest
grep blur exclude/../decisions.tsv   # what the model threw out, and when
```

One column is worth a sentence: `recorded` is when the manifest last wrote the row. A model's decision and a size-floor exclusion are stamped as they happen; a hand is stamped by the run that *notices* the file has moved, which is the next one — the tool is not watching the folders while you drag.

**They follow `[output].identity`, same as a JPEG does** — `name` by default, so the folder becomes a salted digest and the basename stays readable; `none`, and an excluded photo is a sha and a phash and nothing else, which is perfect for matching a source again and useless for remembering it. That is deliberate: this file sits next to `exclude/`, and a list of what you excluded is the most sensitive artifact in the tree rather than the least. Worth knowing the edge that comes with it: tightening `[output].identity` to `none` rewrites the record with less in it, because it is a rendering and not a log — the previous render's basenames are gone from the file, though nothing is lost that the database does not still have.

Back these two files up with the library. They are the only piece of state that has to be: a few thousand lines of text, beside the photos, in a folder that is not itself full of photos. What they cannot do is remember a decision nobody recorded — an exclusion whose JPEG is gone *and* whose line has been deleted from `decisions.tsv` by hand is a decision nobody made any more, and the next run asks the model about that photo again.

## Occasions: the days the capture times already spell

The `occasion` question asks whether a celebration is *visible* — cake, decorations, a stage. It cannot tell you which photos are from the party, and no question can: that fact is in none of the four hundred frames, it is in the fact that they came off one camera between one lunch and one dinner. So it is derived instead of asked.

An **occasion** is a run of placed photos whose capture times have no gap longer than `[occasions].gap_hours` (default 4) and number at least `[occasions].min_photos` (default 5). Everything else is an ordinary Tuesday and belongs to no session. A session's id is its first photo's own timestamp — `20240615-180000` — spelled exactly the way the JPEGs were named, so an id and the files under it read alike, and the `18:00→21:10` on the line starts where the id says it starts. That span is read on the id's clock and only the id's clock: a session can hold a photo whose name came off the other one — a scan, a file a restore redated — and that photo is listed by name without stretching the evening.

It lands in one column, `photos.occasion_id`. Not a category (it never appears in the `stats` tally), not a folder, not an album tree — and there is no sessions table either, because `GROUP BY occasion_id` is the listing.

```sh
photo-collect occasions                              # the newest 30 sessions
photo-collect occasions --since 2024-06-15 --limit 200
photo-collect occasions --refresh                    # recompute, then list
photo-collect occasions --session 20240615-180000    # one afternoon, in full
```

```
20240615-180000    312 photos  18:00→21:10        Sample wedding          portrait,occasion,food  20240615-180000_a1b2c3d4.jpg .. 20240615-211012_9f8e7d6c.jpg
20240609-120233     18 photos  12:02→13:05        ? picnic, dog, park     nature,pet              20240609-120233_5c3d2e1f.jpg .. 20240609-130510_77aa00bb.jpg
20240518-090012      6 photos  09:00→09:31                                architecture,urban      20240518-090012_11ef22ab.jpg, 20240518-090741_33cd44ef.jpg, …

412 sessions · 30112 of 33480 placed photos grouped · gap 4h · min 5 photos · 3 named, 12 suggested and unconfirmed
```

The categories on a line are the same tally `stats` reads out of the stored answers, over that session's rows — so a session whose photos have not been asked yet shows no categories rather than invented ones. `--since` takes a prefix (`2024`, `202406`, `2024-06-15`) and matches on the date the session *started*: a session is a day-scale thing, so a time of day is dropped rather than turned into a filter that quietly matches nothing. The footer's two counts are the number to watch: photos that join no session are the ones whose timestamps disagree with each other, or that really were a quiet week.

**Nothing is decided by it.** No photo changes folder, category, or decision because of the session it landed in. A session is metadata, and the only way to move a photo between sessions is the one you already have: move the file. That is what keeps this step cheap to undo, and cheap to change your mind about — both numbers are config, and the value is recomputable.

The grouping is recomputed from `taken_at` at the end of every `ingest`, and on demand with `--refresh`: one pass over the placed rows, milliseconds at library size. It writes only the rows whose id actually changed, so a run that found nothing new does not rewrite the table. Hand moves are picked up by the next pass — a JPEG dragged into `exclude/` leaves its session and stops counting toward `min_photos` (so a session can dissolve below the threshold once someone starts vetting it), and one dragged back rejoins.

**The timezone problem, solved by derivation.** EXIF stamps are local and the mtime fallback is UTC, so a folder that mixes the two reads as two different afternoons. Nothing needs configuring: recomputing the fallback for a row returns exactly its stored `taken_at` when that row came from the fallback rather than from EXIF, which is how a row says which clock it used; the library's offset is then the most common difference between the EXIF stamps and their `mtime_ns`, bucketed to the nearest quarter hour so every real zone is representable and a few seconds of shutter-to-write drift is noise. `--refresh` reports it when it is not zero: `exif offset +05:00 from 30112 photos`. No timezone database, no config key, no column recording what can be measured.

That vote is `naming::offset`, and it sits beside the stamp functions that write the two bases rather than inside the one pass that first needed it: it is the library's answer to "how off is this clock", and a second derivation of it somewhere else would be the same question answered twice. It stays a derivation because a value measured wrong can be measured again, where one *stored* wrong is a lie with a timestamp on it.

Two honest edges. A photo with **no** EXIF is positioned by its mtime and nothing else, so if a copy or a restore rewrote that mtime it lands on the day it was copied and drops out as the singleton it now looks like — the honest answer to a photo that no longer knows when it was taken. A photo *with* EXIF is unaffected: its own stamp places it, and one rewritten mtime is one lost vote rather than a moved library. Second, a library photographed in two zones gets the majority's offset, so the minority's photos shift as a block: each stretch stays internally consistent and it is the boundaries that move, which is the failure a human notices and fixes by moving a file. Daylight savings is the same arithmetic an hour wide, and unlike two zones it reaches almost every library: half a year's EXIF stamps sit an hour from the offset the rest of the library voted for. It costs little because a whole season moves together, so sessions stay whole — the hour only shows where a photo with no EXIF happens to sit within an hour of a gap limit, and it takes that to split an evening or merge two.

### Naming an occasion

A session's label is the one thing here a model cannot be trusted with and a database cannot derive, so it is one row of a second table — `occasion_names(occasion_id, name, suggested, confirmed_at)` — rather than a column on `photos`. On the row it would repeat four hundred times and disagree with itself the first time one of them was edited.

And it stays out of the JPEGs for the same reason in the other direction: one label over three hundred photos means a rename is three hundred file writes, and a sweep that dies halfway leaves a library disagreeing with itself with no way to tell which copy is right. A caption goes *in* a file because it belongs to one photo; a session name goes *beside* them, into `occasions.tsv`, where renaming it is one write — and `occasions --name` and `--suggest` rewrite that file as they write the label, rather than leaving the only backup of tonight's naming to some later run that happens to come along. The `occasion_id` itself needs no storage anywhere — it is derived from `taken_at`, which now lives in the filename, the manifest, and `DateTimeOriginal`.

```sh
photo-collect occasions --suggest                              # a guess for every session on the page with neither
photo-collect occasions --session 20240615-180000 --suggest    # one session again, because the last guess was bad
photo-collect occasions --session 20240615-180000 --name "Sample wedding"
```

`--suggest` asks the description model (`[describe].url` — the model that can write, not the one that decides) once per session, and it asks about the **library**, not the photographs: the session's dominant categories with their counts, an even sweep of a dozen of its captions, and whatever landmarks those captions claimed. That is what makes the step cheap enough to run over a whole library and good enough to accept — one request's worth of text per session, no images. The write lands in `suggested`, and the listing that follows is what you read it in:

```
names: 20 sessions queued · one request each
[10/20] suggested=9 failed=1
names: 19 suggested · 2 guessed from categories alone (no alt text) · 1 failed, asked again next run

20240615-180000    312 photos  18:00→21:10        ? birthday party, backyard, ~20 people  portrait,occasion,food  …
20240609-120233     18 photos  12:02→13:05        ? picnic, dog, park                     nature,pet                …

412 sessions · 30112 of 33480 placed photos grouped · gap 4h · min 5 photos · 3 named, 12 suggested and unconfirmed
```

**A `?` means nobody agreed to it.** That is the whole difference between the two columns and it has to survive being pasted into a screenshot, so a suggestion prints with a `?` on the front and a confirmed name prints plain. Nothing groups, filters, or decides on either one: a label is metadata on a session that is already placed, same as the session itself.

**Nothing writes `name` but you.** `set_suggestion` leaves the column out of its `UPDATE` rather than remembering to, so a pass cannot overwrite a human's answer even on a re-run; `--suggest` skips a session that has a name, and skips one that already has a guess — `suggested` is the resume marker, the same shape `alt` is, so you can interrupt a 400-session sweep and finish it later. `--name` together with `--suggest` is refused: doing both in one command would have the model name the afternoon and you approve it sight unseen, which is the one thing the two columns exist to prevent.

**A guess is only saved when it is a guess.** Because `suggested` is the resume marker, storing the wrong thing retires a session from every later sweep, so three replies are refused rather than written: a model that wrote `NAME:` and then nothing (`Sure!` is not an afternoon's name), a model that declined (`none`, `N/A`, `none visible.` — the same list `photos.landmark` uses for the same reason), and a reply with no label in it at all. Each is counted as a failure and asked again next run. The known cost of sharing that decline rule: a label that *begins* with the word — `no party, just dinner` — reads as a decline, so it is counted rather than stored, and `--name` writes it directly.

**A name can only go on the session you are looking at.** `--name` writes to the listing, and only when the listing is one session — so the id has to be one the grouper produced *and* one on your screen. A typo is not a mislabelled afternoon, it is an error that tells you to pass `--session <ID>` or narrow with `--since`. An id typed from memory is forgiven its punctuation, since an exact match cannot sort wrong: `--session 2024-06-15 18:00` finds `20240615-180000`.

Two honest edges. A session with no captions still gets a guess, from its categories alone, and the pass counts how many it made that way (`2 guessed from categories alone`) because those are the labels to distrust. And a session that later gains an earlier photo gets a new id, which leaves its name attached to the old one: the row is kept rather than pruned — an id that comes back brings its label with it — but it is on no listing, and not counted, until then.

`photo-collect stats` grows a `names: 3 occasions named, 12 suggested and unconfirmed` line once either exists, and stays quiet until then.

## Descriptions: alt text for the keepers

Sixteen yes/no questions is a model that reads probabilities off one token — zero generated tokens per photo, and no way to say anything that is not one of those sixteen. A caption needs a different model with a generative head: a vision-language model (`lfm-vl`) served by the *same* `llama-server` binary on its ordinary OpenAI-compatible `/v1/chat/completions`. Two config sections because two models — and `[describe].url` deliberately does not default to `[model].url`, because pointing it at d1-2B would fail every photo in a way that looks like a broken server.

```sh
llama-server -hf LiquidAI/LFM2.5-VL-1.6B-GGUF:Q4_0 -c 4096 --port 8080 --jinja
```

The purpose is **accessibility first**: alt text for a screen reader, and a sentence that survives a photo being emailed somewhere its filename cannot follow. Search is a bonus that falls out of having the text, not the reason to generate it.

```sh
photo-collect ingest --describe      # every keeper that has never been described
photo-collect ingest --re-describe   # every keeper again, to apply a changed prompt
photo-collect ingest --dry-run --describe   # how big that job is, with nothing generated
```

Cost is a different order of magnitude from the decision pass — a decision request generates no tokens and a caption generates tens — so the pass is opt-in, it runs over **keepers only**, and it runs after placement and after the folders have been settled. Captioning the pile that is about to be excluded is pure waste. It is also slow enough to be worth measuring before it is worth pointing at everything, so `ingest --dry-run --describe` quotes the job first:

```
captions: 29360 keepers queued · 4120 of 33480 have alt text (keepers as recorded; a dry run applies no folder moves, so accepting review photos adds to it)
```

That needs no model configured — pricing the pass before you have a server is the point — and once it runs, the pass prints `[n/total] described= failed=`, so 200 keepers tells you what the library will cost. A run finishes with the standing count:

```
captions: 1204 written · 4120 of 33480 keepers have alt text · 61 claim a landmark · 3 failed, retried next run
```

Two nullable columns from the same on-open migration that brought in `answers` and `occasion_id`, obeying the same rule: **NULL means never asked**. So `photos.alt` is its own resume marker — kill the run, start it again, it picks up where it stopped, working the oldest photos first so a backfill you interrupt has covered your history rather than last weekend — and a backfill reads `out_path`, the 2048px oriented stripped JPEG we already wrote, so it does not need the source tree mounted at all. A generation that fails leaves the photo exactly as it was and adds one to the failure count, which is what makes the next `--describe` try it again rather than treating it as finished. And a *reprocess* — a touched mtime, a `--re-ask`, a JPEG deleted and re-created — does not cost you the caption either: the ingest's `upsert` writes the columns the ingest owns and leaves the two it does not.

**A wrong server costs eight requests, not the library.** If keepers fail and *none* succeed, the pass stops after the eighth and tells you to check `[describe].url` and `[describe].name`. Keying on nothing-having-succeeded rather than on how the request failed is what makes that safe to act on: eight unreadable JPEGs in a thousand is a library, not a dead endpoint, and stopping there would cost the other nine hundred. What it catches is the pairing — a URL pointed at the deciding model, a host that is merely routable, a name a server routing on the field answers 404 to — which spent one photo at a time would be discovered 33000 times over several days, every one of those failures leaving `alt` NULL so the next run queued the whole lot again. Nothing is written when it stops.

**One generation, two claims.** `photos.landmark` is the second line of the same reply — "name a recognisable landmark, or `none`" — so a place costs no extra request. `none` is stored as NULL, which keeps "looked, nothing recognisable" and "never looked" as one value instead of two that can disagree. There is deliberately no `landmarks` *question*: a `noul` question can only be wrong quietly, whereas "Golden Gate Bridge" printed beside a filename is a claim a human can see and reject. It is a hint everywhere downstream and never a fact.

**The prompt refuses to guess.** No names, no brands, no relationships: the model has no way to know who these people are, and no step in this plan gives it one, so a caption has to live with "a woman". The prompt is a `const` in the binary and the sampling is greedy, so the same JPEG produces the same sentence on every run and a prompt change is a diff rather than a config edit someone made quietly. The gate for trusting any of this is a human reading a dozen captions of their own photos for invented detail — a captioner that guesses is worse than no captioner, because the guess is stored as fact and read aloud to someone who cannot see the photo.

**Nothing is decided by a caption.** Folders and the decision model still own placement; no photo changes category, decision, or folder because of what the captioner said. That is what makes the whole step cheap to undo.

`photo-collect stats` grows an `alt text: 4120 of 33480 keepers described, 61 claiming a landmark` line once the pass has started, and stays quiet about it until then — a library that has never been described is not a broken one.

### Finding a photo by what it says

```sh
photo-collect grep sandcastle dusk
photo-collect grep "harbour bridge" --limit 200
```

```
final/20240802-161203_5c3d2e1f.jpg  A woman and a child build a sandcastle at dusk, the tide a long way out.
final/20240719-110244_9f8e7d6c.jpg  Two people lean on a railing with a suspension bridge behind them.  [Golden Gate Bridge]

2 matches for "sandcastle dusk" · 4120 of 33480 keepers have alt text · keyword match on words, not meaning
```

It is called `grep` rather than `search` on purpose, and the last clause of the footer says so again: it matches the words the captioner happened to choose. Every term has to appear (`sandcastle dusk` means a dusk sandcastle, not either), `%` is a character rather than a wildcard, and the landmark is searched alongside the description. Matching *meaning* wants an embedding of `alt` scanned by cosine distance — the same shape as the perceptual-hash index — which wants an embedding source this build does not have. That is the open question in `docs/plan-v4.md`; until it is answered the command is not named as though it did the smarter thing.

## Dedup

- **Exact duplicates** (identical sha256) are always skipped and recorded.
- **Near-duplicates** (perceptual hash within `near_threshold`, default Hamming 6 of 64) cover bursts, re-encodes, and the same shot stored as JPEG and RAW. Default policy `near = "skip"` keeps the first photo and records the rest; `near = "keep"` processes everything and flags near-duplicates in the manifest. Nothing is ever deleted — duplicates are queryable rows.

Duplicates are skipped before the model call, so bursts cost zero inference.

A duplicate has no JPEG, so the keeper carries the list instead: at the end of every run the cluster pass writes one `dup=` line naming each folded source into the file that stands for it. The name is the source's sha256 first, then `d=` when it was a near-duplicate, then its identity in whichever form that keeper already uses — so a source is matchable again after a rename, and the pass never spells where things came from two ways inside one file.

Two things that shape it. A keeper is the row whose file is *actually there*, not the row `near_of` names: that column records who owned the bytes when the duplicate was filed, and chains are real (a third copy gets filed against the second, whose row never had a file), so the pass follows the chain to the first row with a live output. A cluster whose chain ends with no live file writes nothing and is reported as such rather than guessed at — and a file in `errors/` is never a keeper, so a cluster whose keeper is currently a failure waits for the retry instead of being written into a JPEG nobody has decided anything about. And the list is capped at sixteen names plus `+N more`, because it is a cache of identity and not the record of it: a source that is not listed looks new, gets read, and is caught by its perceptual hash — no encode, no model call, no file. That last line of the packet is not a name; a name always leads with sixty-four hex digits of sha, so the two are never confused.

## The decision model

One request per unique photo, sixteen `noul` questions, each answered with a calibrated P(true) and zero generated tokens. Fourteen of them are categories — what the photo is **of** (`portrait`, `child`, `selfie`, `pet`, `nature`, `urban`, `architecture`, `vehicle`, `occasion`, `sports`, `food`, `art`, `screenshot`, `document`) — and two judge the photo itself (`blur`, `sensitive`). Conditions are not categories: nobody browses a library for `blur`, so they are stored as probabilities and never listed as names.

Every question has to be answerable from the frame alone, by someone who has never met the photographer. That is why there is no `travel` (the same beach is a holiday or a Tuesday, and only you know which) and why `occasion` asks about a celebration being *visible* — cake and candles, decorations, a gown, a stage, medals — rather than about the photo having been taken at one. The rest of an occasion is not in any frame: it comes out of capture times clustering, which is derived rather than asked.

**Nothing is excluded for being unrecognised.** Exclusion is a list you configure — `[model] exclude_categories`, defaulting to `blur`, `sensitive`, `document`, `screenshot` — and only the questions on that list are read when a photo is decided. Past `review_hi` the answer is confident and the photo goes to `exclude/`; inside `[review_lo, review_hi]` (default 0.35-0.65) a human looks; under `review_lo` nobody objected and the photo stays. Set the list to `[]` and nothing is ever thrown out on the strength of what a photo *is* — only the `[output] min_long_side` floor still applies. The rest of the answers are metadata: every category at or above `[model] category_min` (default 0.5) is one the photo has, strongest first.

A list rather than a keeper score, deliberately. The categories overlap heavily, so a rule like "the strongest subject wins" makes the decision turn on which of `child`, `occasion` and `food` happened to score highest — and worse, a photo of something the questions have no word for (a sunset over a parking lot, a favourite mug) gets discarded for a gap in *the question set*, which is the one thing a photo should never be blamed for. Which answers are bad is a fact about your library, so it belongs in config rather than in arithmetic. A typo in the list fails at startup naming the known questions, because `blurr` would otherwise exclude nothing, quietly, forever.

Why sixteen yes/no questions rather than one multiple-choice `choice` over the same labels: a `choice`'s options are softmaxed against each other, so a child's birthday party would have to be *either* `child` or `occasion`, and the other nine tenths of the answer would be thrown away. Sixteen independent questions let it be both, and each keeps its own number to threshold.

All sixteen are stored per photo in one `answers` column as JSON, so tuning thresholds later is a manifest query rather than a re-run, and changing the question set is a code change rather than a schema migration — an old row's probabilities for a retired question are simply not read. `photo-collect stats` counts them out over the photos still in the library (`categories: portrait=8123 occasion=951 ...`) — exclusions keep their answers as the record of why they went out, but counting them would make one line describe both the keepers and the pile that isn't, right above a `placed:` line that counts only the keepers — and prints the exclusion list in force, so a run's rules and its results are never two different stories. Calibrate on a few hundred labeled photos before trusting the defaults: the model ships calibrated in general, not for your library, and `review_hi` is where a bad number bites — too low and keepers start landing in `exclude/`.

`photo-collect review` names the questions behind each decision — `exclude(blur)` is a keeper the model thought was a blurry mistake, `exclude(screenshot document)` is a screen capture of a receipt, objected to twice over — prints the number the decision actually turned on (`blur=0.82`, the strongest answer to a question you exclude, since a probability off a question nobody objected to would explain nothing), and lists the categories beside it. All three are derived from the stored answers every time they are printed, never recorded, so none of them can go stale when you change a rule. Occasionally the model answers a question with no number at all; that photo sits in `review` as `review(nature)` with no probability beside it, because there is no probability to print — the request failed on that one question, which is a different fact from a low score, and `nature` is not on the exclusion list so nothing about the photo's content was judged. `--decision exclude|review|keep|undecided` narrows the listing to one of them, which is how you get the confident discards on their own.

Sixteen reads cost more than three did, and llama.cpp sizes the KV prefix cache at 0 for decision models by default (`--cache-ram`), which means each question can re-prefill the image's tokens rather than riding the first question's prefill. Each question is its own prompt — the image plus that question — so what grows is the time, not the context you need from `-c`. If a run is slower than you expected, look at the server's cache before dropping questions.

Connection trouble, 429 and 5xx are retried up to three times per photo; a 4xx is our payload's fault and is not retried. Read and connect timeouts are set, so a stalled server costs a recorded error instead of parking a worker forever.

Two server-side details are worth confirming with one `curl` before a long run, because if either is wrong it fails *every* photo rather than a few: `/v1/systemone` reads label probabilities, so llama-server may need `--logprobs-mode raw_logprobs`, and we send `"state": null` with the image as the whole state — some checkpoints reject a null state.

## Known rough edges (v1)

- RAW orientation is read from EXIF and applied here; if a RAW ever comes out double-rotated, rawler is already applying it — remove the `apply_orientation` call in `decode.rs`. RAW support is off by default (`--features raw`); without it, every RAW source is found and recorded as `unsupported` before it is read, which is the one manifest status that describes the binary rather than the photo.
- HEIC rotation (clap/irot/imir) is applied by `zune-heic`; the EXIF date is read separately. Verify on a sample that iPhone photos come out upright exactly once. 10-bit HEIC is not supported (recorded as errors).
- Review-folder promotion is manual: move the file, the manifest keeps recording the model's original decision. `photo-collect review` lists everything waiting there, including photos converted by `--no-decide`.
- Timestamps still mix two bases: EXIF capture times are local, the file-mtime fallback is UTC, and neither the zone nor the difference is recorded anywhere. `taken_at` and the output filenames keep the clock each file arrived with, which is what you expect when you compare a name to the date on your camera — but it means one folder's names can be hours apart for photos taken minutes apart. The mix is resolved by *derivation*: `naming::offset` votes the library's skew out of the rows themselves, and is the only correct answer to "how off is this library's clock" — anything in the tool that buckets by capture time calls it rather than deriving the difference again, which is why nothing ships a timezone database and no column records what can be re-measured. What that costs is a reader outside the tool: a `sqlite3` query over `taken_at` has no such function to call, so comparing two such rows is still comparing two clocks. See the occasions section.
- Filenames that are not valid UTF-8 are skipped and reported, not ingested: rows are keyed by path text, and a lossy conversion would let two different files claim the same row.
- Which photo of a burst "wins" (and gets kept while the rest are recorded as duplicates) is whichever one a worker reached first, not the sharpest or the earliest shot.
- Rows written by the three-question build keep their decision and lose their probabilities: the `p_keep`/`p_sensitive`/`p_blur` columns are dropped on open, because numbers about questions nobody asks cannot answer "what is this a photo of". Such a photo shows a bare `keep` in `review` and no category in `stats` until `ingest --re-ask` asks it the set the build uses. The same applies to any question that is later renamed or retired: a `pet` row asked when the question was `wildlife` claims no `pet` until it is asked again.
- That migration runs the first time a new build opens an old manifest, and it is a one-way door: a binary from before it expects those columns and will not open the file afterwards. Copy `db.sqlite3` before the first run of a new build if you want the option of going back. It is cheap — the manifest is one file, and it holds provenance, not photos.
- Categories are descriptive only. Nothing routes a photo on the strength of being `food` or `urban`, so a wrong category costs you a bad query and never a photo — but it also means `stats` is only as good as the labels, and the labels are a small model's first guess at your life.
- Captions are the same problem in prose, and `photos.landmark` is the sharpest form of it: a place name in the `grep` output is a claim off a small model, not something the library knows. Nothing routes on either, so a wrong one costs you a bad line in a listing — but alt text is read aloud by a screen reader, which makes an invented detail worse here than anywhere else in the manifest. Read a dozen of your own before trusting the pass, and note that `grep` inherits the captioner's vocabulary: it cannot find a sandcastle that was captioned "a child digging in the sand".
- `grep` is a keyword scan. It is not called `search` because it does not match meaning, and every term has to appear, so one unlucky word in your query returns nothing rather than almost the right photos. Embeddings over `alt` are the fix and the open question (see `docs/plan-v4.md`).
- A session's name outlives the id it was written against if a later refresh regroups that afternoon under a new one. Nothing prunes those rows — deleting the only value in the database that no pass can recompute is the worse error, and an id that comes back brings its label with it — but until then the name is on no listing and counted nowhere. That query is the way to see them, and `occasions --session <NEW ID> --name "..."` is the way to move one:

  ```sh
  sqlite3 $XDG_STATE_HOME/photo-collect/db.sqlite3 \
    'SELECT occasion_id, name, datetime(confirmed_at, "localtime") FROM occasion_names'
  ```

  `confirmed_at` is when a human last wrote that name. No listing prints it and no filter uses it; its readers are `occasions.tsv`, which writes it out beside the photos so a label's provenance survives a lost manifest, and the query above. It is recorded because it costs nothing at the moment of the write and cannot be recovered afterwards: "was this agreed to last week or in 2024?" is otherwise unanswerable about a label.
- `--suggest` covers the page you were shown, which means the default is 30 sessions and `--limit` is what widens it. That is deliberate for a pass that costs a generation each, but it does mean a whole-library sweep is `--limit 10000` rather than a bare `--suggest`.

## Where the plans live

**No plan is in progress.** The four phases this tool has had are all shipped, and `docs/` holds the record of each; a new one starts at `PLAN.md` when there is something to plan.

`docs/plan-v4.md` is the most recent: "the seams". It changed no shape this tool has — it put a seam between the pipeline and the two models (`model.rs`'s `Judge` and `Writer`) so the decision path can be tested without a live server, made `status` a type (`manifest::Status`, over the same TEXT column) so the terminal and excluded rules are enforced by the compiler rather than by prose, wrapped a whole library in one scenario test, split the audit and the folder resolution out of `pipeline.rs` into `audit.rs` and `dirs.rs` — which also gave the library's layout one owner instead of two — and said the rules that were written twice (the library's clock offset, how a source is spelled in a record) once. What it carries rather than schedules is named there with the reason each thing waits: a stored answer is not yet a resume marker, the perceptual index's single lock until a library makes it measurable, faces, and embeddings over `alt`.

`docs/plan-v3.md` is the retired record of the third phase: "the files are the record". All six of its steps are shipped — the EXIF writer and the splicer that puts provenance into a finished JPEG without re-compressing it, the identity form a JPEG names its source in, `read_provenance` and the three answers it gives, the cluster pass that names a keeper's duplicates, the two generated records beside the photos, and the cascade that decides when a source can be skipped without being read. With them is `photo-collect rebuild`, which is the *test* of that claim rather than a way to recover from it: a library read back out of its own files is the same library, and the counts it prints are where a step above that has a bug. Faces, deferred from v2, obeys the same rule when it lands and nothing else waits for it.

`docs/plan-v1.md` and `docs/plan-v2.md` are the retired records of the first two phases — why the state machine is shaped the way it is, what the dedup rules are for, the resolved decisions and the things still worth verifying against a real library. `plan-v2.md` is also where the deferred faces step still lives. When they disagree, the code is right and the document needs fixing.
