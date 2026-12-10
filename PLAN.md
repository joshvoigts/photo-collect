# photo-collect — plan

One binary that walks a photo library, turns every new photo into a 2048px JPEG (oriented, EXIF stripped), dedupes by content and perceptual hash, asks d1-2B three yes/no questions over `llama-server`'s `/v1/systemone`, files keepers into a flat folder, exclusions into an exclude folder, and everything still undecided into a review folder. Incremental and resumable via a SQLite manifest. Originals are only ever read, never copied or modified, so the destination drive only ever holds the converted JPEGs.

Status: scaffolded and compiling; see README for usage. Open items at the bottom.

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
- **DECIDED**: one `POST /v1/systemone` with three `noul` questions. Only reached for unique photos, so bursts and re-encodes cost zero model calls.
- **PLACED**: write JPEG to a `.part` file, rename into place, upsert the manifest row. A crash mid-write leaves no half-state; the `.part` files a killed run left behind are swept at the start of the next one.

## When a file fails

Three rules keep a bad run from costing photos:

- **Give the dedup slot back.** A photo reserves its sha256 and phash before the model call. If it then fails, both are removed from the in-memory index — otherwise the rest of its burst is recorded as a duplicate of a photo that was never placed, and "duplicate" is terminal, so one inference error would lose the whole burst permanently.
- **Never delete output up front.** The JPEG a previous ingest placed for that path is removed only after this attempt succeeds, and only if the new output has a different name. A share that blinks, or a server that is down, leaves the earlier keeper where it is.
- **Update the row, do not replace it.** A failure writes `status`, `error` and the current `(size, mtime)` and leaves the hashes, probabilities and `out_path` from the last success alone, so the file that survived is still described by the manifest.

An `--no-decide` run is not a failure but is handled the same way as one: it has no decision to record, so its output goes to `review/` rather than posing as a keeper, and any later run that has a model configured sees `decision IS NULL` on a placed row and finishes it. `unsupported` rows (HEIC without the feature) are retried only once this build can actually read them.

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

One request per unique photo, three `noul` questions with `criteria` pinning down what yes/no mean:

| id | question | yes means |
| --- | --- | --- |
| `keep` | intentionally taken photograph of people, nature, wildlife, or art? | keeper |
| `sensitive` | nudity, embarrassing candid, or readable PII (plate, document, screen, address)? | exclude |
| `blur` | ruined by accidental blur, to the point that what it shows is not recognizable? | exclude |

Response is `P(true)` per question, zero generated tokens, one forward pass. Decision rule, all thresholds CLI/configurable:

- any probability in the review band `[0.35, 0.65]` -> **review**
- else **keep** if `p_keep >= 0.5 and p_sensitive < 0.5 and p_blur < 0.5`, else **exclude**
- **keep** -> `final/` (the flat folder); **exclude** -> `exclude/`; **review** and undecided -> `review/`

`exclude/` is out of the library, whoever decided: the model's confident exclusions and any photo a human vetoes. The `decision` column still says which of the two it was. `review/` therefore holds only open questions, and every reason is derived from the stored probabilities rather than recorded — `photo-collect review` prints `exclude(blur)` from `p_blur`.

Before the model is asked, a size floor catches thumbnails and web-sized copies: a photo whose long side is under `[output].min_long_side` goes straight to `exclude/` with no `decision` and `too small: WxH` in `error`. Judged on the original, before the resize, so nothing big is ever called small. It also stays out of the perceptual index — a full-size copy of the same shot must not be turned away as a duplicate of a photo that was never kept.

Because all three probabilities are stored per photo, re-thresholding after calibration is a manifest query, not a model re-run.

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
  p_keep REAL, p_sensitive REAL, p_blur REAL,
  near_of TEXT, near_dist INTEGER,
  out_path TEXT, out_bytes INTEGER NOT NULL DEFAULT 0,
  error TEXT, ingested_at INTEGER NOT NULL
);
```

`near_of` doubles as "duplicates this path" for exact duplicates; `near_dist` is only set for near-duplicates, which is what `stats` counts as flagged. `out_bytes` is the size of the JPEG we wrote, kept separate from `size` (the original) so `stats` can report how much space the output actually takes. An older database gets the column added on open.

## Configuration

`xdg` crate. Config: `$XDG_CONFIG_HOME/photo-collect/config.toml` (written by `photo-collect init`, all keys commented with the operator's actual paths). State: `$XDG_STATE_HOME/photo-collect/db.sqlite3`. CLI flags (`--source`, `--final`, `--review`, `--server`, `--model`, `--workers`) override the file. Unknown config keys are rejected so typos surface immediately.

Keys: `[paths] sources/final/review/exclude/errors`, `[model] url/name/review_lo/review_hi/keep_threshold`, `[dedup] near/near_threshold`, `[output] long_side/quality`, `[workers] count`. `sources` is a list, and still accepts the old single `source = "..."` string so an existing config keeps working.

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

## Open items / to verify against real files

- Model server, before any long run: confirm with one `curl` that `/v1/systemone` accepts `"state": null` with the image as the only state (the spec rejects a null state for models that require instructions), and whether serving needs `--logprobs-mode raw_logprobs`. Either problem fails every photo rather than a few, so it is worth checking against the live server, not the docs. Confirmed the hard way: llama-server's OpenAI-compatible layer also rejects a request whose body has no `model`, with a bare 400 — hence `[model] name`.
- RAW orientation: we apply EXIF orientation ourselves; verify rawler doesn't also apply it (double-rotation would show up immediately on a sample).
- `exif` crate reading orientation/date from JPEG APP1 in practice.
- HEIC rotation is applied solely by `zune-heic`'s transform pass (clap/irot/imir); the EXIF date is read separately. Verify on a sample that iPhone photos come out upright exactly once. 10-bit HEIC is rejected (recorded as errors) — revisit if the library holds 10-bit content.
- Calibration sample run: ~400 labeled photos to set thresholds and the review band before the full 75k pass.
- Review contact-sheet generator (HTML grid with probabilities) — next after the first real run.

## Out of scope for v1

Video, deleting anything, writing back to originals, live camera/phone ingest, GUI, automatic promotion out of `review/`.
