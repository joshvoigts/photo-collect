# photo-collect — plan v1 (retired)

> What v1 is and why it is shaped this way: walk, convert, dedupe, decide, place, with
> sixteen category questions standing in for the original three. It shipped. The next phase —
> faces, occasions, descriptions — lives in `plan-v2.md`. Where this record and the code
> disagree, the code wins; it was kept current as the question set changed, including the
> `answers` column migration and `--re-ask`. That keeping-current stopped at v1, so the
> category table below is a frozen snapshot — and it adds up to the same fourteen
> categories today does while sharing only twelve of their names. `urban` and
> `architecture` are since one question, `buildings`, and `golden_hour` joined after the
> snapshot ([design](design.md#the-decision-model)).

One binary that walks a photo library, turns every new photo into a 2048px JPEG (oriented, EXIF stripped), dedupes by content and perceptual hash, asks d1-2B sixteen yes/no questions over `llama-server`'s `/v1/systemone` — which double as the library's categories — files keepers into a flat folder, exclusions into an exclude folder, and everything still undecided into a review folder. Incremental and resumable via a SQLite manifest. Originals are only ever read, never copied or modified, so the destination drive only ever holds the converted JPEGs.

Status: shipped. See README for usage. The open items at the bottom are the ones still worth verifying against a real library.

## Per-file state machine

Each file moves through one worker, start to finish. No cross-file channels, no shared mutable state except the dedup index (one mutex, test-and-insert under the same lock).

```
DISCOVERED -> DECODED -> PREPARED -> HASHED -> DEDUPED -> DECIDED -> PLACED
                                  |            |
                                  +-> DUP_EXACT (sha256 seen)
                                  +-> DUP_NEAR  (phash within threshold, policy "skip")
any stage -> ERROR (recorded, pipeline continues with next file)
```

- **DECODED**: format dispatch (see Crates). Output is RGB pixels.
- **PREPARED**: apply EXIF orientation, resize long side to 2048 (Lanczos3, never upscales). This is the canonical image everything downstream uses: hash and model both see the same pixels regardless of source format, so a JPEG and a CR2 of the same shot hash alike.
- **HASHED**: sha256 over the source bytes (exact-duplicate detection) + 64-bit pHash over the prepared pixels (near-duplicate detection).
- **DEDUPED**: exact dup -> recorded, skipped. Near dup -> recorded and skipped (default policy) or flagged and processed (`near = "keep"`).
- **DECIDED**: one `POST /v1/systemone` with sixteen `noul` questions — twelve subjects, two artifacts, two gates. Keep/review/exclude is derived from them rather than asked (see Decision model). Only reached for unique photos, so bursts and re-encodes cost zero model calls.
- **PLACED**: write JPEG to a `.part` file, rename into place, upsert the manifest row. A crash mid-write leaves no half-state; the `.part` files a killed run left behind are swept at the start of the next one.

## When a file fails

Three rules keep a bad run from costing photos:

- **Give the dedup slot back.** A photo reserves its sha256 and phash before the model call. If it then fails, both are removed from the in-memory index — otherwise the rest of its burst is recorded as a duplicate of a photo that was never placed, and "duplicate" is terminal, so one inference error would lose the whole burst permanently.
- **Never delete output up front.** The JPEG a previous ingest placed for that path is removed only after this attempt succeeds, and only if the new output has a different name. A share that blinks, or a server that is down, leaves the earlier keeper where it is.
- **Update the row, do not replace it.** A failure writes `status`, `error` and the current `(size, mtime)` and leaves the hashes, probabilities and `out_path` from the last success alone, so the file that survived is still described by the manifest.

An `--no-decide` run is not a failure but is handled the same way as one: it has no decision to record, so its output goes to `review/` rather than posing as a keeper, and any later run that has a model configured sees `decision IS NULL` on a placed row and finishes it. `unsupported` rows (HEIC without `heic`, any RAW without `raw`) are retried only once this build can actually read them, and a row that already holds a placed photo is never rewritten by a build that cannot read its format — a smaller binary is not a verdict on the photo.

## Why streaming works

- Files are processed one at a time per worker; nothing is ever bulk-copied. Memory is bounded by `workers x one decoded image` (a 24MP RAW is roughly 70-150MB in flight).
- The manifest is the rsync-like state: each row keys the source by `(path, size, mtime_ns)`. A rescan walks the tree and processes only files that are new or whose size/mtime changed. No rsync, no block checksums, because we re-decode and re-encode anyway.
- Files that disappeared from the source are marked `gone` in the manifest; outputs are never deleted automatically. Deletion tracking is skipped entirely if any directory was unreadable during the scan (an unmounted SMB share must never look like mass deletion). Several source roots are one library — one dedup index, one `(path, size, mtime_ns)` key space, gone-marking per root — and a root that is missing is skipped with a warning rather than aborting the run or marking its rows gone, so a sleeping drive does not stop the others. The same goes for a root that exists but yields no photos at all — an unmounted mountpoint reads as an empty folder, and an empty folder is not evidence that a drive was emptied — so only roots the walk found photos under may retire rows. A root nested inside another is dropped, so overlapping roots do not walk the same files twice.

## Dedup

Two hashes, both cheap, both stored:

| Hash | Computed over | Catches | Policy |
| --- | --- | --- | --- |
| sha256 | source bytes | byte-identical copies | skip, record |
| pHash (64-bit) | prepared pixels (grayscale, 32x32, DCT, low-freq median threshold) | bursts, re-encodes, same shot as JPEG and RAW | skip or flag, per config; default skip at Hamming <= 6 |

Comparison is brute force: XOR + popcount against every stored hash. At 75k photos that's a few seconds of CPU across the entire run — no index structure needed until roughly 500k entries, at which point a BK-tree or prefix bucketing is a drop-in change.

Every near-duplicate records its nearest neighbor's distance and path in the manifest, so threshold tuning later is a SQL query over stored data, not a re-hash of 75k files.

## File naming

`YYYYMMDD-HHMMSS_phash8.jpg`, e.g. `20240714-143022_a1b2c3d4.jpg`.

- Date comes from EXIF `DateTimeOriginal` (falling back to `DateTime`, then file mtime).
- Not phash-only: near-duplicates hash differently by design, so a phash name doesn't actually dedupe anything, and a folder of hex names is useless to a human. The date sorts the flat folder chronologically; the 8-hex phash suffix is a visible dedup handle and collision-free at this scale.
- Provenance (original path, format, taken date, probabilities, decision) lives in the manifest, not the filename.

## Decision model

One request per unique photo, sixteen `noul` questions with `criteria` pinning down what yes/no mean. Two roles, which are ours and not the model's:

| role | ids | a yes means |
| --- | --- | --- |
| **category** (14) | `portrait`, `child`, `selfie`, `pet`, `nature`, `urban`, `architecture`, `vehicle`, `occasion`, `sports`, `food`, `art`, `screenshot`, `document` | metadata: one of the categories a human browses by |
| **condition** (2) | `blur`, `sensitive` | a judgement about the photo rather than about what is in it, so it is never listed as a category |

Every question must be answerable from the frame alone by someone who has never met the photographer. That rule is what shaped the list: no `travel`, because the same beach is a holiday or a Tuesday and only the photographer knows which; `occasion` about a celebration being *visible* (cake and candles, decorations, a gown, a stage, medals) rather than about the photo having been taken at one; `pet` kept separate from `nature`, whose criteria take in wild animals; `vehicle` added because a car, boat or plane otherwise has no question at all. Where a fact is not in the frame it is not a question — the rest of an occasion is derived from capture times instead (see `plan-v2.md`).

Response is `P(true)` per question, zero generated tokens, one read per question. No question answers "keep"; the decision reads only the questions you excluded on, all config-driven:

- `[model] exclude_categories`, default `blur`, `sensitive`, `document`, `screenshot`; a typo fails at startup naming the known questions, because a question that does not exist would exclude nothing, quietly
- strongest answer to a listed question past `review_hi` -> **exclude**
- in the band `[review_lo, review_hi]` (`[0.35, 0.65]`), or any probability not a number -> **review**
- under `review_lo`, or nothing on the list at all -> **keep**
- **keep** -> `final/` (the flat folder); **exclude** -> `exclude/`; **review** and undecided -> `review/`

Nothing is excluded for being unrecognised. An earlier draft of this rule took the *strongest* category as the photo's keep value and discarded anything whose best answer fell short, which made the decision turn on which of `child`, `occasion` and `food` scored highest and — worse — threw out photos for gaps in the question set. Which answers are bad is a fact about the operator's library, so it is a list in the config; `[model] category_min` (default 0.5, and the old `keep_threshold` under a serde alias) is now only the floor at which an answer counts as a category.

Sixteen independent Bernoullis rather than one multiple-choice `choice` over the same labels because a `choice`'s options are softmaxed against each other: a child's birthday party would have to be *either* `child` or `occasion`, and the rest of the answer would be discarded. `llama-server` supports both — the endpoint labels a `choice`'s options A-Z, `lfm2-d1` allows 255 options and images — so this is a deliberate choice, not a limitation.

`exclude/` is out of the library, whoever decided: the model's confident exclusions and any photo a human vetoes. The `decision` column still says which of the two it was. `review/` therefore holds only open questions, and every reason is derived from the stored probabilities rather than recorded — `photo-collect review` prints `exclude(blur)` from the stored `blur` answer, and everything the model objected to at once when there was more than one thing.

Before the model is asked, a size floor catches thumbnails and web-sized copies: a photo whose long side is under `[output].min_long_side` goes straight to `exclude/` with no `decision` and `too small: WxH` in `error`. Judged on the original, before the resize, so nothing big is ever called small. It also stays out of the perceptual index — a full-size copy of the same shot must not be turned away as a duplicate of a photo that was never kept.

All sixteen probabilities are stored per photo, so re-thresholding after calibration is a manifest query, not a model re-run. Changing the questions themselves is not: that is what `ingest --re-ask` is for, and it deliberately skips exclusions and duplicates, whose files may have been deleted on purpose.

## Manifest (SQLite, `rusqlite` bundled)

Location: `$XDG_STATE_HOME/photo-collect/db.sqlite3` (app-prefixed so a generic `db.sqlite3` cannot collide with other apps).

```sql
CREATE TABLE photos (
  id INTEGER PRIMARY KEY,
  src_path TEXT NOT NULL UNIQUE,
  size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL,
  sha256 TEXT, phash TEXT, format TEXT, taken_at TEXT,
  status TEXT NOT NULL,        -- placed | dup_exact | dup_near | unsupported | error | gone | excluded
  decision TEXT,               -- keep | review | exclude
  answers TEXT,                -- JSON {question: P(true)}, one entry per question
  near_of TEXT, near_dist INTEGER,
  out_path TEXT, out_bytes INTEGER NOT NULL DEFAULT 0,
  error TEXT, ingested_at INTEGER NOT NULL
);
```

`near_of` doubles as "duplicates this path" for exact duplicates; `near_dist` is only set for near-duplicates, which is what `stats` counts as flagged. `out_bytes` is the size of the JPEG we wrote, kept separate from `size` (the original) so `stats` can report how much space the output actually takes.

`answers` is the probabilities and nothing else (plus `null` where a question came back with no number, which is what keeps a review explainable after the run that raised it): no `category` column, because the categories are those probabilities read at `category_min` (see Decision model), and one definition of a category cannot drift from the other. It is a map rather than one column per question so that changing the question set is a code change, not a migration: an old row's value for a retired question is simply not read, and a new question appears in `stats` the moment the code asks for it. Migrations run on open, and an older database gets `answers` added and its `p_keep`/`p_sensitive`/`p_blur` dropped — three numbers about questions nobody asks cannot answer what a photo is of, while the `decision` beside them, which says where the JPEG belongs, survives untouched. Because those columns are dropped rather than ignored the migration is one-way: an older binary will not open the file afterwards.


## Configuration

`xdg` crate. Config: `$XDG_CONFIG_HOME/photo-collect/config.toml` (written by `photo-collect init`, all keys commented with the operator's actual paths). State: `$XDG_STATE_HOME/photo-collect/db.sqlite3`. CLI flags (`--source`, `--final`, `--review`, `--server`, `--model`, `--workers`) override the file. Unknown config keys are rejected so typos surface immediately.

Keys: `[paths] sources/final/review/exclude/errors`, `[model] url/name/exclude_categories/review_lo/review_hi/category_min`, `[dedup] near/near_threshold`, `[output] long_side/quality`, `[workers] count`. `sources` is a list, and still accepts the old single `source = "..."` string so an existing config keeps working; `category_min` still accepts the old `keep_threshold` spelling.

## Crates (all pure Rust, single binary, no system dependencies)

| Role | Crate | Notes |
| --- | --- | --- |
| CLI | `clap` (derive) | subcommands: init, ingest, stats, review |
| JPEG/PNG/TIFF | `image` 0.25 | decodes JPEG via `zune-jpeg` internally (same zune family as `zune-heic`); covers JPEG/PNG/TIFF, which the standalone zune decoders don't; JPEG encode q92; EXIF is not written to output, so stripping is the default |
| RAW: CR2, NEF, DNG, ARW, ... | `rawler` (feature `raw`, **off** by default) | full pipeline: demosaic, WB, camera->sRGB matrix, sRGB gamma; `RawDevelop` → 16-bit sRGB, narrowed to u8. Pure Rust, LGPL-2.1, active (dnglab lineage). Off by default because it is a heavy dependency and copyleft — enable with `--features raw` |
| HEIC/HEIF | `zune-heic` (feature `heic`, on by default) | MIT/Apache/Zlib, bit-identical to libheif, no C deps; applies clap/irot/imir rotation; 8-bit only (10-bit rejected). Software decoder forced (not macOS VideoToolbox) for cross-platform determinism. HEVC patents are why `--no-default-features` exists |
| Resize | `image::imageops::resize` | Lanczos3; `fast_image_resize` dropped for v1 simplicity (decode dominates), swap in later if needed |
| EXIF orientation/date | `kamadak-exif` | JPEG APP1, TIFF-based RAW, and HEIF; HEIC rotation comes from the decoder's transform pass, so only its date is read |
| Orientation math | hand-rolled | explicit rotate/flip on the pixel buffer, unit-tested on a 2x2 image |
| Manifest | `rusqlite` (`bundled`) | SQLite compiled in, WAL mode, one connection behind a mutex |
| HTTP | `ureq` (json feature) | blocking, one request per worker |
| pHash | hand-rolled | ~60 lines: luma, 32x32, DCT-II, median threshold |
| Hashing | `sha2`, `base64` | |
| Config | `serde` + `toml` + `xdg` | |

## Concurrency

`N` worker threads (default `available_parallelism`), each running the full per-file pipeline. HTTP concurrency equals worker count — decode dominates, and the model's single forward pass is fast, so there's no benefit to separating decode and network stages yet. The dedup index is one mutex held only for the test-and-insert.

## Resolved decisions

1. Runs on macOS and Linux; source, final, review, and exclude folders all configurable via config file and CLI flags.
2. Near-dup policy: default `skip` (keep first of a burst, record the rest, nothing deleted); `keep` available as config.
3. Review workflow: manual file moves for MVP; no `promote` command yet.
4. Layout: `final/` flat keepers + `review/` + `exclude/` + SQLite manifest under XDG state.
5. No CR3/X-Trans support needed.
6. HEIC behind a cargo feature — on by default since the library needs it; `--no-default-features` for builds that get distributed.
7. RAW behind a cargo feature — **off** by default (`--features raw`) using `rawler` (pure Rust, LGPL-2.1, active, the dnglab lineage). Off by default because it is a heavy dependency and copyleft; the default build stays pure Rust, static, and license-clean.
8. Categories are the answers, not a taxonomy: independent `noul` questions rather than one multiple-choice `choice`, and no separate category column — they are the stored probabilities read at `category_min`, so they cannot drift from the decision.
9. A question is only asked if it can be answered from the frame alone by someone who has never met the photographer. Biography-dependent ideas (`travel`, "which photos belong to the wedding") are either dropped or derived from state; they never become questions.
10. `pet` stays its own category rather than folding into `nature`: it is the one animal category a family library actually browses, and `nature` takes the wild ones.
11. Exclusion is a configured list (`[model] exclude_categories`), not a keeper score. Nothing is thrown out for being unrecognised, and only the listed questions are read when a photo is decided.

## Open items / to verify against real files

- Model server, before any long run: confirm with one `curl` that `/v1/systemone` accepts `"state": null` with the image as the only state (the spec rejects a null state for models that require instructions), and whether serving needs `--logprobs-mode raw_logprobs`. Either problem fails every photo rather than a few, so it is worth checking against the live server, not the docs. Confirmed the hard way: llama-server's OpenAI-compatible layer also rejects a request whose body has no `model`, with a bare 400 — hence `[model] name`.
- RAW orientation: we apply EXIF orientation ourselves; verify rawler doesn't also apply it (double-rotation would show up immediately on a sample).
- `exif` crate reading orientation/date from JPEG APP1 in practice.
- HEIC rotation is applied solely by `zune-heic`'s transform pass (clap/irot/imir); the EXIF date is read separately. Verify on a sample that iPhone photos come out upright exactly once. 10-bit HEIC is rejected (recorded as errors) — revisit if the library holds 10-bit content.
- Calibration sample run: ~400 labeled photos to set the band and the exclusion list before the full 75k pass. With sixteen questions the sample also has to be read by category: a question nobody labels is a number nobody can sanity-check, and `review_hi` is where a bad value bites — too low and keepers start turning up in `exclude/`.
- One read per question, one `curl` and one stopwatch: same checks as the first item, plus whether the run's cost is dominated by re-prefilling the image for every question. llama.cpp sizes the KV prefix cache at 0 for decision models by default (`--cache-ram`), so the last question may pay for the image again; time three questions against sixteen on the same sample before trimming the question set over a perception of slowness.
- Listing by category (`photo-collect find urban`, or `review --category child`) is not built: `stats` tallies the categories and `review` prints them per photo, which covers reading them, not searching them. A SQL-side filter means `json_each(answers)` — worth checking the bundled SQLite exposes it before designing around it.
- Review contact-sheet generator (HTML grid with probabilities) — next after the first real run.

## Out of scope for v1

Video, deleting anything, writing back to originals, live camera/phone ingest, GUI, automatic promotion out of `review/`. Faces, occasions and descriptions were judged out of scope for v1 and became the next phase: see `plan-v2.md`.
