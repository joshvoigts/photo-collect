# Why photo-collect works this way

The reasoning behind the choices [README.md](../README.md) makes. Each section there carries a one-line version and links here.

This is not a spec. Where the two disagree, the code is right and this document needs fixing. The plan in progress is [plan.md](plan.md) — always at that path; a retired plan moves to [archive/](archive/) and the next one is written here; [internals.md](internals.md) holds module-level implementation rationale. [The archive](archive/) is where a decision's *history* lives rather than its current justification, and its table is what resolves the `v3 step 6` citations in code comments.

## The decision model

### Sixteen yes/no questions, not one multiple choice

A `choice`'s options are softmaxed against each other, so a child's birthday party would have to be *either* `child` or `occasion`, and the other nine tenths of the answer would be thrown away. Sixteen independent `noul` questions let it be both, and each keeps its own number to threshold.

A `noul` answer is read off one token, so a decision costs zero generated tokens per photo. That is the whole reason a 30,000-photo library is affordable on one machine, and it is also why captions need a different model: this one cannot say anything that is not one of those sixteen answers.

Adding a question is therefore cheap in the way that matters and expensive in one that is easy to miss. d1-2B answers any number of questions in a single pass, so the count is not a limit; the batch is, because a picture and every question's words are read together. Which means the cost of a question is its *prose*, and the discipline the question set inherits is short criteria — a question that needs a paragraph to be answered correctly is either asking two questions or is not answerable. A test holds the rendered set under the batch [README](../README.md#the-model-servers) tells people to start the server with, so the set runs out of room here rather than on someone's first run.

### Every question is answerable from the frame alone

By someone who has never met the photographer. That is why there is no `travel` question: the same beach is a holiday or a Tuesday, and only you know which. It is why `occasion` asks whether a celebration is *visible* — cake and candles, decorations, a gown, a stage, medals — rather than whether the photo was taken at one. The rest of an occasion is not in any frame; it comes out of capture times clustering, and that is [derived](#occasions) rather than asked. And it is why the sky question is called `golden_hour` rather than `sunset`: no frame tells you whether the sun is rising or setting, and the sun is often out of the picture altogether. What a stranger *can* answer from the photo is whether the light is low and warm, which is the thing you were browsing for in the first place, sun in frame or not.

### Conditions are not categories

`blur` and `sensitive` judge the photo itself; the other fourteen describe what it is of. Nobody browses a library for `blur`, so the two conditions are stored as probabilities and never listed as names.

### Two categories separated only by a count are one category

Answerable from the frame is one thing; *reliably* answered is another, and a boundary you have to enumerate to apply is the kind a 2B model gets wrong on the same photo twice. `urban` and `architecture` were exactly that: a street was one, a single building was the other, and the criteria said so out loud ("with no single building the point"). They are now `buildings`, and its criteria say the count is not the question.

Merging cost nothing the overlap was not already paying for, which is the general test for whether a merge is safe. A lighthouse on a coast fires `nature` too, so "one building, out in the world" was never the pair's to keep — it was already recorded, by the question that owns the coast.

### Renaming a category is a migration, not an edit

The id is not a label. It is the JSON key in every stored `answers` object, the same key inside every JPEG's `ans=`, and a word somebody may have written in `[model] exclude_categories`. So a category whose *meaning* changes has to take a new id, and this is the one way a question-set change can pass silently: widen `urban` in place, edit its criteria to cover interiors, and all 30,000 stored `urban` numbers stay — they answer a narrower question, and every check in the tool is satisfied, because `Answers::covers_current` only asks whether the key is present. Nothing re-asks them, `stats` prints confident categories derived from answers to a question nobody is asking, and there is no failure to notice.

A new id makes the same change honest by making it visible as debt: the rows now owe `buildings`, and the cheap way to settle that is `photo-collect backfill buildings` — one question per keeper, out of the JPEG the library already wrote — rather than the next `ingest` re-decoding the library and re-asking all sixteen. The retired keys stay in the rows and packets as history and are never read again, which is what the map-shaped `answers` column is for: a row asked under an older set "is simply not read for the retired questions, rather than needing somewhere to rot". No data migration, and no packet version bump — `ans=` keeps its shape.

The one thing an operator has to do by hand: a config naming a retired question now fails at startup, deliberately. A line that silently excluded nothing is the worse failure.

### Exclusion is a list you configure, not a keeper score

Nothing is excluded for being unrecognised. Only the questions on `[model] exclude_categories` are read when a photo is decided, so a wrong `nature` score never sends anyone a photo, and a kitchen shelf of jars — something no question here has a word for — is kept, as it should be. Discarding a photo for a gap in the question set is the one thing a photo should never be blamed for.

Which answers count as bad is a fact about your library, so it belongs in config rather than in arithmetic. A keeper score would do the opposite: the categories overlap heavily, so "the strongest subject wins" makes the decision turn on which of `child`, `occasion` and `food` happened to score highest.

A typo in the list fails at startup naming the known questions, because `blurr` would otherwise exclude nothing, quietly, forever.

### Why there is no queue

An answer inside the review band used to go to a `review/` folder for a person to work through. It is gone: a photo whose answers clear no bar is excluded, and goes to `exclude/`.

A queue is a decision deferred, and a deferred decision is one nobody is obliged to make. The pile does not shrink, `stats` cannot count it as either kept or gone, and every other part of the tool has to say which of the two it is — the caption pass would happily spend a night describing photos that are waiting in a folder to be thrown out. "Unsure" turned out not to be a third state of a photo but a property of the answers, and a property of the answers belongs in the probabilities, where it can be re-read against a different threshold without asking the model again.

What makes this safe rather than merely tidier is that an exclusion keeps its JPEG and carries those probabilities inside it: the appeal is a drag into `final/`, no conversation with a model, and the row goes on showing what the model said next to what you did with it. A wrong threshold is therefore a config edit and a re-run — see [why re-running is cheap](#why-re-running-is-cheap-the-cache-key-and-the-cascade).

What is *not* an answer about a photo is a run that could not ask one. A refused connection or a reply that will not parse is recorded as `error` and never routed to `exclude/`: without that line, one bad afternoon with `llama-server` would file a few thousand photos into the folder the operator is told is out of the library. And it gets no folder of its own either, because there is nothing in it to file — the source is untouched, the reason is on the row, and the next run asks again.

### Why the categories are descriptive only

Nothing routes a photo on the strength of being `food` or `buildings`, so a wrong category costs you a bad query and never a photo. The cost is that `stats` is only as good as the labels, and the labels are a small model's first guess at your life.

## Why the folders are the interface

You never need SQL, or this tool, to correct a decision: move a JPEG and the folder it ends up in *is* the answer. That is what makes the library auditable with `ls`, and it is why there are exactly two folders and no third.

**`thumbs/` is beside them and is not one of them.** It holds a small JPEG per keeper, and every argument for the two folders argues against counting it as a third: a folder is the record of what a person and the model decided, so a missing file in it is a hole in the record and a file in it that no row claims is a finding. A thumbnail is neither. It is derived from a keeper, nothing reads it back into a decision, and deleting the whole folder costs one run's decoding — which is why it hangs off the layout by its own accessor rather than joining the `Folder` enum, and why the sweeps that ask what a folder says about a photo never walk it. The same test that keeps a `rebuild` honest about an unclaimed JPEG in `final/` is the one that proves a wall full of thumbnails is invisible to it.

The split between `status` and `decision` is what makes the gesture expressive enough. The folder says who acted on the photo and the row keeps both:

- A model exclusion goes to `exclude/` with `decision=exclude`.
- A photo you drag there also goes to `exclude/`, and keeps whatever `decision` it had: a row whose `status` says excluded while its `decision` says `keep` *is* the hand, next to the model's opinion rather than over it.

A failure is deliberately *not* one of the two things a file can answer with, and it therefore has no folder: a photo the model was not asked about is not a decision about the photo. Putting one in `exclude/` would let a stalled server clear a library out; giving it a folder of its own made a file that said more than its row did, a folder a hand must not answer with, and a page of prose in three documents explaining why it was not an answer. It is a to-do item, and a to-do item is a row.

So `status=placed` means exactly one folder now: a photo still in the library is in `final/`, and there is no second place one can be standing.

### Why a missing file is made, in either folder

A row that names a folder and has no JPEG in it is owed one, and owed it in the folder it names. That is one rule covering both folders, and it replaced two: a deleted keeper was re-created because the manifest could not tell a mistake from a tidy-up, and a deleted exclusion was left deleted because emptying `exclude/` was supposed to mean "confirmed, and I want the space back".

Two placement rules is what that asymmetry cost — plus the exception in the audit that had to know it, plus a record beside the photos whose only job was to survive the deletion of the thing it recorded. One rule is: **a target that is not there is made.** A zero-byte file counts as not there — the shape an interrupted copy or a lost write leaves behind — so a name whose bytes never landed is treated as a hole rather than as finished output. Re-creating one is a decode and an encode and no model call at all, because the folder, the word and the probabilities are all in the row. The row that names a JPEG is written before the JPEG takes its name, so a run killed between the two leaves a row owing a file, which the next run fills from the row, rather than a published JPEG no row claims. Space is reclaimed by deleting the *original*, which this tool never touches.

The content hash is what makes the reuse honest. A source whose bytes moved is a different photo, and the stored answers describe the old one, so a row is only re-rendered when its `sha256` still matches the file it is being written from. The one case where the *record* rather than the file is in doubt is a row whose answers do not cover the questions this build asks — and it is the only reason a run goes back to a model instead of to the row.

### Why the word in the row is copied rather than recomputed

A photo a person dragged into `exclude/` carries `decision=keep` under an `excluded` status, and that disagreement is the only evidence in the library that a hand spoke. So a refill copies the word out of the row rather than running the stored probabilities through the classifier again — which would read the person straight back out of the record and put the photo in `final/`. The same rule is why `Folder::decision` settles a folder from the folder, and is why `rebuild` calls that one method too.

Which makes one thing load-bearing: *which* row a refill reads. A renamed folder leaves two — the path the source turned up under, which the manifest has never seen and so has nothing to say, and the row that holds the answer, which only becomes that path's partway through the run. Reading the first is silent and looks like success: the photo gets its JPEG back, in the other folder, on the strength of a model call the run never mentioned. That is why [`crate::pipeline::Moved::Renamed`] carries the row it moved rather than letting the one read at the top of the pass stand.

### Why the disk outranks the manifest

A row that says `placed` is only skipped while its JPEG is actually there. Files you move or delete by hand are re-created on the next run instead of being quietly missing forever. What a run prints follows the folders for the same reason: `wrote 15 (final 4 · exclude 11)` counts where the photos ended up, not what the database believes about them.

Failing never costs you work already done either: a photo placed on an earlier run keeps its JPEG and keeps its row — the run overwrites the failure and the reason onto the row it already had, and gives back its slot in the dedup index so its burst-mates are not filed as duplicates of a photo that was never placed. What it does change is the row's status, and that is a real disagreement for as long as it lasts: the file is standing in `final/` and the row calls the photo unfinished. Nothing merges the two behind your back, which is why `rebuild --dry-run` prints the pair as `unfiled` — and why it no longer has to name a flag to settle it, because a failed row is asked again on the next run whether anybody remembers or not.

## Why re-running is cheap: the cache key and the cascade

The manifest keys every source file by `(path, size, mtime)`. That is a cache, and a cache goes stale in three different ways, which is what the cascade costs each one separately:

| what changed | what it costs |
|---|---|
| nothing but `(size, mtime)` | one read and one hash, then the row is re-keyed |
| the source's path | the same hash, the row that owns the JPEG follows it, and the packet is rewritten. No re-encode, no model call |
| the bytes, or nothing matched | the real pass: decode, encode, decide |

The hash is asked only of a file that is here because its row's cache key moved. A row whose answers predate the questions, a missing JPEG, a photo that errored: those are answers a matching hash cannot give, and they are never talked out of the work.

The middle row is the one that used to be a silent loss — the renamed folder, where the dedup index answered to the row under the old path and the photo was filed `dup_exact` of a row the same run then retired.

### Why renaming is answered by name as much as by hash

A folder rename changes every directory and nobody's file name, and a keeper shares its content hash with the copies folded into it, so the row that ends in the same name is the row the file left. A row that admits it does not know where its source is — the key a rebuild writes when the share was not mounted — is exempt from the proof, because a real path is always better than a placeholder.

### Why a provable move is always taken

An earlier rule insisted the row be finished — that it own a JPEG — before it could follow its source. That left the same loss open by a third door: a photo whose only row was a failure declined the move for want of a file to show (which is every failure, since a failure writes nothing at all), and the index answered for its bytes with that very row a moment before it was retired.

Now a move is always taken when it can be proved, and the row's state decides only what happens next — a keeper is done, a row still owed a photo gets it written in the same run, keeping its hashes, its caption and its occasion instead of trading them for a duplicate row.

### Why two files that traded places are moved as a pair

The rule above needs the path a row left to be *gone*, because a photo in two places is a duplicate rather than a move. That leaves one shape it cannot prove one row at a time: two sources that trade places, where each old path is holding the other photo. Nothing can follow either row, and what used to happen is what the cascade exists to erase — the index answered each file's bytes with the other's row, both were filed `dup_exact` of each other, and both JPEGs were deleted, leaving `final/` empty above two terminal rows no later run would read again.

The pair is provable, though, on the same evidence a rename rests on. Three things have to hold: the row keyed by this path owns a JPEG and its own `sha256` is not the bytes standing on it; the row claiming these bytes is still standing on its own path inside a root this run scanned, with a JPEG of its own; and the file over there hashes to *this* row's recorded bytes. Names, times and which file looks likelier to have moved are not asked. Then both rows move in one transaction, each taking the cache key of the file it lands on, and the run's dedup index and both packets follow — so two JPEGs stay exactly where they are, nothing is re-encoded, nothing is asked, and the rows end up naming the sources their bytes are actually standing on.

It costs one extra content hash, in the one branch that needs it, and a write that cannot be two renames: a unique key cannot be traded in a single statement, so the pair move parks both rows behind a scratch name for the length of one transaction. It is a transaction because half an exchange is worse than none.

And the write is asked to check the two hashes it was proved on, because the proof is not held. Both halves of a swapped pair are queued, `ingest` runs four workers by default, and each worker reads its own row, then reads a file, then asks the database — so both can arrive at the same correct proof a moment apart. A second exchange of a pair that has already traded does not politely do nothing; it trades the two rows straight back, leaving the library with each row naming the JPEG its bytes were *not* written from and both packets already re-titled to agree with the first trade. So the guard is the hashes as well as the paths, checked inside the transaction: a write validates the state it was proved from rather than trusting that nothing happened in between. A refused write then means either "no such pair" or "already settled", and the caller tells those apart by reading its own row again — which is the reading it started from, and needs no new flag to carry.

This is also why the second worker cannot delete its way out. It took its `previous` output path from the row before the rows traded, so from where it sits a keeper it never wrote looks like a stale output of its own, and the tool does ask the manifest before it removes a JPEG. Rows are the register of which files are still spoken for; a file some row still names is not this run's to delete, and a file nobody names is nobody's loss.

### Why a disagreement that is not a trade is refused

What is left when those three do not hold — one photo's file dropped onto another's name while its own source stands untouched — has no provable answer, and the tool does not guess one. It is refused as a failure instead: the JPEG stays, the row keeps its hashes, its answer and its claim on the file, the reason is printed and read back by `stats`, and `error` is owed another attempt on sight, so the run that finds the disagreement settled takes the photo again without being asked.

A duplicate verdict is the only verdict that writes no file, so it is the only one that can take a photo away rather than decline to make one. That is free for a row owning no file, which is every row the verdict is written for, and a loss for a row standing behind a JPEG whose recorded `sha256` says these bytes are not the ones it was made from.

Measured with the refusal taken out, the two shapes lose different amounts. The traded pair loses both keepers: each is filed `dup_exact` of the other, both JPEGs are deleted as stale, and `final/` comes back empty above two terminal rows no later run reads again. The one-directional intruder — a copy of photo B dropped onto photo A's name, B standing where it was — loses one of its two: only the intruded photo is queued, so only it is filed a duplicate, and its own JPEG goes with the verdict. An in-place edit with a byte-identical copy beside it lands the same way.

The smaller loss is not a smaller question. Both verdicts rest on the same unreadable claim, which is that the photo that left that name left the library; and a run cannot tell that from a photo that only left this run's reach — a third name it has not come to yet, a copy in a root it was not pointed at, a drive that was not mounted when the walk ran. `error` costs attention on every run until the disagreement is gone and gives the photo back the moment it is settled. `dup_exact` is terminal, and a photo it files is recoverable only from the JPEG that was just deleted.

The message names what was declined and stops there. It does not tell anybody to rearrange the library: this tool never writes to a source, and a repair that needs one moved by hand is not a repair the tool made. Nor does it point at `rebuild`, which cannot settle a source-path disagreement — a rebuilt row takes its path out of the packet, which is where the same claim was read from, so a rebuild reports `0 left to fix` and the next ingest disagrees again.

Only the exact verdict is refused this way, which leaves one honest hole. A near-duplicate verdict retires a JPEG in exactly the same manner, on a row whose recorded bytes say just as plainly that these are not its own. It stays unrefused because its judgement is about pixels rather than bytes: a photo edited in place changes its hash and legitimately meets a burst-mate, and refusing that would strand a keeper in `error` over a dedup of the picture now really standing there. Bytes can prove a lie; pixels cannot.

### Why an unmounted root is read as neither moved nor deleted

A move is only believed when the run can vouch for the folder it left. A root that is missing, or that exists with nothing mounted on it, holds every path in it "missing" as far as this run can see, so neither a rename nor a `gone` is read out of that silence. An unmounted drive is not a library that moved, and it is not a library that was deleted either.

The same instinct covers `sources`: a root that could not be scanned is skipped with a warning and its rows left alone, so the drives that *are* mounted still get ingested. An empty root — a mountpoint with nothing on it — is not evidence that you deleted the drive.

And the same warrant covers the pair move, from the other side. The single rename asks that the path a row left be inside a scanned root and *gone*; the exchange asks that the path the other row stands on be inside a scanned root and *there*, because `rows_for_sha` answers from every row in the library, including the ones under a root that is not in `sources` today or whose scan failed. A run restructures the trees it looked at and no more: a row traded into an unscanned root has left the reach of the retirement pass, and a row traded out of one has been moved on the strength of a folder this run never opened. The hashes prove two names are the wrong way round; the scan is what proves both names belong to the library being run.

### Where the dedup index comes from

A run builds its dedup index off the manifest: `sha=` and `phash=` per row, one query, no file reads. There used to be a flag for building it off the output folders instead (`--from-files`), for the week you have reason to doubt the manifest itself, and it is gone — because a manifest you cannot trust is not a thing to work around one run at a time. It is a thing to rewrite, which is what `photo-collect rebuild` does: read every packet, write the rows the two folders imply, and keep the database it replaced beside the new one under a timestamped name. After that the index and the library say the same thing again, and the next `ingest` is cheap rather than merely suspected.

A failure gives back the place its photo reserved in that index — *only* the reservation it made, and only while a file still backs it. The `sha=` and `phash=` the row already carries are the manifest's claim about that path, and a cleanup that erased those along with the new one left the copy of the photo further along the same queue a duplicate of nothing: it got asked about, and placed as a keeper of its own, so one wobble cost two photos and a model call to say the thing the index already knew.

The other half matters just as much. A row that never got a JPEG — a first failure, a keeper whose file a hand deleted — also carries a `sha=`, and a claim with no file behind it is exactly the "duplicate of a file that was never placed" this cleanup exists to prevent. So a failed photo's own hashes go back into the index when the row still owns a live output and stay out when it owns nothing, and the later copy is asked about instead: one request bought, one photo kept, and the terminal verdict withheld from a photo nothing has a file for.

What a rebuild indexes is what a packet can actually say. The `dup=` lines answer for a copy only through its keeper: an exact copy shares the keeper's hash, so it is already covered, while a near-duplicate's own hash is not in the line at all — only its distance from the keeper, which describes a pair and cannot be a lookup key. Such a source is caught by the perceptual hash on the next ingest instead, one decode and no model call. And a file whose packet cannot name a source — which is every file in a `none` library, and nothing else — is written under a placeholder key made of its content hash and counted out loud, waiting for the next ingest to re-meet the source by that hash and hand each row its path.

## Why a build with fewer decoders never costs a photo

Either optional feature only ever adds. A build with one decoder fewer never undoes what a build with it placed: a photo already sitting in `final/` keeps its JPEG, its decision and its capture time when a stripped binary walks over it. Which needed saying out loud, because a placed row is looked at again whenever its stored answers predate the questions this build asks — and the note about a missing decoder never takes a photo back, so a stripped run that reached a HEIC for some other reason still leaves the HEIC alone rather than handing it to a decoder that is not there. That is a fact about the reader rather than about the photo.

`unsupported` is therefore the one manifest status that describes the *binary*, and the reason its row writes `format`: "which decoder was missing" is the question a later run has to ask to know that a HEIC row waits on `heic` and a RAW row on `raw`. `ingest` retries each exactly when this build can decode it, so rebuilding with the feature is the whole migration — no import, no re-index.

A RAW is recorded `unsupported` *before its bytes are read*, so a library full of RAW costs a default build a row per file and nothing else.

And the count of what is waiting lives in the rows, not in the run that noticed it, so it survives to the runs that did nothing: an idle ingest ends `nothing queued · 42279 photos untouched · 3140 rows this build cannot read`, and `stats` prints it. Without that, the steady state of a library this build cannot fully read is a tool that says nothing is left to do — the one thing the summary line must never say.

## Why `status` is a type

Seven values are the whole vocabulary — `placed`, `dup_exact`, `dup_near`, `unsupported`, `error`, `gone`, `excluded` — and they are `manifest::Status`, with `is_terminal` and `is_groupable`, rather than seven strings each caller was supposed to remember. The terminal rules are a claim about the type rather than prose: `placed`, the two duplicates and `excluded` hold an answer, and what puts one back on a queue is something outside the status — the JPEG left the folder it names, the question set grew past the stored answers, a hand moved the file. `unsupported`, `error` and `gone` have not answered at all, and every one of them is owed another attempt on sight. The queue's own transition table and `is_terminal` are asserted against each other, so an eighth status that neither of them mentions fails a test instead of quietly defaulting. Which two of them name a folder is the other half, and it lives on the folder side instead — `dirs::Folder::of_status`, the exact inverse of `Folder::status` — because "this row is a folder's row" is what decides both whether `rebuild --dry-run` may report a missing file and where a refilled JPEG goes. The column is unchanged: still the same TEXT `sqlite3` has always answered to.

A row whose `status` this build has no name for is reported as `unread row` and left exactly as it is — not weighed by `stats`, not grouped into an occasion, not retired as `gone`, not moved. Nor does one of them stop a run: reading such a row fails, so `ingest` asks which rows it cannot read once, up front, steps over those and finishes the rest of the library. A stale value a retired build left behind costs a run a photo, not the run.

## Provenance in the JPEG

### Why the packet is spliced in rather than handed to the encoder

Because stamping then touches no pixel data: re-stamping a file is not re-compressing it, and the perceptual hash of a stamped photo is exactly the hash of the unstamped one. That is what lets a later pass revisit a keeper it already wrote — the caption pass, and the cluster pass that names a keeper's duplicates — merging what it learned into the packet rather than replacing it, so the hashes already in there survive the visit. Both compare bytes before writing, so a run that learned nothing leaves a file alone rather than rewriting it with what it already said.

### Why the models are never sent any of it

The packet goes in on the way to disk. `[model].url` can name a machine that is not yours, so the bytes POSTed for a decision — and the bytes the caption pass reads back off `out_path` — are the JPEG with no EXIF segment in them at all.

### Why nothing about the camera survives

The encoder starts from raw pixels, so no makernote, camera serial, lens data or GPS reaches an output, and nothing in a file is a claim about the device that took the photo. What is embedded is what this tool measured.

### Why identity is two forms, not three

A library assembled from `Ann`, `Alan`, `Rebecca` and `Alan` puts four people's names and folder habits into the path, along with event names like `example-event-c`, and none of that is yours to publish in a JPEG that leaves the house. `none` is that case: identity is content only, so a keeper you mail says nothing about where it came from.

`plain` is the default, for the library that stays home, because it is the form you can read without this tool — `exiftool -UserComment` names the source of any keeper — and the form a recovery needs nothing for: a rebuilt row's path is inside the file that produced it.

There used to be a form in the middle, and it was the default. It wrote the filename in the clear and the parent folder as a digest, and the trouble it caused was not the leak it still permitted but the dependency it created. A digest turns back into a folder only with the value it was hashed with, so the manifest became as durable as the photos: `rebuild` refused to write until an operator handed that value back to it, and losing it — or moving the share, which changes every digest the same way — cost one read pass over every source. No decode, no encode, no model call, but 120 GB of SMB reads all the same. And the hashed half answered no question: with the source tree unmounted it identified nothing, and with the tree mounted the path was right there to write down.

Both remaining forms spell their claim in full, so neither can go stale between two machines and neither can be lost. Which one to move to is a one-way door and is worth knowing it: `plain` → `none` does not undo itself, because the paths are already inside every JPEG written and inside every one mailed, and `none` → `plain` costs a re-encode to buy back something a `none` library never had.

### Why a file's identity form is read from the file, not from config

Whichever form a file was written in is told by the keys inside it, never by what config currently says, so changing `[output].identity` moves the library forward lazily: files keep what they say until they are rewritten for a reason that already existed. Worth knowing which rewrites those are — a caption pass merges into the packet already in the file, so it never adopts a newly configured form, while a re-encode off the source does: a source whose bytes moved, a JPEG that is gone, a question nobody was asked.

### Why `none` costs a rebuild its exact duplicates

A duplicate's whole identity in that form is its content hash, which for an *exact* copy *is* the keeper's hash, so the two cannot be told apart and such a copy comes back with no row of its own. Nothing is invented to break that tie: two photos that differ only in where they came from cannot be distinguished by a library that refused to record where they came from. The next ingest re-meets those sources and files them by hash again, which costs a read and no model call.

Precisely, because this count is the mode's advertised price and an overstated one misleads in the other direction: the loss is the exact half *only*. A near copy's content hash is its own, and its distance from the keeper is written ahead of the identity in every form, so a `none` keeper still names its near copies well enough for a rebuild to key their rows by content. `duplicate paths` for a rebuilt `none` library is therefore the number of near copies in it, not 0 — and the number a `plain` library reports is both kinds.

### Why the manifest is only caches

Everything the manifest knows about a *photo* is inside that photo's file, which after step 6 is literally true of every table: a `rebuild` recomputes the whole database out of the two output folders. The one column that does not come back is `photos.landmark` — recoverable only by paying for the caption again, and not worth a field in a JPEG for something that should never be trusted as a fact.

Two things used to be on that list besides it. An *occasion's* name is derived from the categories and the captions, both of which a rebuild brings back, so a lost database costs a naming pass rather than a library's history. The path salt was the other, and it was the only one that had no way back at all: a library-wide value with no photo to live in, which is why losing it cost a read pass over every source and why `rebuild` used to refuse to write without it. Deleting the form that hashed a folder deleted the value with it, and with it the last thing a lost database cost you more than one pass of reads.

## Why `rebuild` is the test, not the recovery

The claim the library is built on is that a photo's row knows nothing that is not inside the photo's file. `rebuild` is that claim made testable: it writes a fresh database out of the two output folders alone, and the counts it prints are where a step above it has a bug.

Five rules follow from that:

- **It needs nothing the files do not carry.** No salt, no `--salt`, no source tree mounted: a row's identity is whatever the packet it was read from says, so the same two folders give the same library with the share awake and with it asleep. That was not true until step 6 — a digested folder had to be turned back into a path by a mounted tree, and a rebuild that wrote one blind left rows waiting for the run that found it. What `--at` is for is saying which copy you mean, since that is the one thing a folder cannot tell you.
- **`--dry-run` writes nothing, including no database.** The report is the question an operator with a lost manifest actually asks first — *what do these folders hold?* — and an answer that creates a file is a worse version of the question. It runs the same read and prints the same findings; it is what `check` used to be.
- **The database it replaces is kept** beside the new one under a timestamped name. A recovery that silently moved the old manifest is a recovery nobody trusts the second time.
- **A folder holding nothing this tool wrote is refused** rather than recorded as an empty library.
- **A row's reason is re-said out of the packet, never guessed at.** One exclusion is not spelled by a `decision`: the size floor's. Its numbers are the *source's*, taken before `[output].long_side` resized the photo, so the JPEG standing in `exclude/` is the wrong file to measure — a 2048px keeper that came off a 600×800 original would come back calling itself big. `w=` and `h=` are in the packet for exactly this, and the sentence is rebuilt only on a row nothing else explains: a `decision` already says who acted, and a recovery is not allowed to talk over a hand. What the packet holds is the measurement rather than the verdict, so the rebuild reads it against the floor configured *now* — changing `min_long_side` between a run and a recovery changes what that one row says.

### What does not come back

The answers for a keeper whose file is gone. `landmark`. And, for a photo with no JPEG of its own — a duplicate its keeper answers for — the numbers of the source file itself: its size, its mtime, and the format it was read as.

An occasion's name is no longer on this list, which is what step 5 was for: the grouping comes back because it is a function of `taken_at`, and the label comes back off the categories and captions the recovered rows carry, with `[occasions].name` on. It costs one short generation per afternoon rather than nothing, which is the difference between a name and the rest of what survives — so a rebuild of a library with the key *off* ends unnamed, and says nothing about it, exactly as a library with `[describe].enabled` off ends uncaptioned.

A content hash does survive, because the keeper's list carries one for every copy it stands for. A failure is the other case: it wrote no file, so after a rebuild the library has no row for that photo at all, and the next ingest walks its source and asks about it from the beginning — the free retry, and the reason a recovery does not fill in a to-do item nobody made. Nothing outside a photo's own file ever read those sources, so nothing can say what they were; the next ingest re-meets each one, puts the row back the way it was, and costs one read per photo and no model call.

## Occasions

### Why occasions are derived, not asked

The `occasion` question asks whether a celebration is *visible* — cake, decorations, a stage. It cannot tell you which photos are from the party, and no question can: that fact is in none of the four hundred frames, it is in the fact that they came off one camera between one lunch and one dinner. So it is derived from capture times instead.

### Why one column, and no separate grouping table

`photos.occasion_id`, and `GROUP BY occasion_id` is the listing. Not a category (it never appears in the `stats` tally), not a folder, not an album tree.

An occasion's id is its first photo's own timestamp — `20240615-180000` — spelled exactly the way the JPEGs were named, so an id and the files under it read alike, and the `18:00→21:10` on the line starts where the id says it starts. That span is read on the id's clock and only the id's clock: an occasion can hold a photo whose name came off the other one — a scan, a file a restore redated — and that photo is listed by name without stretching the evening. The id itself needs no storage anywhere: it is derived from `taken_at`, which now lives in the filename, the manifest, and `DateTimeOriginal`.

### Why nothing is decided by an occasion

No photo changes folder, category, or decision because of the occasion it landed in. An occasion is metadata, and the only way to move a photo between occasions is the one you already have: move the file. That is what keeps the step cheap to undo, and cheap to change your mind about — both numbers are config, and the value is recomputable.

Hand moves are picked up by the next pass: a JPEG dragged into `exclude/` leaves its occasion and stops counting toward `min_photos` (so an occasion can dissolve below the threshold once someone starts vetting it), and one dragged back rejoins.

### The timezone problem, solved by derivation

EXIF stamps are local and the mtime fallback is UTC, so a folder that mixes the two reads as two different afternoons. Nothing needs configuring: recomputing the fallback for a row returns exactly its stored `taken_at` when that row came from the fallback rather than from EXIF, which is how a row says which clock it used. The library's offset is then the most common difference between the EXIF stamps and their `mtime_ns`, bucketed to the nearest quarter hour so every real zone is representable and a few seconds of shutter-to-write drift is noise. No timezone database, no config key, no column recording what can be measured.

That vote is `naming::offset`, and it sits beside the stamp functions that write the two bases rather than inside the one pass that first needed it: it is the library's answer to "how off is this clock", and a second derivation of it somewhere else would be the same question answered twice. It stays a derivation because a value measured wrong can be measured again, where one *stored* wrong is a lie with a timestamp on it.

The cost is a reader outside the tool: a `sqlite3` query over `taken_at` has no such function to call, so comparing two such rows is still comparing two clocks.

### Two honest edges about time

A photo with **no** EXIF is positioned by its mtime and nothing else, so if a copy or a restore rewrote that mtime it lands on the day it was copied and drops out as the singleton it now looks like — the honest answer to a photo that no longer knows when it was taken. A photo *with* EXIF is unaffected: its own stamp places it, and one rewritten mtime is one lost vote rather than a moved library.

A library photographed in two zones gets the majority's offset, so the minority's photos shift as a block: each stretch stays internally consistent and it is the boundaries that move, which is the failure a human notices and fixes by moving a file. Daylight savings is the same arithmetic an hour wide, and unlike two zones it reaches almost every library: half a year's EXIF stamps sit an hour from the offset the rest of the library voted for. It costs little because a whole season moves together, so occasions stay whole — the hour only shows where a photo with no EXIF happens to sit within an hour of a gap limit, and it takes that to split an evening or merge two.

### Why a label is its own table, and stays out of the JPEGs

An occasion's label is one row of `occasion_names(occasion_id, name)` rather than a column on `photos` because an occasion is four hundred rows: on the row it would repeat four hundred times and disagree with itself the first time one of them was edited.

And it stays out of the JPEGs for the opposite reason: one label over three hundred photos means a rename is three hundred file writes, and a sweep that dies halfway leaves a library disagreeing with itself with no way to tell which copy is right. A caption goes *in* a file because it belongs to one photo; an occasion name stays in the database, where renaming it is one write — and where it is now also just a cache entry, because the same sentence can be derived again from the categories and captions under the occasion. That is what made it possible for step 3 to delete `occasions.tsv`, and what makes a lost database cost a naming pass rather than a history.

### Why a name is asked of the library, not the photographs

One request's worth of text per occasion, no images: the occasion's dominant categories with their counts, an even sweep of a dozen of its captions, and whatever landmarks those captions claimed. The frames were already looked at once, by the pass that wrote those captions, and asking again about three hundred photographs to name one afternoon is a different price for the same information. That is what makes the step cheap enough to run over a whole library, and it is why the pass runs *after* the captions rather than before them: a label is made of the sentences under it, and naming first would spend a thin label on every afternoon of a library it was about to be given the words for.

### Why a name is only saved when it is a name

Having a label is what takes an occasion off the queue, so storing the wrong thing retires the afternoon from every later pass. Four replies are refused rather than written: a model that wrote `NAME:` and then nothing (`Sure!` is not an afternoon's name), a model that declined (`none`, `N/A`, `none visible.` — the same list `photos.landmark` uses for the same reason), a reply with no label in it at all, and a label too long to be a label.

A refused answer is not dropped quietly: it goes back with the model's own reply attached and one line saying what was wrong with it, because both writer passes are greedy and a second request that repeats the first gets the first answer back. Two asks is the whole policy, and what is left is counted as a failure and asked again next run — the same shape a failed caption is, and the same recovery. Which is why nothing is trimmed to fit: a stored `birthday party in the…` is a label no later run would ever revisit, because having a name is the thing that leaves the queue.

That last argument reaches past this pass, and is the reason a fifth refusal lives one layer down rather than here. A reply the *server* cut off at its ceiling arrives with words in it and reads as an answer — `parse_label` cannot tell a six-word label from six words that stopped where the context did — so the transport refuses anything that came back with `finish_reason: length` before any parser sees it. The same rule keeps a truncated `alt` out of a JPEG, where it would be read aloud to somebody who cannot see the photo.

The known cost of sharing that decline rule: a label that *begins* with the word — `none of the above, just dinner` — reads as a decline, so it is counted rather than stored, and writing the word yourself (the `UPDATE` in the README's [Occasions](../README.md#occasions) section) files it in one go.

### Why the naming pass never overwrites a name

The queue it walks is *occasions with no row in `occasion_names`*, so a label that stands is never asked about again. One rule does the two jobs that used to need a column and a refusal:

- **A killed sweep finishes itself.** The pass wrote four hundred names and died on the four hundred and first; the next run finds four hundred occasions off the queue and one on it. This is `photos.alt`'s shape, and for the same reason.
- **An edit you make by hand outlives every run after it.** Nothing in the tool writes a label any more, so the only thing that can overwrite yours is a pass that mistook your afternoon for an unnamed one — and it cannot, because yours has a row.

To *replace* a name you dislike, delete the row and let the next pass have another go (or write your own word and it stays):

```sh
sqlite3 $XDG_STATE_HOME/photo-collect/db.sqlite3 \
  "DELETE FROM occasion_names WHERE occasion_id = '20240615-180000'"
```

The listing prints a label plain, with no `?` in front of it. There used to be one, and it meant *nobody agreed to this* — the whole difference between a model's guess and a human's answer, made visible because a listing gets pasted into a screenshot. With one source for both there is nothing left to distinguish: every name in the library is derived, which is worth saying once, here and in `stats`, rather than repeated down a column.

### Why a label whose occasion is gone goes with it

An occasion that gains an earlier photo has a new id — the id *is* its first photo — so the label stored at the old one describes an afternoon no listing can show, while the afternoon itself, under its new id, has nothing. Writing labels used to mean keeping that orphan for ever, because it held the one value in the database nothing could recompute. A name is derived now, so the answer is what a cache does: `set_occasions` writes the ids a regroup produced and drops the labels whose id it no longer makes, in the same transaction, and the next pass names the afternoon again for the id that replaced it.

Two things that buys are worth having out loud rather than discovered. One afternoon's regroup costs one request, which is what a wrong `gap_hours` costs when you fix it — the whole library's names are re-derived once, and `names: N derived` says so. And `occasion_names` then holds nothing but the library's own occasions, which is why `stats` can count it plainly instead of filtering for rows nobody can list.

One command can strand a name and it is worth knowing which: `occasions --refresh` re-groups and does not name, because a listing has no reason to hold a model the way a run does. An occasion that moves its id under a `--refresh` is therefore unnamed until the next `ingest` or `rebuild` with `[occasions].name` on — and with the key off nothing names it at all, whether the label it lost was a model's word or yours.

So the drop is *said*, not merely documented: `set_occasions` counts the rows it deletes, `Refresh::dropped_labels` carries the number, and both printers end their line with `· 3 occasions lost their labels — [occasions].name is off, so nothing re-derives them` ([`label_note`](../src/occasion.rs)). It is the one number a refresh prints that reports a loss rather than a change, and the one an operator cannot recover by running the command again, which is a poor thing to learn from a paragraph in a design document. `--refresh`'s `--help` says it too, because the clause only prints when there is something to report.

## Captions

### Why a second model, and why it is not defaulted

Sixteen yes/no questions is a model that reads probabilities off one token — zero generated tokens per photo, and no way to say anything that is not one of those sixteen. A caption needs a generative head: a vision-language model served by the *same* `llama-server` binary on its ordinary OpenAI-compatible `/v1/chat/completions`. Two config sections because two models — and `[describe].url` deliberately does not default to `[model].url`, because pointing it at d1-2B would fail every photo in a way that looks like a broken server.

### Why the pass is opt-in, keepers-only, and last

Cost is a different order of magnitude from the decision pass: a decision request generates no tokens and a caption generates tens. Captioning the pile that is about to be excluded is pure waste, so the pass runs over keepers only, after placement and after the folders have been settled.

### Why `NULL` is the resume marker

`photos.alt` is nullable and NULL means *never asked*, the same rule as `answers` and `occasion_id`. Kill the run, start it again, it picks up where it stopped, working the oldest photos first so a backfill you interrupt has covered your history rather than last weekend. A generation that fails leaves the photo exactly as it was and adds one to the failure count, which is what makes the next run try it again rather than treating it as finished — and it is why the prompt on record is only written once the pass has come back.

A *reprocess* — a touched mtime, a question nobody was asked, a JPEG deleted and re-created — does not cost you the caption either: the ingest's `upsert` writes the columns the ingest owns and leaves the two it does not.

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

Matching *meaning* wants an embedding of `alt` scanned by cosine distance — the same shape as the perceptual-hash index — which wants an embedding source this build does not have. That is the open question carried in [`archive/plan-v5.md`](archive/plan-v5.md); until it is answered the command is not named as though it did the smarter thing.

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

### Why the run stops asking after eight photos in a row

Three attempts per photo is patience; eight photos is trust, and the second one is what makes the first safe. Because a failed row is retried on every run — which is the whole point of it — a run with nothing to say about its endpoint would retry a dead one forever: three attempts per photo, plus the sleeps between them, plus whatever the connect timeout costs, every night, over a library that was never going to be decided. So the queue stops at eight in a row and the command exits non-zero.

**Consecutive rather than total is the design**, and the reason is which failure costs anything. A server misconfigured from the first photo is found by the first eight whatever the rule says, and costs eight requests. The one that costs days is the endpoint that dies at photo twenty thousand — an OOM, a rebooted box, a share that went to sleep under the weights — and a counter that any early success disarms can never see it. Since a photo essentially cannot refuse this request (it arrives decoded, resized and oriented, and the request carries no path), a run of failures describes the endpoint however healthy its first hour was. The rule re-arms too: an endpoint that recovers resets the count, and one that dies again trips it again.

Two things do not move the count, and both matter. A photo that never reached a model — re-rendered from its own row, answered by its content hash, excluded by the size floor — leaves it alone, because eight undecodable files are a fact about eight files, and a queue of refills read as "successes" would hide a dead server forever while the same queue read as "failures" would stop a run that was asking nothing. And a failure that is not the endpoint's — a source that would not decode — is not counted either, since there is no request to save.

**The same number from the other side of the read.** `SourceHealth` is the twin breaker for the sources: eight photos in a row whose `std::fs::read` failed stops the queue under the same rule, because an SMB share that goes away mid-run answers every following read alike and without it the run would walk the rest of the queue recording an `error` row and printing a line for every photo left on it. It counts only the read itself, not a decoder refusing bytes that did arrive — eight undecodable files are eight facts about eight files — and the stop's sentence names `[paths].sources` and the mounts behind it rather than `[model].url`. A run stopped by either streak reports how much of the queue was left and skips the same two passes.

Stopping is a stop and not an abort: the run finishes, refreshes the occasions and stamps the clusters it can, and skips only the two passes that spend generations, because a run that stopped deciding has not finished deciding — the same reason captions already run last. Nothing is written for the photos left in the queue, so they have no rows, no files, and nothing to tidy before the retry.

**A streak with an empty queue behind it is not a stop.** Eight in a row with the queue drained means the endpoint is down and every photo still got its attempt; what a stop *reports* is how many photos are owed and why the captions were skipped, and with nothing owed both halves of that sentence are false. So the streak has to leave something behind to be a stop at all — the failures are on the summary as `errors`, each printed beside its own path — and the captions run over a library that was decided as far as it could be. The distinction is invisible to a single-worker run whose queue is longer than eight, which is why the test that pins it (`a_streak_that_ends_the_queue_is_not_a_stop`) is exactly eight photos long.

## Migrations are one-way doors

Every answer is stored per photo in one `answers` column as JSON, so tuning thresholds later is arithmetic over a manifest query rather than a re-run, and changing the question set is a code change rather than a schema migration. Neither needs a flag to reach a library that was decided under the old rules, and the two cases cost different things:

- **A moved threshold or a changed exclusion list** re-runs the stored probabilities of every photo that has any, and moves the rows that land differently — no model, and no photo re-encoded unless its folder changes. The run prints both numbers: what it moved, and what it left because a hand had been there first — and prints nothing when both are zero, since a nudge that moved no photo is not a finding and the line's tail claims a hand that touched none. See the reclassification pass in `pipeline.rs` for how the folder and the criteria on record tell those two apart.
- **A question that was never asked** is the one case arithmetic cannot answer, so exactly the rows whose stored answers do not cover it go back to the model — and nothing else does. A row holding no answers at all was never a candidate for the question set, so it is never queued for one.

A row whose stored numbers name a question this build no longer asks simply claims nothing: a `pet` row asked when the question was `wildlife` has no `pet` in `stats` until a run asks it the set the build uses, which it does on its own, on the next run, because that row's answers do not cover the questions.

What *is* a one-way door is a change to the columns themselves: a binary from before one expects the columns it wrote and will not open the file afterwards. Copy `db.sqlite3` before the first run of a new build if you want the option of going back. It is cheap — the manifest is one file, and it holds provenance, not photos.

## Where the plans live

**The live plan is [plan.md](plan.md), always at that path, and its own header says where it has got to** — read that, not this page, which goes stale one step at a time. It carries both of the things `plan-v5.md` left open — a file that will not decode being retried forever, and the folders being read only at the front of a run — under the premise those two were written without: there is a library on disk now, so every step has to say what the first run after it does to it. [The archive](archive/) holds the retired record of each finished phase, and its table is what resolves the `vN step M` citations. Those records are summarized below for whoever is reading this page instead.

`archive/plan-v5.md` is the most recent: "two folders". All seven of its steps are shipped, and what it shipped is the shape this tool has now. `review/` and `errors/` are gone, so there are two output folders and no queue — unsure is an answer, and a photo whose answers clear no bar is excluded rather than parked. Every exclusion keeps a JPEG, which makes `exclude/` the record of what is out instead of a to-do list, and the two generated TSVs beside the photos went with that rule. `who acted` is derived rather than stored: the probabilities in the packet plus the folder the file stands in say whose move it was, which is why there is no `by=` column and why a rebuild can tell a hand's exclusion from the model's. `check` became `rebuild --dry-run`, `audit.rs` went, the salt went, and a source is written in the clear. `ingest` has one behaviour flag, `--dry-run`, and what used to be flags that reopened old work became state the row already carries — plus the criteria of record spelled out in `meta`, which is what lets a threshold move re-read a library instead of re-asking it. Two of the things it carries rather than schedules — the mid-run hide, and the one door the failure-streak rule deliberately does not watch — are carried by [../plan.md](../plan.md) (its steps 2 and 7); the rest (the perceptual index's single lock, faces, embeddings over `alt`) is carried on unchanged.

`archive/plan-v4.md` is the retired record of the fourth phase: "the seams". It changed no shape the tool had — it put a seam between the pipeline and the two models (`model.rs`'s `Judge` and `Writer`) so the decision path can be tested without a live server, made `status` a type so the terminal and excluded rules are enforced by the compiler rather than by prose, wrapped a whole library in one scenario test, split the audit and the folder resolution out of `pipeline.rs` — the folder half into `dirs.rs`, the read into `rebuild.rs` beside the write it shares — and said the rules that had been written twice once. Its own rule, "a rule that lives only in prose is not enforced", is the one `plan-v5.md` inherited unchanged.

`archive/plan-v3.md` is the retired record of the third phase: "the files are the record". All six of its steps are shipped — the EXIF writer and the splicer that puts provenance into a finished JPEG without re-compressing it, the identity form a JPEG names its source in, `read_provenance` and the three answers it gives, the cluster pass that names a keeper's duplicates, the two generated records beside the photos (deleted again by `plan-v5.md` step 3, once every decision they held had a JPEG of its own), and the cascade that decides when a source can be skipped without being read. With them is `photo-collect rebuild`, which is the *test* of that claim rather than a way to recover from it: a library read back out of its own files is the same library, and the counts it prints are where a step above that has a bug. Faces, deferred from v2, obeys the same rule when it lands and nothing else waits for it.

`archive/plan-v1.md` and `archive/plan-v2.md` are the retired records of the first two phases — why the state machine is shaped the way it is, what the dedup rules are for, the resolved decisions and the things still worth verifying against a real library. `plan-v2.md` is also where the deferred faces step still lives. When they disagree, the code is right and the document needs fixing.
