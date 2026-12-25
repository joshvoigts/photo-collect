# Archive: historical plans

These documents are retired records of earlier phases and proposals. They are not specifications or current documentation. The user guide is [../../README.md](../../README.md), product decisions are in [../design.md](../design.md), and implementation rationale is in [../internals.md](../internals.md). Where any of these and the code disagree, the code is right.

They are kept rather than deleted because they preserve the history of decisions, rejected options, and unimplemented ideas. Some are partly superseded; the table identifies important differences. Do not follow a proposed command, schema, or feature without checking the current code.

Current occasion storage is in the SQLite manifest: `photos.occasion_id` holds each photo's group, and `occasion_names(occasion_id, name)` holds its optional label. References to `occasions.tsv` in the retired plans describe earlier storage, not the current schema.

## The number is a citation, not a version

`v1` … `v6` are the citation namespace this crate's comments use. About fifteen of them read `v3 step 6` or `v4 step 3` — the "cite by name, not line number" rule working — so the numbers stay, and this table is what resolves them.

| | called | what it shipped | superseded parts |
|---|---|---|---|
| [plan-v1.md](plan-v1.md) | the first plan | walk, decode, dedupe, ask, place; the per-file state machine; the SQLite manifest keyed by `(path, size, mtime)`; the worker shape | `review/` and `errors/`, the three questions and the `keep` score, and the salt are all gone. Its "out of scope" list is the oldest thinking in the tree. |
| [plan-v2.md](plan-v2.md) | see the library | occasions, descriptions, occasion naming | Step 1 (faces) never landed. Step 1's storage rule and step 4's `--suggest` were both superseded before the tool was ever run — the doc says so inline. |
| [plan-v3.md](plan-v3.md) | the files are the record | the EXIF writer and the splicer, the identity forms, `read_provenance` and its three answers, the cluster pass, the cascade, `rebuild` | The two TSVs generated beside the photos were deleted again by v5 step 3. |
| [plan-v4.md](plan-v4.md) | the seams | the `Judge`/`Writer` seam between pipeline and models, `Status` as a type, `dirs.rs` and `rebuild.rs` out of `pipeline.rs`, one scenario test over a whole library | None. Its own rule — "a rule that lives only in prose is not enforced" — remains a useful historical rule. |
| [plan-v5.md](plan-v5.md) | two folders | no queue; every exclusion keeps a JPEG; *who acted* derived rather than stored; `check` → `rebuild --dry-run`; the salt gone, sources written in the clear | Retired plan; later proposals are in [plan-v6.md](plan-v6.md). |
| [plan-v6.md](plan-v6.md) | library versioning and repair | Historical roadmap; several proposed steps are not implemented | Current code retains rebuild-based recovery; see [../internals.md](../internals.md#manifest) |
| [plan-jpegli.md](plan-jpegli.md) | external JPEG encoder | Historical side plan; not implemented | Current build uses the in-tree encoder; no `jpegli` feature or `reencode` command |
| [plan-frame.md](plan-frame.md) | capture time and thumbnails for the frame | a sibling's request, not a phase: ordering by capture time (already true), `thumbs/` (shipped) | The mtime question is answered "not here, not worth fixing" and stands answered. |
| [plan-thumb-orientation.md](plan-thumb-orientation.md) | the orientation promise a thumbnail carries | a sibling's request again, and mostly already true: the promise written down and pinned to corner destinations (`a_thumbnail_is_upright_in_its_pixels_and_says_nothing`), one spelling of a thumbnail's name for the two programs writing `thumbs/`, and one `long_side` default | Both numbers in it are history: the default is 640 and not 320, and `path_for` takes the keeper's stem rather than its whole file name. The byte scan over libraries already on disk is still declined, on purpose. |

**A bare "step N" in a code comment belongs to the plan that comment names.** Where a comment gives no number — `src/pipeline/tests/scenario.rs`, whose five steps are v4's — the file says so at the top.

## Using the archive

These files are historical context only. The archive index is not a roadmap; current behavior is defined by the code, [../../README.md](../../README.md), and [../internals.md](../internals.md).
