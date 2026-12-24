# photo-collect

`photo-collect` is **rsync for a photo workflow**: it incrementally updates a curated JPEG library from new and changed originals, without modifying your source folders. Repeat runs avoid re-converting or re-asking unchanged photos; outputs are triaged into `final/` or `exclude/`.

Model-assisted decisions, captions, and occasion names use an HTTP inference API. The output folders are the triage interface: move a JPEG between them and the next `ingest` records your decision. An optional `thumbs/` folder provides small JPEGs for a wall display.

## Requirements

- A Rust toolchain.
- For model-assisted decisions and `backfill`, an inference API configured with `[model].url` and `[model].name`. llama-server is one possible backend, not a requirement. Without a decision API, a real `ingest` keeps photos and logs that it is skipping model-based exclusions; dry runs do not need an API.
- For captions and generated occasion names, an OpenAI-compatible vision-language API configured with `[describe].url`.

SQLite is bundled, so no separate database server is required.

## Model API

There are two related API shapes. Captions use the OpenAI-compatible `/v1/chat/completions` endpoint. Decisions use the System One shape: named, typed questions (`noul`, `choice`, and `score`) with probabilities in the response. [llama-server](https://github.com/ggml-org/llama.cpp) exposes that shape at `/v1/systemone`; [OpenRouter](https://openrouter.ai/docs/guides/features/decisions) exposes a Decisions API at `/api/v1/decisions` with its own authentication and request conventions. The current client implements the llama-server form, so OpenRouter and other gateways need an adapter or additional client support.

## Quick start

From this directory:

```sh
cargo run --release -- init
# Edit the config file printed by init, then uncomment the settings you need.
cargo run --release -- ingest --dry-run
cargo run --release -- ingest
```

A minimal configuration looks like this:

```toml
[paths]
library = "/mnt/photos"
sources = ["/path/to/originals"]

[model]
url = "http://127.0.0.1:8080"
name = "d1-2B" # example; use the identifier expected by your API
```

`library` is the output root; `sources` contains the original photo folders, scanned recursively. The default outputs are `final/`, `exclude/`, and `thumbs/` beneath `library`.

The default config is `$XDG_CONFIG_HOME/photo-collect/config.toml` (normally `~/.config/photo-collect/config.toml`). Use the global `--config PATH` option to choose another file. The manifest is stored at `$XDG_STATE_HOME/photo-collect/db.sqlite3` (normally `~/.local/state/photo-collect/db.sqlite3`).

Set `[model].url` (or `--server`) to enable model-assisted decisions; `--model` can override the model identifier. If it is unset, a real `ingest` keeps photos without model-based exclusions and prints a notice. Existing folder decisions and size/deduplication rules are preserved. Configuring a model later lets a subsequent ingest re-decide those fallback rows. `ingest --dry-run` reports the work without asking the API or writing files.

## Triage and output

```text
library/
  final/    accepted photos
  exclude/  rejected photos, including photos you move here yourself
  thumbs/   optional small JPEG cache
```

`photo-collect` expects JPEGs directly in `final/` and `exclude/`; moving one between those folders is a deliberate keep or exclude decision. If processing fails, it leaves the source untouched and retries the photo on a later run.

By default, output JPEGs have a 2048-pixel maximum long side, exact and near duplicates are deduplicated, and photos below the configured size floor are excluded. The generated config contains the full set of defaults and optional caption, thumbnail, deduplication, and occasion settings.

Use `rebuild --dry-run` to audit discrepancies between the manifest and output folders without writing. `rebuild` can recreate the manifest from the output JPEGs; `--at DIR` reads a library at another location.

## Commands

Use `cargo run --release -- <command>` from a checkout, or put the built binary on your PATH.

| Command | Purpose |
| --- | --- |
| `photo-collect init` | Write a commented starter config. |
| `photo-collect ingest` | Scan, convert, deduplicate, decide, and place photos. |
| `photo-collect stats` | Show manifest counts, categories, sizes, and failures. |
| `photo-collect rebuild` | Audit or rebuild the manifest from output JPEGs. |
| `photo-collect occasions` | List photos grouped into capture-time occasions. |
| `photo-collect grep TERMS...` | Search keeper captions and landmarks by keyword. |
| `photo-collect backfill QUESTION` | Ask one decision API question of existing keepers. |

Run `photo-collect --help` or `photo-collect <command> --help` for all flags.

## Optional decoders

HEIC/HEIF support is enabled by default. RAW support is opt-in because it adds a large decoder dependency:

```sh
cargo build --release --features raw
```

Use `--no-default-features` to build without HEIC/HEIF support. Files in formats your binary cannot decode are recorded as unsupported rather than silently ignored.

## Use with photo-frame

Point both programs at the same library root: set `photo-collect`’s `[paths].library` and `photo-frame`’s `PHOTO_LIBRARY` to the same directory. The frame reads `final/`, moves hidden photos into `exclude/`, and can use the shared `thumbs/` cache. Set `PHOTO_COLLECT_DB` in the frame to enable caption search and occasion sorting from this manifest.

## Tests

```sh
cargo test
```
