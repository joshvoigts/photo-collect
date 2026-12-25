> **Historical document:** this is an archived proposal, not a description of the current code. See the [archive index](README.md) and [current implementation notes](../internals.md).

# photo-collect — plan v6: the library exists

> **Premise, corrected.** The plan before this one — *the two doors v5 left open*, retired when this document was written and kept in git history — opens with "Nothing has to be migrated: the tool has never been run." That is false. There is a `db.sqlite3`, there are `final/` and `exclude/`, and there are JPEGs stamped by this build and by earlier ones. Everything below is written against that.
>
> **The rule that replaces it: the run is the migration.** A step may not add upgrade code, and it may not assume there is nothing to upgrade. It has to say what the first run after it does to the state already on disk, and the acceptable answers are "re-reads and re-files it" or "refuses at the door and names the command that fixes it." Both are honest. Neither is "nothing has to be done."
>
> **And the rule nobody ratified is retired.** The two-doors plan inherits from v4 and v5 — "when a step finds itself handling a value or a file nothing in this tree can write, delete that handling rather than document it." No human agreed to that, and applied now it points the wrong way: the state that matters came from an *older build of this tree*, which the rule cannot see. It is replaced by one with a boundary in it (step 1): **handling for a state no library can hold gets deleted; handling for a state an older build wrote gets a version number and a refusal.**
>
> **Inherited unchanged: a rule that lives only in prose is not enforced.** Every step names the test that holds it down.

## The two claims that had been sliding apart

The design has always said the files are the source of truth. That is two claims, and only one of them is the design:

- **Sufficient.** Everything a row knows about a photo is inside that photo's file, so `rebuild` writes the database out of the two folders. *Stands, and this plan does not weaken it by one field.*
- **Self-policing.** Every discrepancy between a file and a row is repaired by the program that finds it. *Narrowed.* A gesture in a folder is an unambiguous act by a hand, so it repairs itself. A packet that contradicts its row on `sha`, `phash` or `source` is either a deliberate hand edit or a bug, and in neither case should a run pick a winner silently. That class becomes a report, which is what `rebuild --dry-run` already reads every packet to produce (step 5).

`photo-frame` reads files and never the manifest, so its independence is paid for by the packet's *contents*, not by the policing. That is why step 5 costs it nothing.

## The packet contract

Spread across six doc comments today. It belongs in one table, and a step that wants to move a fact out of the JPEG and into a column owes a change to this table first.

| field | written | rewritten after that | the rewrite is |
|---|---|---|---|
| `src=` | encode | inside the exchange transaction only | part of the write that moves a row's key |
| `sha=`, `phash`, `taken=`, `w=`, `h=` | encode | never | — |
| `ans=` | encode | never, after step 6 | — |
| `alt=` | the caption pass | the caption pass | the point of the pass |
| `dup=` | the cluster post-pass | the cluster post-pass | the point of the pass |

**The rule the table states: identity is written once, at encode.** `alt` and `dup` are the only fields that are mutable because they are *learned* after the photo is placed — a caption arrives overnight, a duplicate turns up after its keeper was written. `landmark` is deliberately not in the packet: it should never be trusted as a fact, and it is the one column a rebuild does not bring back.

Two forms of `src=` (`plain`, `none`) and the drop ladder (`ans`, then `alt`, then `dup`, when the payload will not fit) are unchanged, and so is the reason the `dup=` list exists at all: it is not tidiness, it is money. Without it a rebuilt library re-meets 10–30% of itself as new sources and pays a decision per copy on the next ingest.

## Repair, report, refuse

| observation | today | after step 5 | because |
|---|---|---|---|
| a JPEG in a folder its row disagrees with | repair | **repair** | the hand's intent is unambiguous |
| a row claiming a JPEG that is not there | re-make | **re-make** | both folders are the record |
| a JPEG no row stands behind | adopt, say so | **adopt, say so** | ditto |
| two sources proved to have swapped places | exchange both rows, re-title both packets | **unchanged** | proved from the bytes, inside one transaction |
| a packet that would not open | report, write nothing | **unchanged** | a share that blinked is not evidence |
| a packet with no packet in it | refuse to empty the folder | **unchanged** | ditto |
| a failed row whose JPEG still stands | report | **unchanged** | the failure is a to-do, not a verdict |
| `sha`/`phash`/`source` contradicting the row | repair | **report only** | a hand or a bug; neither is overwritten |
| a row whose status column names no state | report | **deleted** | step 1 makes it unproducible |

## Step 1 — the library is versioned, and the compat paths go with it

- **The gate.** `meta` already carries the caption prompt and the criteria fingerprint through `Manifest::meta`/`set_meta`. It gains `app` and `schema`, written on open by a run that writes. A mismatch is refused *at open*, with the one thing to do about it named, and the two numbers echoed back.
- **`rebuild` is the migration, not a thing that needs migrating past.** It writes a fresh database out of the folders, so on a version mismatch it says so, reads the folders anyway, and leaves the foreign database where it is instead of renaming it aside as its own. What is lost is comparing against a database this build cannot interpret — which is the comparison that cannot mean anything, and it is available by hand with `sqlite3` and the old binary.
- **What that deletes**: `UnknownStatus`, `Manifest::unreadable_rows`, `Finding::UnreadRow`, the paragraph in `Status`'s doc explaining the retired `rejected` vocabulary, the identity-form tolerance prose about files "already stamped," and the forgiving half of `Criteria::from_fingerprint`. Every one of them exists to survive a read that the gate makes impossible.
- **First run over the existing library**: `app`/`schema` match, nothing is printed, nothing is rewritten.
- **Tests**: a `meta` row naming a different `schema` is refused by every command that opens the manifest, and is not refused by `rebuild`; a library with no `meta` version row at all is treated as current *only* when `app` matches the version that stopped writing one, which is exactly one build and is named; a row written with a status word outside `Status::ALL` cannot be produced by any path in the crate, asserted by driving every writer.

## Step 2 — a file that refuses to be read stops being retried

Carried from the two-doors plan with its mechanism intact and its justification corrected.

- **The split.** `Status::Error` goes back to meaning a request that did not come off. A terminal `corrupt` takes the case where the decoder ran and the bytes lied. `unsupported` is "this build has no decoder for that format" and its remedy is a different binary; `corrupt` is "this build has a decoder and the bytes refused it" and its remedy is a different file. Not `unreadable`: that word already means a packet that would not open and a path the walk could not get past.
- **What makes permanence safe.** `cause` asks the status first and the disk second, and only the second half saves it: a terminal status answers `Skip` only when the cache key also matches, so a file caught mid-copy is re-read the moment its size moves. The honest limit is said out loud: a row is not re-judged because a decoder improved.
- **Which failures move over.** The decoder's refusal and nothing else — wrapped at the call site in `process_one` with a marker, so `process_file` reads the status out of the error's chain rather than out of which arm it was in. An encode failure, a folder that refused the write and everything the endpoint does stay `error`: a full disk tomorrow is a working disk the day after.
- **`is_terminal` gains it and `cause` needs no arm.** The catch-all arm asserts the status is terminal and answers `false`; the existing `the_queue_table_answers_every_status` holds the type against the transition table. One line on `is_terminal`, one in `Status::ALL`.
- **The correction, and it is the premise fixed.** The two-doors plan justified the terminal status partly by "there is no library to convert out of `error`." There is. So: the first run after this step re-decodes the bad sources once, the decoder refuses them again, and they are filed `corrupt` and never opened again. **The run is the migration.** Its cost is one decode per permanently-bad file, once, which is smaller than the cost this step exists to cap.
- **Exit status stays zero**, as decided before: a nightly run that pages somebody every night forever is a signal nobody answers. `stats` carries the library's `by_status` count; `rebuild --dry-run` keeps being the command that exits non-zero, because auditing is its job.
- **Tests**: junk bytes run twice, asserting the second run does not open the file; the file rewritten, asserting it is read again; `is_terminal` and the queue table agreeing on the new status; a `corrupt` row neither groupable nor counted as a photo; and the migration itself — a row that says `error` with junk bytes at its path ends the run `corrupt`.

## Step 3 — the encoder stamps the packet, and only three things rewrite a file

- **Write it once, at encode.** `image`'s `JpegEncoder` implements `ImageEncoder::set_exif_metadata`, and `Provenance::to_exif` already builds the block. Passing it there deletes the fresh-file half of `stamped()`: no marker walk on a file two microseconds old, and no `.part` file ever unstamped by accident.
- **Read it with the reader already in the tree.** `kamadak-exif` parses the marker stream itself over a `Read + Seek`, so `read_provenance`'s byte-hunting — `header`, `is_standalone`, `probe`, the hand-written prefix scan — goes, and the tri-state it serves (no packet / a packet that will not open / a packet) is derived from `Err` versus a missing `UserComment`. What has to survive is the *cheapness*, asserted by keeping `the_first_64_kib_is_enough_to_read_the_packet` against a bounded reader rather than trusting one.
- **What survives, and it is one operation.** `splice_app1` stays for in-place rewrite of a finished file, which is `alt`, `dup`, and the exchange retitle. There is no alternative to it: re-encoding is lossy generation on generation, costs a decode and an encode per caption, and moves the perceptual hash — `stamping_does_not_move_the_perceptual_hash` is the invariant that lets the dedupe index survive a caption pass, so re-encoding is not a shortcut, it is a different and worse program.
- **Not a dependency swap.** `little_exif` and `exifkit` are both real and both wrong here; they are rejected below rather than left to be re-litigated.
- **Tests**: the byte-identical-restamp and header-preservation tests move to the paths that still splice; a new-file assertion becomes "the packet in the file the encoder wrote reads back as the same provenance"; the unstamped-and-keep-going branch keeps its test under the encoder path.

## Step 4 — jiff, and the hand-written calendar goes

- **What it replaces**: `civil_from_days`, `days_from_civil`, `days_in_month`, `normalize_exif`, `epoch_from_stamp`, `exif_datetime` — the calendar, which is roughly half of `naming.rs` and the only part of it that could be quietly wrong.
- **What it does not**: `offset()`'s quarter-hour vote, which no crate does; `from_fallback`, which is a question about our own rows; `taken_at`'s `YYYYMMDD-HHMMSS` spelling, which is what makes a directory listing a timeline for `photo-frame`; and `output_stem`/`variant`'s ordering rule.
- **Timezone-naive on purpose.** `civil` types and a strtime parse of `%Y:%m:%d %H:%M:%S`, with the timezone database off — pulling a tzdb would tempt exactly the conversions the library votes its way out of. Confirm the feature spelling against the version pinned; the requirement is "no tzdb," not a particular feature name.
- **First run**: nothing. `taken_at` is unchanged in both spelling and value, which is the thing to assert.
- **Tests**: the existing round-trip and junk-rejection tests carry over unchanged — `20240231` comes back `None`, not March 2 — and the strictness that is ours (the 1970..2200 window, the rejection of junk on read but not on write) stays ours, explicit, at the boundary.

## Step 5 — the cross-check reports instead of repairing

- **The narrowing.** `Finding::Disagrees` stops having a write. `rebuild` still reads every packet and prints the columns in dispute, `--dry-run` still exits non-zero on it, and the operator decides.
- **What is NOT in this step, because it is load-bearing.** The exchange path — `traded_places`, `already_traded`, `Manifest::exchange`, `HashIndex::swap_paths`, `retitle` — stays exactly as it is. Without it two sources that swap paths demote one keeper to `dup_exact` and buy the other a fresh decision: a name reshuffle that silently costs a keeper. That is a proof read from the bytes inside one transaction, not an audit repairing a discrepancy, and it is the reason `retitle` survives the rule above.
- **The rule this leaves**: a packet is rewritten as part of the transaction that changes a row's key, never as a consequence of the audit.
- **Tests**: `one_reader_reports_the_same_drift_at_both_costs` keeps its comparison and gains the assertion that a `Disagrees` finding is reported by a writing rebuild and leaves the row untouched; the exchange tests are unchanged, which is the point.

## Step 6 — `backfill` goes

- Three mechanisms answer "the questions changed": `cause`'s `Reask`, the reclassification pass when the criteria fingerprint moves, and a 531-line command that asks one question of the keepers. The first two are derived from state and run inside an ordinary `ingest`. The third is a command nobody can be expected to know the name of, for a debt the run already sees.
- **What is lost** is the ability to re-ask one question *without* re-decoding sources, and the `--all` re-calibration pass. Both are real for a library that has already been through a question change — this one has. The answer for a library that size is `ingest` with the questions it now asks, which costs encodes it would have paid anyway the next time a decoder or a threshold moves.
- **First run**: keepers that owe a question are queued by `Reask`, as they already are.
- **Deletes**: `backfill.rs`, the `Cmd::Backfill` arm, `Manifest::backfill_targets`, `keepers_predating` if nothing else reads it, and `Prompt::asking_one` if the exchange path is its last caller — checked, not assumed.

## Step 7 — the folders are read again at the end of a run

Carried unchanged, including its reasoning, from the two-doors plan. Second `Recon::reconcile` after the worker joins and before `retire`, merged into the run's existing `Recon` rather than kept beside it, before `settle_occasions` and `stamp_clusters` because a move flips a row between groupable and not, and before the captions because a hand that hid a keeper mid-run does not want it described. `--dry-run` stays exempt. The closing folder count means "what the run settled" and "what it still cannot," which stops being a choice between two numbers.

- **The correction on record**: an alternative was floated — check folder membership inside `process_one`, just before placing — and rejected on the plan's own argument, which is sound: the reclassification, the occasions, the clusters and the captions all compute off the front snapshot, so narrowing the race for one placement while leaving them stale is a worse inconsistency than the one it removes. One sweep more, once, after the writes.
- **The irreducible limit stays stated**: a gesture arriving while the second read is itself walking is still missed. The promise moves from "before the run" to "before the end of the run," which is strictly better and not complete, and README and `photo-frame`'s caveats are deleted in favor of that sentence.
- **Still wants a measurement, not an argument**: whether the second sweep skips the packet-openings for unclaimed names. It would make the sweep a pure `stat` pass, and would miss the numbered-collision case the cheap pass exists for.

## Step 8 — `pipeline.rs` becomes what it already is, and the docs

- **The split.** `reclassify`, `describe_keepers`, `name_occasions`, `settle_occasions`, `stamp_clusters` and the caption policy leave `pipeline.rs`; each already has its own little struct and its own argument about ordering. Keep `ingest(cfg, opts, judge, writer)` as the seam the tests and `rebuild` build libraries through, and keep the ordering argument — it is the content of the file and it belongs in a comment above the calls, not spread across six `///` blocks.
- **The formatters.** `Summary` has eight of them and `main.rs` is 735 lines of presentation. One `kv` helper, one formatter per report, and the in-progress line reads off the same table.
- **The docs.** `plan-v1` … `plan-v5` describe states the code no longer has and sit beside `design.md`, which already is the decision record. They go to history. `design.md` gains the two tables above and loses the prose they replace; README's flag-by-flag explanations lose the second paragraph each.

## Landing order

1 → 2 → 3 → 4 → 6 → 5 → 7 → 8.

The gate first, because every step after it reasons about rows it can assume are current, and because it is the one step that deletes code without changing behavior. `corrupt` next: it is the item that is silently wrong today. The encoder and jiff are independent of everything and of each other. `backfill` before step 5, so the audit is narrowed once the command that duplicates it is gone. The second read is last of the behavior changes because it reasons about the queue's statuses, and it wants them settled. The split goes last so it moves the final shape rather than an intermediate one.

## What it ends at

| | before | after |
|---|---|---|
| a file that will not decode | re-read, re-decoded, re-recorded every run, forever, exiting zero | once, then left alone; re-read when its bytes change |
| `Status::Error` means | any failure | a request that did not come off |
| an old library | parsed defensively, read by every reader | refused at the door, `rebuild` is the way forward |
| a packet contradicting its row | repaired silently | reported, decided by a person |
| who may rewrite a finished JPEG | four things | three, and the rule is written down |
| the calendar | hand-written | `jiff`, timezone-naive, `taken_at` unchanged |
| answers to "the questions changed" | three | two, both derived |
| a gesture landing mid-run | invisible to that run; README says don't | settled by that run |

## Carried, and named rather than scheduled

- Everything the two-doors plan carried that is not here: the dedup index's single lock, faces, embeddings over `alt`.
- **Encode and write failures are still retried forever.** Step 2 caps the decode because a bad file is permanently bad; a full disk is not. If an encode turns out to fail permanently on N files, the marker is the seam to widen and `corrupt` is the wrong status — the file is fine and the *destination* is not.
- **The occasion-naming ladder.** `ask_each`, `read_label`, `parse_label`, `name_field` and three refusal messages exist to get three words out of a small model that files nothing. The derivation stays if labels are wanted; the retry ladder is worth replacing with one strict parse and no answer rather than a guessed one. A judgment call about the wall, not a code question.
- **`src=` as origin story rather than row key.** If it were, the exchange retitle and `Disagrees{source}` both go, and renames would be settled by content hash — one decode instead of a proof. It would also mean a rebuilt library keys rows by the name a file had when we met it. Not free, not obviously wrong, and it wants the identity question answered deliberately rather than as a side effect of step 5.
- **The two clocks.** README's rough edge: EXIF capture times are local, the mtime fallback is UTC, and a `sqlite3` query over `taken_at` compares both. Step 4 makes the arithmetic addressable; it does not make the two bases one.
- **`img-parts`.** Considered for the marker walk and declined: it is a fine crate doing one operation that ~200 tested lines already do, and step 3 shrinks the operation to three call sites. Revisit if a third container ever needs splicing.

## Rejected, so nobody re-litigates them

- **Handing the EXIF writer to a crate.** `little_exif` is ~9,000 lines plus `log` and its model is read-whole-file, set tags, write-whole-file; `exifkit` is pre-1.0 with an API that says so. Our requirements are narrow and strict — one fixed tag layout, byte-identical restamping, a stamp that provably does not move the perceptual hash — and they are held by tests in this tree. Trading them for somebody else's release cadence buys about 400 lines and costs the guarantees the whole data model sits on.
- **Making the manifest authoritative, or thinning the packet.** The packet is what makes `photo-frame` independent, what makes a dragged file an answer, and what stops a rebuild re-buying 10–30% of a library in model calls. Sufficiency stays.
- **Re-encoding to update a field.** Lossy generation on generation, a decode and an encode per caption, and a moved perceptual hash, which invalidates the index that keeps a re-run cheap.
- **An attempt count on the row** (`tries = 3`). A tracker answer to a state question: a column, an increment, a threshold, and it still cannot tell a corrupt file from a sleeping server.
- **Reading the folders inside `process_one`.** See step 7. Narrowing one file's window while the row-level passes run off the stale snapshot is the worse inconsistency.
- **Making the second read report only.** A gesture the run could see and did not apply is a finding the operator settles by hand, in a folder, for something the tool was able to see.
- **A `--retry-errors` back.** Deleted in v5 because a failed request must retry without anybody remembering, and step 2 splits the case it gated rather than reopening it.
