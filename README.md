# photo-collect

One binary that turns a sprawling photo library into a curated flat folder. It walks one or more source trees, converts every new photo to a 2048px JPEG (oriented, EXIF stripped), deduplicates by content and perceptual hash, asks a local decision model ([d1-2B](https://huggingface.co/LiquidAI/d1-2B) via llama-server's `/v1/systemone`) three yes/no questions, and files keepers into a flat folder, exclusions into an exclude folder, everything it could not call into a review folder, and anything that fails into an errors folder. Originals are only ever read, never copied or modified, so the destination only holds the converted JPEGs.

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
```

Every path can be overridden per-run with `--source`, `--final`, `--review`, `--exclude`, `--errors`, `--server`, `--model`. The base URL is enough for `[model].url`; a pasted trailing `/v1` is accepted rather than doubled into `/v1/v1/systemone`, which 404s every photo.

`sources` takes as many roots as you have drives, shares, or import folders, and they are one library: dedup is global, so the same photo sitting on two of them is a duplicate like any other copy. Repeat `--source` to override the list from the CLI. A root nested inside another is walked once — name `/photos` and `/photos/2024` and 2024's files are not scanned twice. A root that could not be scanned is skipped with a warning and its rows are left alone, so the drives that *are* mounted still get ingested and nothing is recorded as deleted. That covers a root that is not there (an unmounted share, a sleeping USB drive) and one that is there but empty (a mountpoint with nothing mounted on it) — an empty root is not evidence that you deleted the drive. The run's summary line grows a `sources skipped 1` tail when it happened.

## Run

```sh
photo-collect ingest --dry-run    # what would be processed?
photo-collect ingest              # convert, dedupe, decide, place
photo-collect stats               # manifest counts
photo-collect check               # audit the manifest against the files on disk
photo-collect review              # what is in the review folder, with the question behind each
```

The manifest lives at `$XDG_STATE_HOME/photo-collect/db.sqlite3`. It keys every source file by `(path, size, mtime)`, so re-running `ingest` only processes what is new or changed. Killing the run and starting it again resumes where it left off, and `.part` files from a killed run are cleared on the next one.

`--no-decide` converts and dedupes without touching the model. Since nothing was decided, the JPEGs land in the **review** folder, never in `final/` — a later `ingest` with `[model].url` set recognises them as still undecided and finishes them. That means a decision pass re-encodes those files, so it is cheaper to have the server running from the start.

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

Moves are read at the start of the next `ingest`, before it works out what to process, and the model's probabilities are left untouched — `decision` and `p_keep` disagreeing is how you see where you overruled it. The gestures are reversible: `final → review` sends a keeper back to the queue, and `exclude → review` un-decides the row, so the next run asks the model about a photo you disagreed with.

Two rules that follow from this:

- **Deleting means "lost" unless the photo is in `exclude/`.** A deleted output elsewhere is re-created on the next run, because the manifest cannot tell a mistake from a tidy-up. In `exclude/` it stays deleted, which is what makes emptying that folder the way to confirm an exclusion.
- **An exclusion outlives its file.** It is a decision about the contents, so `exclude/` can be emptied to reclaim space and the rows stay `excluded`; deleting the original does not undo it either.

`photo-collect check` compares the two without changing anything: folder moves it would apply, rows whose JPEG is in no folder (ingest re-creates those), and files in the output folders with no row behind them. It exits non-zero if it found any of them, so it works from a script or a cron job. `ingest` applies the same reconciliation itself and prints `folders: accept 4 · exclude 11 · reopen 0` when it did.

## How photos are named

`20240714-143022_a1b2c3d4.jpg` — EXIF capture date (file mtime as fallback), plus the first 32 bits of the perceptual hash. Names sort chronologically, and the hash suffix is a visible dedup handle. Two near-identical photos taken in the same second can want the same name, so a taken name becomes `-2`, `-3`, and so on rather than overwriting. Full provenance (original path, format, hashes, probabilities, decision) lives in the manifest.

## Dedup

- **Exact duplicates** (identical sha256) are always skipped and recorded.
- **Near-duplicates** (perceptual hash within `near_threshold`, default Hamming 6 of 64) cover bursts, re-encodes, and the same shot stored as JPEG and RAW. Default policy `near = "skip"` keeps the first photo and records the rest; `near = "keep"` processes everything and flags near-duplicates in the manifest. Nothing is ever deleted — duplicates are queryable rows.

Duplicates are skipped before the model call, so bursts cost zero inference.

## The decision model

One request per unique photo, three `noul` questions (keep / sensitive / blur), each answered with a calibrated P(true) in a single forward pass. Any probability inside `[review_lo, review_hi]` (default 0.35-0.65) sends the photo to the review folder for a human; otherwise the 0.5 threshold decides. All three probabilities are stored per photo, so tuning thresholds later is a manifest query, not a re-run. Calibrate on a few hundred labeled photos before trusting the defaults — the model ships calibrated in general, not for your library.

`photo-collect review` names the question behind each decision — `exclude(blur)` is a keeper the model thought was a blurry mistake, `review(blur)` is one where the blur answer landed in the band. The label is derived from the stored probabilities every time it is printed, never recorded, so it cannot go stale if you change a threshold. `--decision exclude|review|keep|undecided` narrows the listing to one of them, which is how you get the confident discards on their own.

Connection trouble, 429 and 5xx are retried up to three times per photo; a 4xx is our payload's fault and is not retried. Read and connect timeouts are set, so a stalled server costs a recorded error instead of parking a worker forever.

Two server-side details are worth confirming with one `curl` before a long run, because if either is wrong it fails *every* photo rather than a few: `/v1/systemone` reads label probabilities, so llama-server may need `--logprobs-mode raw_logprobs`, and we send `"state": null` with the image as the whole state — some checkpoints reject a null state.

## Known rough edges (v1)

- RAW orientation is read from EXIF and applied here; if a RAW ever comes out double-rotated, rawler is already applying it — remove the `apply_orientation` call in `decode.rs`. RAW support is off by default (`--features raw`); without it, RAW files are discovered but recorded as errors.
- HEIC rotation (clap/irot/imir) is applied by `zune-heic`; the EXIF date is read separately. Verify on a sample that iPhone photos come out upright exactly once. 10-bit HEIC is not supported (recorded as errors).
- Review-folder promotion is manual: move the file, the manifest keeps recording the model's original decision. `photo-collect review` lists everything waiting there, including photos converted by `--no-decide`.
- Timestamps mix two bases: EXIF capture times are local, the file-mtime fallback is UTC. In one folder, photos with and without EXIF sit offset from each other by the timezone. Fixing it properly means shipping timezone data, which is not worth it for v1.
- Filenames that are not valid UTF-8 are skipped and reported, not ingested: rows are keyed by path text, and a lossy conversion would let two different files claim the same row.
- Which photo of a burst "wins" (and gets kept while the rest are recorded as duplicates) is whichever one a worker reached first, not the sharpest or the earliest shot.
