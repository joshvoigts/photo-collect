# Archive: the plans that shipped

Retired records of each phase the tool has been through. They are not specs and they are not current: [../design.md](../design.md) holds why the code works the way it does *now*, and [../plan.md](../plan.md) is the plan in progress. Where any of these and the code disagree, the code is right.

They are kept rather than deleted because they are where a decision's *history* lives — the argument that was had, the option that was rejected, the thing that was tried and undone. `design.md` carries the current justification; these carry how we got it. Some of them are partly superseded and the table says which parts, so a stale suggestion in a record is not read as an open idea.

Current occasion storage is in the SQLite manifest: `photos.occasion_id` holds each photo's group, and `occasion_names(occasion_id, name)` holds its optional label. References to `occasions.tsv` in the retired plans describe earlier storage, not the current schema.

## The number is a citation, not a version

`v1` … `v6` are the citation namespace this crate's comments use. About fifteen of them read `v3 step 6` or `v4 step 3` — the "cite by name, not line number" rule working — so the numbers stay, and this table is what resolves them.

| | called | what it shipped | superseded parts |
|---|---|---|---|
| [plan-v1.md](plan-v1.md) | the first plan | walk, decode, dedupe, ask, place; the per-file state machine; the SQLite manifest keyed by `(path, size, mtime)`; the worker shape | `review/` and `errors/`, the three questions and the `keep` score, and the salt are all gone. Its "out of scope" list is the oldest thinking in the tree. |
| [plan-v2.md](plan-v2.md) | see the library | occasions, descriptions, occasion naming | Step 1 (faces) never landed. Step 1's storage rule and step 4's `--suggest` were both superseded before the tool was ever run — the doc says so inline. |
| [plan-v3.md](plan-v3.md) | the files are the record | the EXIF writer and the splicer, the identity forms, `read_provenance` and its three answers, the cluster pass, the cascade, `rebuild` | The two TSVs generated beside the photos were deleted again by v5 step 3. |
| [plan-v4.md](plan-v4.md) | the seams | the `Judge`/`Writer` seam between pipeline and models, `Status` as a type, `dirs.rs` and `rebuild.rs` out of `pipeline.rs`, one scenario test over a whole library | None. Its own rule — "a rule that lives only in prose is not enforced" — is still the crate's, and the current plan inherits it. |
| [plan-v5.md](plan-v5.md) | two folders | no queue; every exclusion keeps a JPEG; *who acted* derived rather than stored; `check` → `rebuild --dry-run`; the salt gone, sources written in the clear | The shape the tool has now. What it carried rather than scheduled is in [../plan.md](../plan.md). |
| [plan-frame.md](plan-frame.md) | capture time and thumbnails for the frame | a sibling's request, not a phase: ordering by capture time (already true), `thumbs/` (shipped) | The mtime question is answered "not here, not worth fixing" and stands answered. |
| [plan-thumb-orientation.md](plan-thumb-orientation.md) | the orientation promise a thumbnail carries | a sibling's request again, and mostly already true: the promise written down and pinned to corner destinations (`a_thumbnail_is_upright_in_its_pixels_and_says_nothing`), one spelling of a thumbnail's name for the two programs writing `thumbs/`, and one `long_side` default | Both numbers in it are history: the default is 640 and not 320, and `path_for` takes the keeper's stem rather than its whole file name. The byte scan over libraries already on disk is still declined, on purpose. |

**A bare "step N" in a code comment belongs to the plan that comment names.** Where a comment gives no number — `src/pipeline/tests/scenario.rs`, whose five steps are v4's — the file says so at the top.

## Retiring a plan

`git mv docs/plan.md docs/archive/plan-vN.md`, then write the next one at `docs/plan.md`. That is the whole ritual: the live plan always lives at the same path, so a retirement adds one row to this table and edits nothing else in the tree. Give it a title the way the ones above have titles — the number is for citations, the title is for whoever is reading.
