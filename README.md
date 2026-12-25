# photo-collect

`photo-collect` is **rsync for a photo workflow**: it incrementally updates a curated JPEG library from new and changed originals, without modifying your source folders. Repeat runs avoid re-converting or re-asking unchanged photos; outputs are triaged into `final/` or `exclude/`.

Model-assisted decisions, captions, and occasion names use an HTTP inference API. The output folders are the triage interface: move a JPEG between them and the next `ingest` records your decision. An optional `thumbs/` folder provides small JPEGs for a wall display.

## Requirements

- A Rust toolchain.
- For model-assisted decisions and `backfill`, an inference API configured with `[model].url` and `[model].name`. llama-server is one possible backend, not a requirement. Without a decision API, a real `ingest` keeps new photos and logs that it is skipping model-based exclusions; dry runs do not need an API.
- For captions and generated occasion names, an OpenAI-compatible vision-language API configured with `[describe].url`.

SQLite is bundled, so no separate database server is required.

## Model API

There are two related API shapes. Captions use the OpenAI-compatible `/v1/chat/completions` endpoint. Decisions use the System One shape: named, typed questions (`noul`, `choice`, and `score`) with probabilities in the response. [llama-server](https://github.com/ggml-org/llama.cpp) exposes that shape at `/v1/systemone`; [OpenRouter](https://openrouter.ai/docs/guides/features/decisions) exposes a Decisions API at `/api/v1/decisions` with its own authentication and request conventions. The current client implements the llama-server form, so OpenRouter and other gateways need an adapter or additional client support.

## Privacy and network use

Model-assisted features are optional. When enabled, photo-collect sends the photo and prompt text to `[model].url` or `[describe].url`; its own provenance packet is removed from the JPEG before the request. The current HTTP client does not add API authentication headers, so use a trusted local endpoint or an adapter that provides the authentication your service requires. Use HTTPS for remote endpoints.

New output JPEGs default to `[output].identity = "plain"`, which embeds the source path. Set `identity = "none"` in `[output]` (or pass `--identity none` for a run) to use content-only identity for new output. Existing files keep their current identity until they are re-encoded. Review this setting before sharing a library.

## Install

From a checkout:

```sh
cargo install --path .
```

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

Set `[model].url` (or `--server`) to enable model-assisted decisions; `--model` can override the model identifier. If it is unset, a real `ingest` keeps new photos without model-based exclusions and prints a notice. For a failed row, existing folder decisions are reused when the source hash and folder are known. If the hash is missing or the folder cannot be recovered, a stored decision waits for a model-enabled run. Changed bytes are treated as a new photo and use the no-model keep fallback. Size/deduplication rules are preserved. Configuring a model later lets a subsequent ingest re-decide those fallback rows. `ingest --dry-run` reports the work without asking the API or writing files.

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

## Manifest compatibility and recovery

The manifest is a derived cache with a rebuild-based recovery policy. This version does not perform column-by-column database migrations. `rebuild --dry-run` audits the manifest and folders; `rebuild` writes a fresh manifest from the output JPEGs' provenance packets and preserves the previous database aside. Back up `db.sqlite3` before upgrading, and keep the output JPEGs: JPEGs without readable provenance cannot be recovered by `rebuild`, and some manifest-only fields may need to be regenerated.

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

## Documentation

- [Design notes](docs/design.md) explain product decisions.
- [Implementation notes](docs/internals.md) explain module invariants and recovery behavior.
- [Historical plans](docs/archive/) are retained for context only; they are not current specifications.

## Tests

```sh
cargo test
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for formatting, linting, and feature-build checks.

## License

The project code is available under the [MIT license](LICENSE). Third-party dependencies retain their own licenses; in particular, optional RAW support uses LGPL-2.1 `rawler`, and HEIC/HEIF support may raise patent considerations for some distributions.
