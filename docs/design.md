# Why photo-collect works this way

The reasoning behind the choices [README.md](../README.md) makes. Each section there carries a one-line version and links here.

This is not a spec. Where the two disagree, the code is right and this document needs fixing. The plan in progress is [`PLAN.md`](../PLAN.md) in the repository root; [internals.md](internals.md) holds module-level implementation rationale. `docs/plan-v1.md` through `docs/plan-v4.md` are the retired records of the four phases the tool has had; they overlap this file, and they are where a decision's history lives rather than its current justification.

## The decision model

### Sixteen yes/no questions, not one multiple choice

A `choice`'s options are softmaxed against each other, so a child's birthday party would have to be *either* `child` or `occasion`, and the other nine tenths of the answer would be thrown away. Sixteen independent `noul` questions let it be both, and each keeps its own number to threshold.

A `noul` answer is read off one token, so a decision costs zero generated tokens per photo. That is the whole reason a 30,000-photo library is affordable on one machine, and it is also why captions need a different model: this one cannot say anything that is not one of those sixteen answers.

### Every question is answerable from the frame alone

By someone who has never met the photographer. That is why there is no `travel` question: the same beach is a holiday or a Tuesday, and only you know which. It is why `occasion` asks whether a celebration is *visible* — cake and candles, decorations, a gown, a stage, medals — rather than whether the photo was taken at one. The rest of an occasion is not in any frame; it comes out of capture times clustering, and that is [derived](#occasions) rather than asked.

### Conditions are not categories

`blur` and `sensitive` judge the photo itself; the other fourteen describe what it is of. Nobody browses a library for `blur`, so the two conditions are stored as probabilities and never listed as names.

### Exclusion is a list you configure, not a keeper score

Nothing is excluded for being unrecognised. Only the questions on `[model] exclude_categories` are read when a photo is decided, so a wrong `nature` score never sends anyone a photo, and a sunset over a parking lot — something these sixteen questions have no word for — is kept, as it should be. Discarding a photo for a gap in the question set is the one thing a photo should never be blamed for.

Which answers count as bad is a fact about your library, so it belongs in config rather than in arithmetic. A keeper score would do the opposite: the categories overlap heavily, so "the strongest subject wins" makes the decision turn on which of `child`, `occasion` and `food` happened to score highest.

A typo in the list fails at startup naming the known questions, because `blurr` would otherwise exclude nothing, quietly, forever.

### Why there is no queue

An answer inside the review band used to go to a `review/` folder for a person to work through. It is gone: a photo whose answers clear no bar is excluded, and goes to `exclude/`.

A queue is a decision deferred, and a deferred decision is one nobody is obliged to make. The pile does not shrink, `stats` cannot count it as either kept or gone, and every other part of the tool has to say which of the two it is — the caption pass would happily spend a night describing photos that are waiting in a folder to be thrown out. "Unsure" turned out not to be a third state of a photo but a property of the answers, and a property of the answers belongs in the probabilities, where it can be re-read against a different threshold without asking the model again.

What makes this safe rather than merely tidier is that an exclusion keeps its JPEG and carries those probabilities inside it: the appeal is a drag into `final/`, no conversation with a model, and the row goes on showing what the model said next to what you did with it. A wrong threshold is therefore a config edit and a re-run — see [why re-running is cheap](#why-re-running-is-cheap-the-cache-key-and-the-cascade).

What is *not* an answer about a photo is a run that could not ask one. A refused connection or a reply that will not parse is recorded as `error` and never routed to `exclude/`: without that line, one bad afternoon with `llama-server` would file a few thousand photos into the folder the operator is told is out of the library. And it gets no folder of its own either, because there is nothing in it to file — the source is untouched, the reason is on the row, and the next run asks again.

### Why the categories are descriptive only

Nothing routes a photo on the strength of being `food` or `urban`, so a wrong category costs you a bad query and never a photo. The cost is that `stats` is only as good as the labels, and the labels are a small model's first guess at your life.

## Why the folders are the interface

You never need SQL, or this tool, to correct a decision: move a JPEG and the folder it ends up in *is* the answer. That is what makes the library auditable with `ls`, and it is why there are exactly two folders and no third.

The split between `status` and `decision` is what makes the gesture expressive enough. The folder says who acted on the photo and the row keeps both:

- A model exclusion goes to `exclude/` with `decision=exclude`.
- A photo you drag there also goes to `exclude/`, and keeps whatever `decision` it had — which is how `decisions.tsv` can print `keep by hand` beside the model's opinion, rather than overwriting it.

A failure is deliberately *not* one of the two things a file can answer with, and it therefore has no folder: a photo the model was not asked about is not a decision about the photo. Putting one in `exclude/` would let a stalled server clear a library out; giving it a folder of its own made a file that said more than its row did, a folder a hand must not answer with, and a page of prose in three documents explaining why it was not an answer. It is a to-do item, and a to-do item is a row.

So `status=placed` means exactly one folder now: a photo still in the library is in `final/`, and there is no second place one can be standing.

### Why a missing file is made, in either folder

A row that names a folder and has no JPEG in it is owed one, and owed it in the folder it names. That is one rule covering both folders, and it replaced two: a deleted keeper was re-created because the manifest could not tell a mistake from a tidy-up, and a deleted exclusion was left deleted because emptying `exclude/` was supposed to mean "confirmed, and I want the space back".

Two placement rules is what that asymmetry cost — plus the exception in the audit that had to know it, plus a record beside the photos whose only job was to survive the deletion of the thing it recorded. One rule is: **a target that is not there is made.** Re-creating one is a decode and an encode and no model call at all, because the folder, the word and the probabilities are all in the row. Space is reclaimed by deleting the *original*, which this tool never touches.

The content hash is what makes the reuse honest. A source whose bytes moved is a different photo, and the stored answers describe the old one, so a row is only re-rendered when its `sha256` still matches the file it is being written from. `--re-ask` is the one flag whose meaning is that the record itself is in doubt, and it is the only one that goes back to the model instead of to the row.

### Why the word in the row is copied rather than recomputed

A photo a person dragged into `exclude/` carries `decision=keep` under an `excluded` status, and that disagreement is the only evidence in the library that a hand spoke. So a refill copies the word out of the row rather than running the stored probabilities through the classifier again — which would read the person straight back out of the record and put the photo in `final/`. The same rule is why `audit::decision_in` settles a folder from the folder, and is why `rebuild` does too.

Which makes one thing load-bearing: *which* row a refill reads. A renamed folder leaves two — the path the source turned up under, which the manifest has never seen and so has nothing to say, and the row that holds the answer, which only becomes that path's partway through the run. Reading the first is silent and looks like success: the photo gets its JPEG back, in the other folder, on the strength of a model call the run never mentioned. That is why [`crate::pipeline::Moved::Renamed`] carries the row it moved rather than letting the one read at the top of the pass stand.

### Why the disk outranks the manifest

A row that says `placed` is only skipped while its JPEG is actually there. Files you move or delete by hand are re-created on the next run instead of being quietly missing forever. What a run prints follows the folders for the same reason: `folders: accept 4 · exclude 11` counts files that are not where their rows point, never decisions the database happens to hold.

Failing never costs you work already done either: a photo placed on an earlier run keeps its JPEG and keeps its row — the run overwrites the failure and the reason onto the row it already had, and gives back its slot in the dedup index so its burst-mates are not filed as duplicates of a photo that was never placed. What it does change is the row's status, and that is a real disagreement for as long as it lasts: the file is standing in `final/` and the row calls the photo unfinished. Nothing merges the two behind your back, which is why `check` prints the pair as `unfiled` and names `--retry-errors` as the way to settle it.

## Why re-running is cheap: the cache key and the cascade

The manifest keys every source file by `(path, size, mtime)`. That is a cache, and a cache goes stale in three different ways, which is what the cascade costs each one separately:

| what changed | what it costs |
|---|---|
| nothing but `(size, mtime)` | one read and one hash, then the row is re-keyed |
| the source's path | the same hash, the row that owns the JPEG follows it, and the packet is rewritten. No re-encode, no model call |
| the bytes, or nothing matched | the real pass: decode, encode, decide |

The hash is asked only of a file that is here because its row's cache key moved. `--re-ask`, an undecided keeper, a missing JPEG, a photo that errored: those are answers a matching hash cannot give, and they are never talked out of the work.

The middle row is the one that used to be a silent loss — the renamed folder, where the dedup index answered to the row under the old path and the photo was filed `dup_exact` of a row the same run then retired.

### Why renaming is answered by name as much as by hash

A folder rename changes every directory and nobody's file name, and a keeper shares its content hash with the copies folded into it, so the row that ends in the same name is the row the file left. A row that admits it does not know where its source is — the key a rebuild writes when the share was not mounted — is exempt from the proof, because a real path is always better than a placeholder.

### Why a provable move is always taken

An earlier rule insisted the row be finished — that it own a JPEG — before it could follow its source. That left the same loss open by a third door: a photo whose only row was a failure declined the move for want of a file to show (which is every failure, since a failure writes nothing at all), and the index answered for its bytes with that very row a moment before it was retired.

Now a move is always taken when it can be proved, and the row's state decides only what happens next — a keeper is done, a row still owed a photo gets it written in the same run, keeping its hashes, its caption and its session instead of trading them for a duplicate row.

### Why an unmounted root is read as neither moved nor deleted

A move is only believed when the run can vouch for the folder it left. A root that is missing, or that exists with nothing mounted on it, holds every path in it "missing" as far as this run can see, so neither a rename nor a `gone` is read out of that silence. An unmounted drive is not a library that moved, and it is not a library that was deleted either.

The same instinct covers `sources`: a root that could not be scanned is skipped with a warning and its rows left alone, so the drives that *are* mounted still get ingested. An empty root — a mountpoint with nothing on it — is not evidence that you deleted the drive.

### Why `--from-files` exists

It is the flag for the week you have reason to doubt the manifest itself: the dedup index is built by reading the output folders — each keeper's own `sha=` and `phash=` — instead of the `photos` table, so the run cannot be steered by a database that has gone wrong. Nothing else changes; the rows are still read and written, because they hold the decisions and the captions and there is no cheaper place for them.

Files whose packet cannot name a source — a `none` library, or a `dir=` digest with nothing mounted to resolve it — are still indexed, under the placeholder key they resolve to. Leaving them out would re-encode the very library you ran the flag to avoid re-encoding. The printed count says how much of what was read is standing in for itself; it is not subtracted from the first number.

The `dup=` lines are deliberately not read: an exact copy shares its keeper's hash, so it is already answered for, while a near-duplicate's own hash is not in the line at all — only its distance from the keeper, which describes a pair and cannot be a lookup key. A near-duplicate source turned up under `--from-files` is caught by the perceptual hash instead, one decode and no model call.

## Why a build with fewer decoders never costs a photo

Either optional feature only ever adds. A build with one decoder fewer never undoes what a build with it placed: a photo already sitting in `final/` keeps its JPEG, its decision and its capture time when a stripped binary walks over it, `--re-ask` included. That flag requeues every placed row, so without this rule it would hand every HEIC and every RAW in the library to a decoder that is not there — which is a fact about the reader rather than about the photo.

`unsupported` is therefore the one manifest status that describes the *binary*, and the reason its row writes `format`: "which decoder was missing" is the question a later run has to ask to know that a HEIC row waits on `heic` and a RAW row on `raw`. `ingest` retries each exactly when this build can decode it, so rebuilding with the feature is the whole migration — no import, no re-index.

A RAW is recorded `unsupported` *before its bytes are read*, so a library full of RAW costs a default build a row per file and nothing else.

And the count of what is waiting lives in the rows, not in the run that noticed it, so it survives to the runs that did nothing: an idle ingest ends `nothing to do · 3140 rows this build cannot read`, and `stats` prints it. Without that, the steady state of a library this build cannot fully read is a tool that says nothing is left to do — the one thing the summary line must never say.

## Why `status` is a type

Seven values are the whole vocabulary — `placed`, `dup_exact`, `dup_near`, `unsupported`, `error`, `gone`, `excluded` — and they are `manifest::Status`, with `is_terminal` and `is_groupable`, rather than seven strings each caller was supposed to remember. The terminal rules (the two duplicates and `excluded` are never requeued, never reopened by `--re-ask`) are enforced by the compiler instead of by prose. Which two of them name a folder is the other half, and it lives on the folder side instead — `dirs::Folder::of_status`, the exact inverse of `Folder::status` — because "this row is a folder's row" is what decides both whether `check` may report a missing file and where a refilled JPEG goes. The column is unchanged: still the same TEXT `sqlite3` has always answered to.

A row whose `status` this build has no name for is reported as `unread row` and left exactly as it is — not weighed by `stats`, not grouped into an occasion, not retired as `gone`, not moved. Nor does one of them stop a run: reading such a row fails, so `ingest` asks which rows it cannot read once, up front, steps over those and finishes the rest of the library. A stale value a retired build left behind costs a run a photo, not the run.

## Provenance in the JPEG

### Why the packet is spliced in rather than handed to the encoder

Because stamping then touches no pixel data: re-stamping a file is not re-compressing it, and the perceptual hash of a stamped photo is exactly the hash of the unstamped one. That is what lets a later pass revisit a keeper it already wrote — the caption pass, and the cluster pass that names a keeper's duplicates — merging what it learned into the packet rather than replacing it, so the hashes already in there survive the visit. Both compare bytes before writing, so a run that learned nothing leaves a file alone rather than rewriting it with what it already said.

### Why the models are never sent any of it

The packet goes in on the way to disk. `[model].url` can name a machine that is not yours, so the bytes POSTed for a decision — and the bytes `--describe` reads back off `out_path` — are the JPEG with no EXIF segment in them at all.

### Why nothing about the camera survives

The encoder starts from raw pixels, so no makernote, camera serial, lens data or GPS reaches an output, and nothing in a file is a claim about the device that took the photo. What is embedded is what this tool measured.

### Why `name` is the default identity

A library assembled from `Ann`, `Alan`, `Rebecca` and `Alan` puts four people's names and folder habits into the path, along with event names like `example-event-c`, and none of that is yours to publish in a JPEG that leaves the house — while the part left in the clear, a camera's file counter, says nothing. `plain` is one flag away for the run where you want to see where things came from.

The default is also chosen so it loosens for free: `name` today can become `plain` next year without touching a file, whereas `plain` today is already inside every JPEG you wrote, and inside every one you mailed.

### Why the directory is salted

A `dir=` is `sha256(salt ‖ absolute parent directory)`, first sixteen hex digits. The salt is why one cannot be worked back into a path by somebody holding a single keeper: photo paths are close to the worst input for a dictionary attack — a username plus ordinary words like `Pictures`, `Dropbox`, `2024` confirms a candidate — and salted, reversing one requires having your database.

Which is why plain `stats` does not print the salt: that output is exactly what gets pasted into a bug report beside the JPEG it is about, and the digest hides a path only while the salt is somewhere else. `stats --show-salt` prints it, because there does have to be one place to back it up from.

Losing the salt is not losing photos: every source looks new, every `sha=` still matches, and one pass of reads — no decode, no encode, no model call — rewrites the digests that no longer resolve. Moving or renaming the share costs the same pass. That tax is accepted rather than papered over. Both recoveries are just what `ingest` does on its own: a source whose `(path, size, mtime)` no longer matches is hashed once, and the hash either names a row that already owns a JPEG — which the row then follows, rename, no re-encode — or it does not. A `dir=` with no source tree mounted to resolve against is written down as the digest it is, waiting for the run that finds the folder.

### Why a file's identity form is read from the file, not from config

Whichever form a file was written in is told by the keys inside it, never by what config currently says, so changing `[output].identity` moves the library forward lazily: files keep what they say until they are rewritten for a reason that already existed. Worth knowing which rewrites those are — a caption pass merges into the packet already in the file, so `--describe` never adopts a newly configured form, while `--re-ask` re-encodes from the source and does.

### Why `none` costs a rebuild its duplicates

A duplicate's whole identity in that form is its content hash, which for an exact copy *is* the keeper's hash, so the two cannot be told apart and a rebuilt `none` library comes back with keepers and no duplicate rows. Nothing is invented to break that tie. The next ingest re-meets those sources and files them by hash again, which costs a read and no model call — but `rebuild`'s `duplicate paths` count is 0 for such a library, and that is the mode's price, not a bug to report.

### Why the manifest holds only one thing nothing can recompute

The path salt — a library-wide value with no photo to live in, which is why `stats --show-salt` reports it. Everything the manifest knows about a *photo* is either inside that photo's file or written out beside the folders. The one exception is `photos.landmark`, which lives only in the database: recoverable only by paying for the caption again, and not worth a field in a JPEG for something that should never be trusted as a fact.

## The two records beside the photos

A keeper carries its own record. Three things have no keeper to carry them: the exclusions, the failures, and the names you gave your sessions. So they are written out as two tab-separated files in the parent of `exclude/`.

They are **generated, never maintained** — a rendering of the manifest, one query and one write each, at the end of every run. There is nothing to merge and nothing to keep in step by hand. Neither is rewritten unless its bytes changed, so a run that learned nothing leaves both files' mtimes where they were.

They are one file for both `decisions.tsv` and `occasions.tsv` in the *same* directory because `[paths]` lets `final` and `exclude` sit on two mounts, and a record split across them is two records.

### Why `reason` says who acted

Because the file is read by a human trying to remember why four hundred receipts left the library. `exclude(blur)` is the model, spelled out of the stored probabilities rather than recorded beside them; `keep by hand` is a photo you dragged into `exclude/` yourself, with the model's opinion left visible beside it; `too small: 600x800` is the size floor; and a failure prints its own error text rather than a decision from an earlier attempt that did decide.

`recorded` is when the manifest last wrote the row. A model's decision and a size-floor exclusion are stamped as they happen; a hand is stamped by the run that *notices* the file has moved, which is the next one — the tool is not watching the folders while you drag.

### Why the records follow `[output].identity`

Same as a JPEG does. That is deliberate: `decisions.tsv` sits next to `exclude/`, and a list of what you excluded is the most sensitive artifact in the tree rather than the least. Worth knowing the edge that comes with it — tightening `[output].identity` to `none` rewrites the record with less in it, because it is a rendering and not a log. The previous render's basenames are gone from the file, though nothing is lost that the database does not still have.

### What they cannot do

They cannot remember a decision nobody recorded. An exclusion whose JPEG is gone *and* whose line has been deleted from `decisions.tsv` by hand is a decision nobody made any more, and the next run asks the model about that photo again.

## Why `rebuild` is the test, not the recovery

The claim the library is built on is that a photo's row knows nothing that is not inside the photo's file or in the two records. `rebuild` is that claim made testable: it writes a fresh database out of the output folders and the two `.tsv` files alone, and the counts it prints are where a step above it has a bug.

Four rules follow from that:

- **It inherits the salt rather than minting one.** A second salt would orphan every `dir=` in the library, which is the one outcome this command is forbidden. A rebuild with no database to inherit from refuses until `stats --show-salt`'s value is handed to it with `--salt`. That flag is also an override when a database exists and disagrees, and says so when it is used: `--from` is precisely the case where the manifest on disk may describe a different library than the folders being read, and taking the flag while quietly using the other value would leave your stated intent with no record.
- **The database it replaces is kept** beside the new one under a timestamped name. A recovery that silently moved the old manifest is a recovery nobody trusts the second time.
- **A folder holding nothing this tool wrote is refused** rather than recorded as an empty library.
- **An unknown `status` in `decisions.tsv` is a refusal, not a skipped line.** That file is the only place an exclusion whose JPEG has since been deleted still exists, so a dropped line is a decision lost under a count that printed fine. It is also the one way an older binary can refuse a library a newer one wrote: rebuild with the build that knows the status.

### What does not come back

The answers for a keeper whose file is gone. An exclusion whose JPEG *and* `decisions.tsv` line went together. `landmark`. And, for a photo with no JPEG of its own — a duplicate its keeper answers for, a failure that left no file — the numbers of the source file itself: its size, its mtime, and the format it was read as.

A content hash survives both ways, because the keeper's list carries one for every copy it stands for and `decisions.tsv` has a column for it, and a failure's perceptual hash comes back with it while a duplicate's does not. Nothing beside the folders ever read those sources, so nothing beside the folders can say what they were; the next ingest re-meets each one, puts the row back the way it was, and costs one read per photo and no model call.

## Occasions

### Why sessions are derived, not asked

The `occasion` question asks whether a celebration is *visible* — cake, decorations, a stage. It cannot tell you which photos are from the party, and no question can: that fact is in none of the four hundred frames, it is in the fact that they came off one camera between one lunch and one dinner. So it is derived from capture times instead.

### Why one column, and no sessions table

`photos.occasion_id`, and `GROUP BY occasion_id` is the listing. Not a category (it never appears in the `stats` tally), not a folder, not an album tree.

A session's id is its first photo's own timestamp — `20240615-180000` — spelled exactly the way the JPEGs were named, so an id and the files under it read alike, and the `18:00→21:10` on the line starts where the id says it starts. That span is read on the id's clock and only the id's clock: a session can hold a photo whose name came off the other one — a scan, a file a restore redated — and that photo is listed by name without stretching the evening. The id itself needs no storage anywhere: it is derived from `taken_at`, which now lives in the filename, the manifest, and `DateTimeOriginal`.

### Why nothing is decided by a session

No photo changes folder, category, or decision because of the session it landed in. A session is metadata, and the only way to move a photo between sessions is the one you already have: move the file. That is what keeps the step cheap to undo, and cheap to change your mind about — both numbers are config, and the value is recomputable.

Hand moves are picked up by the next pass: a JPEG dragged into `exclude/` leaves its session and stops counting toward `min_photos` (so a session can dissolve below the threshold once someone starts vetting it), and one dragged back rejoins.

### The timezone problem, solved by derivation

EXIF stamps are local and the mtime fallback is UTC, so a folder that mixes the two reads as two different afternoons. Nothing needs configuring: recomputing the fallback for a row returns exactly its stored `taken_at` when that row came from the fallback rather than from EXIF, which is how a row says which clock it used. The library's offset is then the most common difference between the EXIF stamps and their `mtime_ns`, bucketed to the nearest quarter hour so every real zone is representable and a few seconds of shutter-to-write drift is noise. No timezone database, no config key, no column recording what can be measured.

That vote is `naming::offset`, and it sits beside the stamp functions that write the two bases rather than inside the one pass that first needed it: it is the library's answer to "how off is this clock", and a second derivation of it somewhere else would be the same question answered twice. It stays a derivation because a value measured wrong can be measured again, where one *stored* wrong is a lie with a timestamp on it.

The cost is a reader outside the tool: a `sqlite3` query over `taken_at` has no such function to call, so comparing two such rows is still comparing two clocks.

### Two honest edges about time

A photo with **no** EXIF is positioned by its mtime and nothing else, so if a copy or a restore rewrote that mtime it lands on the day it was copied and drops out as the singleton it now looks like — the honest answer to a photo that no longer knows when it was taken. A photo *with* EXIF is unaffected: its own stamp places it, and one rewritten mtime is one lost vote rather than a moved library.

A library photographed in two zones gets the majority's offset, so the minority's photos shift as a block: each stretch stays internally consistent and it is the boundaries that move, which is the failure a human notices and fixes by moving a file. Daylight savings is the same arithmetic an hour wide, and unlike two zones it reaches almost every library: half a year's EXIF stamps sit an hour from the offset the rest of the library voted for. It costs little because a whole season moves together, so sessions stay whole — the hour only shows where a photo with no EXIF happens to sit within an hour of a gap limit, and it takes that to split an evening or merge two.

### Why a label is its own table, and stays out of the JPEGs

A session's label is the one thing here a model cannot be trusted with and a database cannot derive, so it is one row of `occasion_names(occasion_id, name, suggested, confirmed_at)` rather than a column on `photos`. On the row it would repeat four hundred times and disagree with itself the first time one of them was edited.

And it stays out of the JPEGs for the opposite reason: one label over three hundred photos means a rename is three hundred file writes, and a sweep that dies halfway leaves a library disagreeing with itself with no way to tell which copy is right. A caption goes *in* a file because it belongs to one photo; a session name goes *beside* them, into `occasions.tsv`, where renaming it is one write.

### Why `--suggest` asks about the library, not the photographs

One request's worth of text per session, no images: the session's dominant categories with their counts, an even sweep of a dozen of its captions, and whatever landmarks those captions claimed. That is what makes the step cheap enough to run over a whole library and good enough to accept.

### Why a guess is only saved when it is a guess

`suggested` is the resume marker, so storing the wrong thing retires a session from every later sweep. Three replies are refused rather than written: a model that wrote `NAME:` and then nothing (`Sure!` is not an afternoon's name), a model that declined (`none`, `N/A`, `none visible.` — the same list `photos.landmark` uses for the same reason), and a reply with no label in it at all. Each is counted as a failure and asked again next run.

The known cost of sharing that decline rule: a label that *begins* with the word — `no party, just dinner` — reads as a decline, so it is counted rather than stored, and `--name` writes it directly.

### Why nothing but a human writes `name`

`set_suggestion` leaves the column out of its `UPDATE` rather than remembering to, so a pass cannot overwrite a human's answer even on a re-run. `--suggest` skips a session that has a name, and skips one that already has a guess — the same shape `alt` is, so you can interrupt a 400-session sweep and finish it later. `--name` together with `--suggest` is refused: doing both in one command would have the model name the afternoon and you approve it sight unseen, which is the one thing the two columns exist to prevent.

A `?` in the listing is the whole difference between the two columns made visible — a suggestion prints with a `?` on the front and a confirmed name prints plain, because that has to survive being pasted into a screenshot.

### Why `--name` only writes to the session you are looking at

A label is written to the listing, and only when the listing is one session — so the id has to be one the grouper produced *and* one on your screen. A typo is not a mislabelled afternoon, it is an error that tells you to pass `--session <ID>` or narrow with `--since`. An id typed from memory is forgiven its punctuation, since an exact match cannot sort wrong: `--session 2024-06-15 18:00` finds `20240615-180000`.

### Why an orphaned label is kept rather than pruned

A session that later gains an earlier photo gets a new id, which leaves its name attached to the old one. The row is kept: deleting the only value in the database that no pass can recompute is the worse error, and an id that comes back brings its label with it. Until then it is on no listing and counted nowhere. That makes this the query for seeing them, and `occasions --session <NEW ID> --name "..."` the way to move one:

```sh
sqlite3 $XDG_STATE_HOME/photo-collect/db.sqlite3 \
  'SELECT occasion_id, name, datetime(confirmed_at, "localtime") FROM occasion_names'
```

`confirmed_at` is recorded on the same principle — it costs nothing at the moment of the write and cannot be recovered afterwards, and "was this agreed to last week or in 2024?" is otherwise unanswerable about a label. No listing prints it and no filter uses it; its readers are `occasions.tsv`, so a label's provenance survives a lost manifest, and the query above.

## Captions

### Why a second model, and why it is not defaulted

Sixteen yes/no questions is a model that reads probabilities off one token — zero generated tokens per photo, and no way to say anything that is not one of those sixteen. A caption needs a generative head: a vision-language model served by the *same* `llama-server` binary on its ordinary OpenAI-compatible `/v1/chat/completions`. Two config sections because two models — and `[describe].url` deliberately does not default to `[model].url`, because pointing it at d1-2B would fail every photo in a way that looks like a broken server.

### Why the pass is opt-in, keepers-only, and last

Cost is a different order of magnitude from the decision pass: a decision request generates no tokens and a caption generates tens. Captioning the pile that is about to be excluded is pure waste, so the pass runs over keepers only, after placement and after the folders have been settled.

### Why `NULL` is the resume marker

`photos.alt` is nullable and NULL means *never asked*, the same rule as `answers` and `occasion_id`. Kill the run, start it again, it picks up where it stopped, working the oldest photos first so a backfill you interrupt has covered your history rather than last weekend. A generation that fails leaves the photo exactly as it was and adds one to the failure count, which is what makes the next `--describe` try it again rather than treating it as finished.

A *reprocess* — a touched mtime, a `--re-ask`, a JPEG deleted and re-created — does not cost you the caption either: the ingest's `upsert` writes the columns the ingest owns and leaves the two it does not.

### Why a wrong server costs eight requests, not the library

If keepers fail and *none* succeed, the pass stops after the eighth and tells you to check `[describe].url` and `[describe].name`. Keying on nothing-having-succeeded rather than on how the request failed is what makes that safe to act on: eight unreadable JPEGs in a thousand is a library, not a dead endpoint, and stopping there would cost the other nine hundred.

What it catches is the pairing — a URL pointed at the deciding model, a host that is merely routable, a name a server routing on the field answers 404 to — which spent one photo at a time would be discovered 33,000 times over several days, every one of those failures leaving `alt` NULL so the next run queued the whole lot again. Nothing is written when it stops.

### Why the landmark is a second claim and not a question

`photos.landmark` is the second line of the same reply — "name a recognisable landmark, or `none`" — so a place costs no extra request. `none` is stored as NULL, which keeps "looked, nothing recognisable" and "never looked" as one value instead of two that can disagree.

There is deliberately no `landmark` *question*: a `noul` question can only be wrong quietly, whereas "Golden Gate Bridge" printed beside a filename is a claim a human can see and reject. It is a hint everywhere downstream and never a fact.

### Why the prompt refuses to guess

No names, no brands, no relationships: the model has no way to know who these people are, and no step in this plan gives it one, so a caption has to live with "a woman". The prompt is a `const` in the binary and the sampling is greedy, so the same JPEG produces the same sentence on every run and a prompt change is a diff rather than a config edit someone made quietly.

The gate for trusting any of this is a human reading a dozen captions of their own photos for invented detail. A captioner that guesses is worse than no captioner, because the guess is stored as fact and read aloud to someone who cannot see the photo — which is also why the purpose here is **accessibility first**: alt text for a screen reader, and a sentence that survives a photo being emailed somewhere its filename cannot follow. Search is a bonus that falls out of having the text, not the reason to generate it.

Nothing is decided by a caption. Folders and the decision model still own placement. That is what makes the whole step cheap to undo.

## Why the search command is called `grep`

It matches the words the captioner happened to choose, and it is named for that rather than for something it does not do. Every term has to appear, `%` is a character rather than a wildcard, and the landmark is searched alongside the description.

Matching *meaning* wants an embedding of `alt` scanned by cosine distance — the same shape as the perceptual-hash index — which wants an embedding source this build does not have. That is the open question in `docs/plan-v4.md`; until it is answered the command is not named as though it did the smarter thing.

## Dedup

### Why the keeper is the row whose file exists, not the row `near_of` names

`near_of` records who owned the bytes when the duplicate was filed, and chains are real: a third copy gets filed against the second, whose row never had a file. So the cluster pass follows the chain to the first row with a live output. A cluster whose chain ends with no live file writes nothing and is reported as such rather than guessed at — and a failure has no output to be live, so a cluster whose keeper is currently a failure waits for the retry instead of being written into a JPEG nobody has decided anything about.

### Why the `dup=` list is capped at sixteen

Because it is a cache of identity and not the record of it: a source that is not listed looks new, gets read, and is caught by its perceptual hash — no encode, no model call, no file. The `+N more` line is not a name; a name always leads with sixty-four hex digits of sha, so the two are never confused.

### Which photo of a burst wins

Whichever one a worker reached first, not the sharpest or the earliest shot. Making that choice well wants a quality signal this build does not have.

## Model plumbing

- Sixteen reads cost more than three did, and llama.cpp sizes the KV prefix cache at 0 for decision models by default (`--cache-ram`), which means each question can re-prefill the image's tokens rather than riding the first question's prefill. Each question is its own prompt — the image plus that question — so what grows is the time, not the context you need from `-c`. If a run is slower than you expected, look at the server's cache before dropping questions.
- Connection trouble, 429 and 5xx are retried up to three times per photo; a 4xx is our payload's fault and is not retried. Read and connect timeouts are set, so a stalled server costs a recorded error instead of parking a worker forever.
- `/v1/systemone` reads label probabilities, so llama-server may need `--logprobs-mode raw_logprobs`, and we send `"state": null` with the image as the whole state — some checkpoints reject a null state. Either one wrong fails *every* photo rather than a few, which is why the README asks you to confirm both with one `curl` before a long run.

## Migrations are one-way doors

Every answer is stored per photo in one `answers` column as JSON, so tuning thresholds later is a manifest query rather than a re-run, and changing the question set is a code change rather than a schema migration. A row whose stored numbers name a question this build no longer asks simply claims nothing: a `pet` row asked when the question was `wildlife` has no `pet` in `stats` until `ingest --re-ask` asks it the set the build uses.

What *is* a one-way door is a change to the columns themselves: a binary from before one expects the columns it wrote and will not open the file afterwards. Copy `db.sqlite3` before the first run of a new build if you want the option of going back. It is cheap — the manifest is one file, and it holds provenance, not photos.

## Where the plans live

**The live plan is `PLAN.md`, and its own header says where it has got to** — read that, not this page, which goes stale one step at a time. `docs/` holds the retired record of each finished phase below.

`docs/plan-v4.md` is the most recent: "the seams". It changed no shape this tool has — it put a seam between the pipeline and the two models (`model.rs`'s `Judge` and `Writer`) so the decision path can be tested without a live server, made `status` a type so the terminal and excluded rules are enforced by the compiler rather than by prose, wrapped a whole library in one scenario test, split the audit and the folder resolution out of `pipeline.rs` into `audit.rs` and `dirs.rs` — which also gave the library's layout one owner instead of two — and said the rules that were written twice (the library's clock offset, how a source is spelled in a record) once. What it carries rather than schedules is named there with the reason each thing waits: a stored answer is not yet a resume marker, the perceptual index's single lock until a library makes it measurable, faces, and embeddings over `alt`.

`docs/plan-v3.md` is the retired record of the third phase: "the files are the record". All six of its steps are shipped — the EXIF writer and the splicer that puts provenance into a finished JPEG without re-compressing it, the identity form a JPEG names its source in, `read_provenance` and the three answers it gives, the cluster pass that names a keeper's duplicates, the two generated records beside the photos, and the cascade that decides when a source can be skipped without being read. With them is `photo-collect rebuild`, which is the *test* of that claim rather than a way to recover from it: a library read back out of its own files is the same library, and the counts it prints are where a step above that has a bug. Faces, deferred from v2, obeys the same rule when it lands and nothing else waits for it.

`docs/plan-v1.md` and `docs/plan-v2.md` are the retired records of the first two phases — why the state machine is shaped the way it is, what the dedup rules are for, the resolved decisions and the things still worth verifying against a real library. `plan-v2.md` is also where the deferred faces step still lives. When they disagree, the code is right and the document needs fixing.
