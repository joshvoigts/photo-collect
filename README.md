# photo-collect

One binary that turns a sprawling photo library into a curated flat folder. It walks one or more source trees, converts every new photo to a 2048px JPEG (oriented, EXIF stripped), deduplicates by content and perceptual hash, asks a local decision model ([d1-2B](https://huggingface.co/LiquidAI/d1-2B) via llama-server's `/v1/systemone`) sixteen yes/no questions about what the photo is of, and files keepers into a flat folder, exclusions into an exclude folder, everything it could not call into a review folder, and anything that fails into an errors folder. Those answers are also the library's categories, kept in the manifest as metadata. Originals are only ever read, never copied or modified, so the destination only holds the converted JPEGs.

Runs on macOS and Linux. No runtime system dependencies — SQLite is compiled in. Building needs a C compiler for that bundled SQLite.

## Build

```sh
cargo build --release                        # JPEG, PNG, TIFF, RAW, HEIC
cargo build --release --no-default-features  # without HEIC support
```

HEIC/HEIF decoding is on by default (the library needs it), using `zune-heic` — a pure-Rust decoder whose output is bit-identical to libheif. HEVC *patents* are unsettled, so build with `--no-default-features` if you hand the binary to anyone else; without the feature, HEIC files are recorded as `unsupported` in the manifest and skipped. Rebuild with the feature and the next `ingest` picks those files up on its own. Note: `zune-heic` decodes 8-bit HEIC only (10-bit images are rejected and recorded as errors), and the software decoder is forced so output is deterministic across machines.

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
```

Every path can be overridden per-run with `--source`, `--final`, `--review`, `--exclude`, `--errors`, `--server`, `--model`. The base URL is enough for `[model].url`; a pasted trailing `/v1` is accepted rather than doubled into `/v1/v1/systemone`, which 404s every photo.

`sources` takes as many roots as you have drives, shares, or import folders, and they are one library: dedup is global, so the same photo sitting on two of them is a duplicate like any other copy. Repeat `--source` to override the list from the CLI. A root nested inside another is walked once — name `/photos` and `/photos/2024` and 2024's files are not scanned twice. A root that could not be scanned is skipped with a warning and its rows are left alone, so the drives that *are* mounted still get ingested and nothing is recorded as deleted. That covers a root that is not there (an unmounted share, a sleeping USB drive) and one that is there but empty (a mountpoint with nothing mounted on it) — an empty root is not evidence that you deleted the drive. The run's summary line grows a `sources skipped 1` tail when it happened.

## Run

```sh
photo-collect ingest --dry-run    # what would be processed?
photo-collect ingest              # convert, dedupe, decide, place
photo-collect stats               # manifest counts, including categories
photo-collect check               # audit the manifest against the files on disk
photo-collect review              # what is in the review folder, with the questions behind each
photo-collect occasions           # the days the capture times already spell
```

The manifest lives at `$XDG_STATE_HOME/photo-collect/db.sqlite3`. It keys every source file by `(path, size, mtime)`, so re-running `ingest` only processes what is new or changed. Killing the run and starting it again resumes where it left off, and `.part` files from a killed run are cleared on the next one.

`--no-decide` converts and dedupes without touching the model. Since nothing was decided, the JPEGs land in the **review** folder, never in `final/` — a later `ingest` with `[model].url` set recognises them as still undecided and finishes them. That means a decision pass re-encodes those files, so it is cheaper to have the server running from the start.

`--re-ask` asks the model again about photos it already decided, and overwrites what it said. It exists because the answers are the whole record of why a photo is in the library: change the questions, or retune a threshold against a labeled sample, and a library ingested under the old settings is described by numbers nobody asked for any more. It re-encodes those photos, and it deliberately does not touch exclusions or duplicates — an excluded photo's JPEG may have been deleted on purpose, and re-creating it would undo a decision the folder is keeping. That is worth knowing when you edit `exclude_categories`: taking `document` off the list changes what happens to the *next* receipt, not the four hundred already in `exclude/`, and `stats` will look entirely unimpressed. The way to retrieve those is to move them back to `review/`, which is the gesture below. (`--re-ask` and `--no-decide` together is refused: one flag says ask again, the other says never ask, and letting the second win would rewrite every row in the library with no decision and no answers.)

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

Moves are read at the start of the next `ingest`, before it works out what to process, and the model's probabilities are left untouched — a `decision` that disagrees with the answers behind it is how you see where you overruled it. The gestures are reversible: `final → review` sends a keeper back to the queue, and `exclude → review` un-decides the row, so the next run asks the model about a photo you disagreed with.

Two rules that follow from this:

- **Deleting means "lost" unless the photo is in `exclude/`.** A deleted output elsewhere is re-created on the next run, because the manifest cannot tell a mistake from a tidy-up. In `exclude/` it stays deleted, which is what makes emptying that folder the way to confirm an exclusion.
- **An exclusion outlives its file.** It is a decision about the contents, so `exclude/` can be emptied to reclaim space and the rows stay `excluded`; deleting the original does not undo it either.

`photo-collect check` compares the two without changing anything: folder moves it would apply, rows whose JPEG is in no folder (ingest re-creates those), and files in the output folders with no row behind them. It exits non-zero if it found any of them, so it works from a script or a cron job. `ingest` applies the same reconciliation itself and prints `folders: accept 4 · exclude 11 · reopen 0` when it did.

## How photos are named

`20240714-143022_a1b2c3d4.jpg` — EXIF capture date (file mtime as fallback), plus the first 32 bits of the perceptual hash. Names sort chronologically, and the hash suffix is a visible dedup handle. Two near-identical photos taken in the same second can want the same name, so a taken name becomes `-2`, `-3`, and so on rather than overwriting. Full provenance (original path, format, hashes, probabilities, decision) lives in the manifest.

## Occasions: the days the capture times already spell

The `occasion` question asks whether a celebration is *visible* — cake, decorations, a stage. It cannot tell you which photos are from the party, and no question can: that fact is in none of the four hundred frames, it is in the fact that they came off one camera between one lunch and one dinner. So it is derived instead of asked.

An **occasion** is a run of placed photos whose capture times have no gap longer than `[occasions].gap_hours` (default 4) and number at least `[occasions].min_photos` (default 5). Everything else is an ordinary Tuesday and belongs to no session. A session's id is its first photo's own timestamp — `20240615-180000` — spelled exactly the way the JPEGs were named, so an id and the files under it read alike, and the `18:00→21:10` on the line starts where the id says it starts. That span is read on the id's clock and only the id's clock: a session can hold a photo whose name came off the other one — a scan, a file a restore redated — and that photo is listed by name without stretching the evening.

It lands in one column, `photos.occasion_id`. Not a category (it never appears in the `stats` tally), not a folder, not an album tree — and there is no sessions table either, because `GROUP BY occasion_id` is the listing.

```sh
photo-collect occasions                              # the newest 30 sessions
photo-collect occasions --since 2024-06-15 --limit 200
photo-collect occasions --refresh                    # recompute, then list
```

```
20240615-180000    312 photos  18:00→21:10        portrait,occasion,food  20240615-180000_a1b2c3d4.jpg .. 20240615-211012_9f8e7d6c.jpg
20240609-120233     18 photos  12:02→13:05        nature,pet              20240609-120233_5c3d2e1f.jpg .. 20240609-130510_77aa00bb.jpg
20240518-090012      6 photos  09:00→09:31        architecture,urban      20240518-090012_11ef22ab.jpg, 20240518-090741_33cd44ef.jpg, …

412 sessions · 30112 of 33480 placed photos grouped · gap 4h · min 5 photos
```

The categories on a line are the same tally `stats` reads out of the stored answers, over that session's rows — so a session whose photos have not been asked yet shows no categories rather than invented ones. `--since` takes a prefix (`2024`, `202406`, `2024-06-15`) and matches on the date the session *started*: a session is a day-scale thing, so a time of day is dropped rather than turned into a filter that quietly matches nothing. The footer's two counts are the number to watch: photos that join no session are the ones whose timestamps disagree with each other, or that really were a quiet week.

**Nothing is decided by it.** No photo changes folder, category, or decision because of the session it landed in. A session is metadata, and the only way to move a photo between sessions is the one you already have: move the file. That is what keeps this step cheap to undo, and cheap to change your mind about — both numbers are config, and the value is recomputable.

The grouping is recomputed from `taken_at` at the end of every `ingest`, and on demand with `--refresh`: one pass over the placed rows, milliseconds at library size. It writes only the rows whose id actually changed, so a run that found nothing new does not rewrite the table. Hand moves are picked up by the next pass — a JPEG dragged into `exclude/` leaves its session and stops counting toward `min_photos` (so a session can dissolve below the threshold once someone starts vetting it), and one dragged back rejoins.

**The timezone problem, solved by derivation.** EXIF stamps are local and the mtime fallback is UTC, so a folder that mixes the two reads as two different afternoons. Nothing needs configuring: recomputing the fallback for a row returns exactly its stored `taken_at` when that row came from the fallback rather than from EXIF, which is how a row says which clock it used; the library's offset is then the most common difference between the EXIF stamps and their `mtime_ns`, bucketed to the nearest quarter hour so every real zone is representable and a few seconds of shutter-to-write drift is noise. `--refresh` reports it when it is not zero: `exif offset +05:00 from 30112 photos`. No timezone database, no config key, no column recording what can be measured.

Two honest edges. A photo with **no** EXIF is positioned by its mtime and nothing else, so if a copy or a restore rewrote that mtime it lands on the day it was copied and drops out as the singleton it now looks like — the honest answer to a photo that no longer knows when it was taken. A photo *with* EXIF is unaffected: its own stamp places it, and one rewritten mtime is one lost vote rather than a moved library. Second, a library photographed in two zones gets the majority's offset, so the minority's photos shift as a block: each stretch stays internally consistent and it is the boundaries that move, which is the failure a human notices and fixes by moving a file. Daylight savings is the same arithmetic an hour wide, and unlike two zones it reaches almost every library: half a year's EXIF stamps sit an hour from the offset the rest of the library voted for. It costs little because a whole season moves together, so sessions stay whole — the hour only shows where a photo with no EXIF happens to sit within an hour of a gap limit, and it takes that to split an evening or merge two.

Naming a session is the last step, and it waits on the description pass too (see `PLAN.md`): a label cannot live on the row, because it would repeat once per photo and drift the moment one was re-labelled.

## Dedup

- **Exact duplicates** (identical sha256) are always skipped and recorded.
- **Near-duplicates** (perceptual hash within `near_threshold`, default Hamming 6 of 64) cover bursts, re-encodes, and the same shot stored as JPEG and RAW. Default policy `near = "skip"` keeps the first photo and records the rest; `near = "keep"` processes everything and flags near-duplicates in the manifest. Nothing is ever deleted — duplicates are queryable rows.

Duplicates are skipped before the model call, so bursts cost zero inference.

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

- RAW orientation is read from EXIF and applied here; if a RAW ever comes out double-rotated, rawler is already applying it — remove the `apply_orientation` call in `decode.rs`. RAW support is off by default (`--features raw`); without it, RAW files are discovered but recorded as errors.
- HEIC rotation (clap/irot/imir) is applied by `zune-heic`; the EXIF date is read separately. Verify on a sample that iPhone photos come out upright exactly once. 10-bit HEIC is not supported (recorded as errors).
- Review-folder promotion is manual: move the file, the manifest keeps recording the model's original decision. `photo-collect review` lists everything waiting there, including photos converted by `--no-decide`.
- Timestamps still mix two bases: EXIF capture times are local, the file-mtime fallback is UTC, and neither the zone nor the difference is recorded anywhere. `taken_at` and the output filenames keep the clock each file arrived with, which is what you expect when you compare a name to the date on your camera — but it means one folder's names can be hours apart for photos taken minutes apart. Occasions is where the mix has to be resolved, and it resolves it by deriving the library's offset from the rows rather than shipping timezone data (see the occasions section). Anything *else* that buckets by capture time still has to do that work itself, `sqlite3` queries over `taken_at` included.
- Filenames that are not valid UTF-8 are skipped and reported, not ingested: rows are keyed by path text, and a lossy conversion would let two different files claim the same row.
- Which photo of a burst "wins" (and gets kept while the rest are recorded as duplicates) is whichever one a worker reached first, not the sharpest or the earliest shot.
- Rows written by the three-question build keep their decision and lose their probabilities: the `p_keep`/`p_sensitive`/`p_blur` columns are dropped on open, because numbers about questions nobody asks cannot answer "what is this a photo of". Such a photo shows a bare `keep` in `review` and no category in `stats` until `ingest --re-ask` asks it the set the build uses. The same applies to any question that is later renamed or retired: a `pet` row asked when the question was `wildlife` claims no `pet` until it is asked again.
- That migration runs the first time a new build opens an old manifest, and it is a one-way door: a binary from before it expects those columns and will not open the file afterwards. Copy `db.sqlite3` before the first run of a new build if you want the option of going back. It is cheap — the manifest is one file, and it holds provenance, not photos.
- Categories are descriptive only. Nothing routes a photo on the strength of being `food` or `urban`, so a wrong category costs you a bad query and never a photo — but it also means `stats` is only as good as the labels, and the labels are a small model's first guess at your life.

## Where the plans live

`PLAN.md` is the current plan. Occasions is shipped (step 2: `photos.occasion_id`, `photo-collect occasions`); what is left is descriptions, and naming, which needs descriptions as well as occasions — plus faces, which nothing else waits for and which can go first, last, or not at all. `docs/plan-v1.md` is the retired record of the first phase — why the state machine is shaped the way it is, what the dedup rules are for, the resolved decisions and the things still worth verifying against a real library. When they disagree, the code is right and the document needs fixing.
