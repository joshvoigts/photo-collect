# photo-collect — plan: two folders

> **In progress.** Steps 1 and 2 have landed, with the suite green; steps 3 through 7 are ahead. `docs/plan-v1.md` through `docs/plan-v4.md` are the retired records. Things are cited by **name, not line number**: this tree is moving under itself, and a stale line number is worse than none.
>
> **Nothing has to be migrated: the tool has never been run.** There is no library on disk, no database, no config file an operator wrote, and no JPEG stamped by an earlier build. So no step here owes a reading of old state — no retired value tolerated in a column, no folder somebody still has to empty, no "we keep accepting this word for a while". The only migration that matters is one step's output staying readable to the next. When a step finds itself handling a value or a file nothing in this tree can write, delete that handling rather than document it.
>
> Step 2 left three things it did not spell out. **`--retry-errors` stayed**: step 7 owns deleting it, so the "retried on the next run" test says so with `RETRYING` rather than pretending the flag is gone. **The flip needed a fourth `Cause`, not a new flag**: once a missing folder file is a missing *target*, "the row already holds the answer" is the default and only one reason can override it — so `Cause::Reask` exists, `--re-ask` is the only way to reach it, and it is the one `Cause` that throws a stored answer away. Re-rendering copies the row's `decision` **verbatim** rather than re-running its probabilities through the classifier, which is the only way a hand veto (`decision=keep` under an `excluded` status) survives the refill. **And `claims_file` became `dirs::Folder::of_status`**, the exact inverse of `Folder::status`, so "is this a folder's row" and "which folder does it owe" cannot be answered twice and differently. Two consequences are asserted rather than smoothed over: a rebuilt library now re-asks about a photo the model refused, because a failure has no file for a recovery to read and so nothing comes back but the fact that it failed — which *is* the free retry — and `export::Line.status` no longer decides *where* a rebuilt photo goes, since a line is only ever read when no JPEG spoke first (it still decides what the row it writes *is*, and which counts on the report line it adds to). Step 3 deletes that renderer either way.

Four more things fell out of landing it, all of them the same rule seen from a side the plan had not turned to. **A refill has to read the right row.** A renamed folder leaves two candidates — the path the source turned up under, whose row is empty because the manifest has never seen it, and the row that holds the answer, which only becomes that path's partway down `process_one`. Reading the first asks the model about a photo whose folder settled long ago, and the answer is a folder: a hand's veto walked out of `exclude/` into `final/` on a run that never said it had decided anything. `Moved::Renamed` now carries the row it moved, and `a_renamed_veto_is_refilled_in_the_folder_a_hand_left_it_in` is the test — with the carry removed it is the only test in the suite that fails. **The summary counts the folder, not the word.** A re-rendered veto carries `keep` and goes into `exclude/`, so `placed 1 (keep 1 · exclude 0)` about a photo filed out of the library was the one number on the line arguing with the library — `keep + exclude + small` is now `placed`, and `too_small` stays apart because the floor's number answers a different question. **And a failed `--re-ask` is a finding.** `mark_error` moves nothing but the row's own state, so the JPEG an earlier run placed keeps standing in `final/` under a row that calls the photo unfinished — deliberate on both counts (a transient failure must not cost a photo; a run that failed to ask must not re-decide one), but `check` reporting *nothing* was reporting an agreement it had not looked for. It reports `unfiled` now, settles nothing, and names `--retry-errors` as the remedy, with `gone` held out of it because a retired row's JPEG is a keeper whose source left and reading that as a finding would print a line per photo on an unmounted share. **And one rebuild test stopped being a race with the clock.** `a_deleted_manifest_is_rebuilt_from_the_files_it_cached` compared `decisions.tsv` byte for byte across a lost manifest, which held while an exclusion whose JPEG was deleted came back *out of the record* — timestamp included. Step 2 refills that JPEG instead, so the row is read off the folder, a folder holds no date, and the last column became the rebuild's own now. The comparison is `record_columns`' now: every column a JPEG or the record can vouch for, `recorded` cut off, which is what `record_columns` was already documented to mean and had not been used for here.

Step 1 left two things it did not spell out. **`ingest --review` went with the folder** — the step named `[paths].review` and the `review` command, and an override flag for a path nothing reads is the same mistake one level down. **The band stayed, and its two numbers were put back to work**: `review_lo` is now the floor at which an excluded answer takes a photo out, and `review_hi` the line between a confident exclusion and an unsure one, which `reasons` uses to say which questions carried the decision — the alternative was a config key that decided nothing. It bites only when *no* excluded answer clears it: name the ones that carried it, and when none did, name the wobbles instead. One objected question out of sixteen, which is the ordinary receipt, prints `exclude(blur)` at 0.64 and at 0.66 alike. `decision` now holds `keep`, `exclude`, or nothing at all — nothing writes a fourth word, and no row ever held `review`. `--from-files` no longer needs the model flag with it, and that is the pair this step gained rather than lost. **The suite's `--no-decide` shorthand became a fake model**: a test that wants a library — the folder tests in `pipeline.rs`, and all of `rebuild.rs` — now goes in through `pipeline::keep_everything`, which hands the seam a judge answering under the floor, so keepers land in `final/` and the hand moves those tests are about are moves again. `Options::OFF` stayed a test-local constant rather than an associated one (a binary has no non-test caller for it, and `-D warnings` says so), and the `DECIDING` name went with it: nothing a run's flags say any longer decides whether a question gets asked.

The tool today reads a source tree and files JPEGs into four folders, keeping its reasoning in a database plus two tab-separated files beside the photos. That shape was built in four phases, and each phase added a way for the state to be recorded *somewhere other than the photos*: `review/` for the model's uncertainty, `errors/` for its failures, `decisions.tsv` for the exclusions whose JPEG got deleted, `occasions.tsv` for the names a human typed, a salt in the database for folder paths that were hashed instead of written.

**This plan takes all of them away.** The library becomes two folders — `final/` and `exclude/` — and a database that is a cache. The claim it is built on:

> **Every decision has a file, and every file carries its own record.**

That is the rsync shape: sources in, targets out, run it twice and nothing is repeated, delete the state and the next run rebuilds it from what is on disk. The only state kept for anything else is the `(path, size, mtime)` cache that makes a second run cheap, and the session names, which we are willing to re-derive.

## The rules

**Unsure is an answer.** There is no queue. A photo whose answers clear no bar is excluded, and goes to `exclude/`. Nobody is asked.

**"The model did not answer" is not an answer about the photo.** A refused connection, a reply that will not parse, or every question returning noise is a failed *request*, not a verdict, and it is recorded as `error` — retried by the next run, never routed to `exclude/`. This is the guard that makes autonomy safe to run unattended: without it, one bad afternoon with `llama-server` files a few thousand photos into the folder the operator is told is out of the library.

**Every exclusion keeps a JPEG.** `exclude/` is not a to-do list, it is the record of what is out. Space is reclaimed by deleting the *source*, which the tool never touches.

**Who acted is derived, not stored.** The packet inside every output already carries the model's probabilities, so the tool recomputes what the model would have decided — plus the size rule against the JPEG's own long side — and compares it with the folder the file is standing in. Agreement is the machine's doing; disagreement is a hand. There is no `by=` column and no side file, and that is why a rebuild can tell your exclusion from the model's: the evidence travelled inside the JPEG. `overruled_by_a_hand` already computes this as a warning before a re-ask; here it stops being a warning.

**A person's answer never moves, and the model's record never moves. Reclassification only touches rows where they already agree.** This is today's rule, sharpened so it can be enforced by one function: a threshold change can never re-exclude a rescue or re-keep a veto.

**A rule that lives only in prose is not enforced** — inherited from v4 unchanged, and every step below names the test that holds its rule down.

## Step 1 — no queue

Folders go from four to three: `final/`, `exclude/`, `errors/`. The third loses its folder in step 2.

- **Out**: `[paths].review`, `Folder::Review`, `Decision::Review`, the `review` command, `Manifest::review_list`, the `Review` arm of `place_for`, `MoveKind::Reopen`, and the arm of `cause` that requeues a placed row whose `decision` is NULL. An old config naming `review` fails at startup by the rule that already rejects unknown keys.
- **Out with it: `--no-decide`.** Its whole job was to convert a library before any model was configured and leave the results in `review/`. With no queue there is nowhere honest to put a converted-but-undecided photo, so `ingest` requires `[model].url` and says so, except under `--dry-run`. A run that cannot ask is a run that cannot decide, and the tool stops pretending otherwise.
- **In**: classification returns keep or exclude, and unsure takes the exclude branch with its answers written into the packet — so the photo can be reclassified later without paying the model again, which is step 7.
- **`Evidence` loses a variant.** It exists because the audit and the rebuild read one folder differently, and the whole difference is what a `review` row means. With the queue gone there is one reading left, and the parameter goes with it.
- **Test**: the scenario box's review-pile cases become the opposite claim — an unsure photo lands in `exclude/` with its probabilities in the file, and a second run asks nothing.

## Step 2 — every exclusion keeps a file, and every non-decision loses one

- **The flip.** Today an excluded row whose JPEG is gone is deliberately *not* re-created: a deleted file in `exclude/` means "confirmed, and I want the space back". Under the invariant above, a missing exclusion is a missing target and gets written again — a decode and an encode, no model call, because the answers are in the row.
- **What that deletes**: the asymmetry between deleting inside and outside `exclude/`, `Status::claims_file`'s carve-out, the audit's "an exclusion with no file is a folder somebody emptied on purpose", and README's two sections *Why deleting means lost outside `exclude/`* and *Why an exclusion outlives its file*. One rule replaces them: a target that is not there is made. Space is reclaimed by deleting the source, which the tool never touches.
- **And `errors/` loses its folder, which takes the library to two.** A failure is not an answer about a photo: the source is untouched, the reason is in the row, and a rebuild that finds no file for a failed row re-attempts it — which *is* the retry, for free. The folder was the one place a folder's file said more than its row did (the copy is stamped, so `check` can still ask it where it came from), the one a hand may not answer with, and a page of prose in three documents about why it is not an answer. Out: `[paths].errors`, `--errors`, `Origin::Errors`, `Dirs`' fourth member, and `Status::claims_file`'s `Error` arm. `stats` lists failures and their reasons out of the database, and opening the original is always possible.
- **Test**: empty `exclude/`, run, and the JPEGs come back with their decisions unchanged and the fake judge's call count at zero. A photo the model refuses to answer about is retried on the next run, and nothing is written for it meanwhile.

## Step 3 — delete the two records beside the photos

With step 2, `decisions.tsv` and `occasions.tsv` have nothing left to hold. Every exclusion has a JPEG; every duplicate rides in its keeper's packet list; a failure and an undecodable file are not decisions, they re-derive by running again. The records covered the residue — and the residue is now empty.

- **Out**: `export.rs`, the `export` command, the `prepare` call at the front of a run and the two `refresh` calls at the end, `rebuild`'s residue loop with `reasons` and `restore_labels`, `Manifest::decisions`, `Manifest::session_labels`, `Manifest::restore_labels`, `Dirs::records_dir`, and the `#tsv` placeholder key that only those lines used.
- **One thing to re-derive instead of read**: the size-floor reason (`too small: 600x800`) lives only in the row today. The verdict is recoverable from the output JPEG's own long side; if the exact string has to survive, the packet gains `w=` and `h=`. Decide which at landing, by the cheapest rule that keeps the TSV unnecessary.
- **Test**: the box's *a library survives losing its manifest* keeps its assertions and loses its fixtures.

## Step 4 — `rebuild` absorbs `check` and `--from-files`

One command, no flags you must remember: read the folders, reconcile them against the rows, report, and write nothing unless told to.

- **Shape**: `rebuild` fixes; `rebuild --dry-run` is the old `check`, the same read with the writing left out; `rebuild --at DIR` is the old `--from`, for a restored backup or a drive mounted elsewhere.
- **One reader of packets.** `audit::verify`, `rebuild::read_folders` and `disagrees` are three readings of the same block with three vocabularies for what disagrees. They become one, and `Origins`, `Swap` and `Field` collapse into the finding they describe.
- **The cheap pass stays cheap, and gets smarter.** Reconciling gestures is one `stat` per row; anything whose name no row claims gets its packet opened — one read per gesture rather than one per photo. That is what makes a hide from `photo-frame` stick when its rename had to number the name (`IMG_1 (1).jpg`): the name no longer identifies the photo, but the file does.
- **`--from-files` goes.** It is what `rebuild` does. The index-from-files path stays as the internal function `rebuild` already uses; the flag, which was a second way to enter it from `ingest`, does not.
- **Test**: the box's drift cases run twice — once as `rebuild --dry-run`, once as an ordinary `ingest` — and the two must report the same findings.

## Step 5 — occasion names are derived

- The suggestion *is* the name. `suggested`, `confirmed_at`, the named-versus-suggested split in `name_counts`, `Sweep`, `occasions --name` and `occasions --suggest` all go; `[occasions].name = true` is the cost switch, and `occasions` becomes a listing.
- **Why this is allowed to be cheap**: sessions come from `taken_at` and names from the categories and captions, so a rebuild that loses them re-runs the pass. That is what let step 3 delete `occasions.tsv` — a name is a cache entry now, and a wrong one is a config edit and a re-run away.
- **Test**: naming is idempotent, and a rebuilt library names itself with no human in the loop.

## Step 6 — paths in the clear, and the salt goes

- **Identity is two forms**: `plain`, the source path written out, as the default; and `none`, hashes only, for a library whose JPEGs leave the machine. The salted middle form — filename in the clear, folder hashed — is what forced `rebuild --salt`, because a hashed folder is unresolvable without the database.
- **Out**: `SALT_KEY`, `mint_salt`, `Library`, `Manifest::inherit`, the `meta` table, `Stats --show-salt`, `rebuild --salt`, `directory_digests`, the pending placeholder keys and `Identity::row_key`'s fallback, and the doc paragraphs about minting a second salt.
- **What this buys is the plan's claim.** With nothing left to inherit, the database holds nothing unrecoverable, and `rebuild` needs no arguments. Losing it costs the cache and the names.
- **Test**: rebuild with the sources unmounted. `plain` names every row; `none` re-keys by content hash and the next ingest re-meets them by hash, which is that mode's price and stays asserted as one.

## Step 7 — the flags that reopen old work become state

Six flags exist to push a changed config into a library ingested under the old one. Four of them go, and the reason they can is the same: the probabilities are already stored, so most of that work is arithmetic.

- `meta` (which step 6 deletes, and this step re-adds for one purpose) holds a fingerprint of the **criteria** — question ids, thresholds, which questions exclude — and of the caption prompt.
- **Criteria moved, same questions**: reclassify every row from its stored answers. No model call, seconds over thirty thousand photos. **Questions changed**: only the rows whose answers do not cover them go back to the model.
- **Errors are retried** because a failed target is a missing target, which is what `rsync` does with one. `--retry-errors` goes.
- **Captions**: `[describe].enabled`, and a changed prompt recaptions. `--describe` and `--re-describe` go.
- **Guard, and the number that proves it**: reclassification prints how many rows it changed and how many it left alone because a hand got there first. It obeys the folder rule, so `--re-ask`'s old "this will overwrite your decisions" warning becomes a count after the fact rather than a prompt before it.
- **This is v4's carried item** — *a stored answer is still not a resume marker* — landing as load-bearing rather than deferred.

## What it ends at

| | now | after |
|---|---|---|
| folders | `final` `review` `exclude` `errors` | `final` `exclude` |
| commands | 9 | `init` `ingest` `rebuild` `stats` `occasions` `grep` |
| `ingest` behaviour flags | 6 that reopen old work, plus `--dry-run` | `--dry-run` |
| places a decision can live | the JPEG, the rows, two TSVs, `meta` | the JPEG, and the rows |
| lines of code | ~13.8k | ~9k |

## Integration with `photo-frame`

Nothing to build: the frame's × is a rename into `PHOTO_HIDDEN`, and its README already says to point it at `exclude/`. Its *With `photo-collect`* paragraph described reconciliation across `final`, `review` and `exclude`; that now says `final` and `exclude`, which is all there is. What the paragraph promises still holds unchanged — a keeper dragged into `exclude/` reads as `excluded` with the model's `keep` left on record, and an excluded row is never placed again — because `decision_in` keeps the stored word verbatim.

Its caveat about hiding during a run is left alone for now and becomes a step 4 question: re-audit the folders at the end of a run and the hide sticks regardless of when it lands, where today the README tells the operator not to.

## Carried, and named rather than scheduled

- **The dedup index's one lock** (unchanged from v4): split the hashes loaded at startup, immutable for the run, from the handful this run adds. Trigger unchanged — a library where the queue drains at the lock's speed and not the model's.
- **Faces**, and **embeddings over `alt`**: unchanged since v2. `grep` stays called `grep`.
- **A mid-run hide.** `ingest` audits once, at the front. A hide that lands after that is re-created and then re-vetoed on the next run's audit — nothing lost, one wasted encode. The fix is a second cheap sweep at the end of a run. Worth doing when step 4 has made the sweep one function.
- **What a rebuilt `none` library cannot say** stays that mode's price: with no path in the file, rows come back keyed by content hash and the sources are re-meet by hash. Asserted, not fixed.

## Rejected, so nobody re-litigates them

- **Keeping `review/` as an opt-in queue.** Two placement rules, two gesture sets, and a folder that is sometimes the record and sometimes not. If the thresholds are wrong the answer is the thresholds.
- **A `by=` or `hand=` column.** The folder plus the stored probabilities already answer who acted, in the file that travels with the photo. A column would be a second copy that can disagree with the folder it describes.
- **Keeping `decisions.tsv` "for the emptied `exclude/` case".** That case stops existing at step 2, and a record whose only job is to survive the deletion of the thing it records is how you end up needing a record of the record.
- **A third identity form, or a salt that is easy to find.** Any scheme where part of the path is hashed and part is not forces the database to be as durable as the photos. Pick a side: paths in the clear, or hashes only.
- **Deleting originals.** It remains out of scope, and step 2 makes it the honest way to reclaim space.
- **An async runtime, a channel per stage, a repository trait over the manifest, splitting the crate.** All rejected in v4 and still rejected.
