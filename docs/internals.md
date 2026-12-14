# Internals: why the code is shaped the way it is

[README.md](../README.md) explains what the tool does and what the folders mean; [design.md](design.md) explains the product decisions. This file holds the *implementation* rationale — the reasoning that lives at the module level and that nobody needs while reading output, but everybody needs before changing a module.

The rule for this directory: **a module header says what the module is in two or three lines and links here. The paragraph version lives in one place.** When you change a rule below, change it here first, then the code.

One invariant is repeated across several modules in the old headers and is stated once here instead:

> **Nothing outside the folders and the decision model decides where a photo lives.** `occasion`, `describe`, `provenance` and the read half of `audit` all annotate; none of them moves a file, changes a `decision`, or reclassifies a category. That is what makes each of them cheap to undo and safe to get wrong.

## provenance

`final/` is meant to be self-describing, and that only works if every fact worth keeping is inside the JPEG. This module owns both ends of it: `Provenance::to_exif` builds the block, `splice_app1` puts it into a file, `strip_app1` takes it back off on the way out to a model, and `from_exif` reads one out of bytes — with `read_provenance` opening the file those bytes came from and saying what a failure about it meant. Nothing else writes a stamped byte, and nothing else has to: the three things that touch a stamped file later (a changed cluster, a changed identity form, a caption) all hold a finished file and splice into it.

Two rules the whole module is built around.

**Nothing here decides anything.** A photo's folder comes from the folder it is in and the decision model, never from a field written inside it. So a payload that will not fit is not an error that costs a photo: fields are given up in a stated order, the giving-up is reported, and the photo is written anyway.

**The model never sees any of it.** `[model].url` is an arbitrary http(s) URL and a source path is the least shareable thing in this file, so the packet goes in on the way *to disk* and comes off on the way *to the network*. That is a decision rather than a side effect, and it is the reason the packet is spliced into finished bytes instead of handed to the encoder: the encoder's output *is* the request body, and half the payload does not exist yet when it runs.

## pipeline

Three questions live elsewhere now. Where the folders are is `dirs`; what the folders say is `audit`; what a model is allowed to see is `model`. What is left here is the only thing with a side effect: read the sources, decode, dedupe, ask, place — and then the passes that follow, which stay in this file because their whole content is the *order* (see the end of `ingest`) and splitting them across a module boundary would hide exactly the thing that matters about them.

`run` is what a CLI calls: it turns config and flags into the two models a run may speak to. `ingest` is the seam those models come in through, and therefore where a photo *lands* is testable.

## describe

A different model than the one that decides. `decide` asks sixteen yes/no questions and reads a calibrated probability off one token — zero generated tokens, and no way to say anything that is not one of those sixteen. A caption needs a vision-language model with a generative head (`[describe].url`, e.g. `lfm-vl`), served by the same `llama-server` binary on its ordinary OpenAI-compatible endpoint.

So what is left there is a prompt and a parser. The request, the retries, and the stripping of provenance that makes a photo safe to send anywhere all live behind `model::Writer`, which the module is handed — the same shape `occasion` uses for the naming pass, and for the same reason: whether a caption is *true of the photo* is a question about these two lines, and nothing about a caption should need a port to be tested.

The purpose is **accessibility first**: alt text for a screen reader, and a sentence that survives a photo being emailed somewhere its filename cannot follow. Search over the captions is a bonus that falls out of having them, and `photo-collect grep` is the keyword stopgap, named for what it is.

Cost is the reason for the two rules that follow. A decision request generates no tokens; a caption generates tens, so the pass is opt-in (`--describe`) and runs over **keepers only**, after triage — captioning the pile about to be excluded is pure waste. `photos.alt` is the resume marker the same way `answers` is: NULL means never asked, so the column carries its own progress and a run that is killed resumes where it stopped.

## occasion

The `occasion` question asks whether a celebration is *visible in the frame*. It cannot answer which photos belong to the party, and no question can: that fact is in none of the four hundred shots, it is in the fact that they were taken between one lunch and one dinner. So it is not asked, it is derived — from `taken_at`, which every placed row already has.

The derivation is total — it reads the manifest and rewrites `occasion_id` from scratch — so nothing goes stale. `gap_hours` and `min_photos` are config precisely because a wrong answer is a config edit away rather than a migration: running it twice writes the same ids, and a library that changes shape is corrected by the next pass.

Naming a session is the other half, and it is the one thing here that cannot be derived. A label is worth having because `Sample wedding` beats a timestamp, and it is worth *deriving a guess of* because the categories and the captions are already in the database — but a guess is all it ever is until a human says otherwise, which is why `suggested` and `name` are two columns rather than one, and why nothing but `occasions --name` writes the second.

## audit

Two questions get answered here, at two costs:

- `audit` stats every claimed output file to find the gestures a person makes with a file manager — a keeper dragged into `final/`, an exclusion dragged out of `exclude/`. Cheap enough for the front of every run, because it is one `stat` per row.
- `verify` opens each one and asks the packet inside where it came from. Only `check` pays for that; see `Origins` for what it costs and why a run may not.

**Two findings a run does not settle.** Both folders are records, so a row naming one with no file in either is owed a target and reported as `missing` — an exclusion exactly as much as a keeper. And a row whose status names no folder while its own JPEG is standing in one is reported as `unfiled`: `mark_error` records a failure and moves nothing else, so a `--re-ask` that could not reach the model leaves the keeper's file where the keeper was, under a row calling the photo unfinished. Merging either is not the audit's to do — a run that failed to ask must not re-decide the photo, and `--retry-errors` is the flag that means *ask again* — but a `check` that printed nothing would be claiming a read it never made. `gone` is kept out of `unfiled` on purpose: a retired row's JPEG is a keeper whose source walked off a share, which is a pair that adds up, and reporting it would print one line per photo the next time a drive is asleep.

**The folders' meaning lives in that file once.** What a photo's folder says its `decision` is — the part that drifted — is one function, `decision_in`, called by both readers: the audit, which also has the row, and `rebuild`, which has nothing but the file. It used to be spelled twice, in two matches three modules apart, and the gap between them was a bug: re-deriving a decision from a folder re-opens a photo that never moved. What a folder plainly *is* — the row state behind it — has no second reading at all, and sits on `Folder` itself. With the queue gone the two readers have nothing left to disagree about, so the parameter that used to say which one was asking has gone too: a folder says one thing.

`audit` never writes. `pipeline::ingest` applies what it returns, and `photo-collect check` is the same read with the applying left out, which is why the two live together rather than a hundred lines apart in a file named for the run.

## rebuild

The claim that the files are the record, made testable. The write side puts every fact about a photo inside that photo's own JPEG. This module is the proof: read a library back out of the two folders, write a fresh manifest, print what was found. Where a rebuilt library is not the library that was lost, the difference is not a limitation of the design — it is a bug in the write side, and the printed counts are what make it visible.

**Nothing here decides anything, and nothing here is a run.** No photo is placed, no JPEG is written, no model is asked anything. The two folders are the whole input: nothing beside them is read, because nothing beside them is left to read. Placement stays the folders' business — which is why a row's *status* comes from the folder its JPEG is standing in while its `decision` comes from the answers in the packet. The folder says where the photo belongs; the packet says what the model thought; the two are allowed to disagree exactly as long as they do after any ordinary run.

**The one reason a `decision` column does not spell is re-said, not read.** `too small: 600x800` quotes the *source's* pixels, taken before `[output].long_side` resized the photo, so the JPEG standing in `exclude/` is the wrong file to measure — a 2048px keeper that came off a 600×800 original would come back calling itself big. The numbers are in the packet (`w=`, `h=`) and `floor_note` puts the sentence back together, on the one row nothing else explains: a row with a `decision` already says who acted, and a hand veto or an `exclude(blur)` is not to be overwritten by a rule's text. The test and the wording have one owner — `config::Output::floor_note`, called by the run that places the photo and by the recovery that reads it back — because the wording is what a person reads when they decide whether to drag the JPEG out of `exclude/`. Worth knowing what that costs: the packet holds the *measurement*, not the verdict, so a `min_long_side` changed between the run and the recovery changes what comes back. Requiring the measurement to clear the floor keeps that honest in the direction that matters — a photo whose `ans=` was dropped for length is not mistakenly called a thumbnail — and it is the reason the sentence is re-said at all rather than stored.

**What it cannot recover, stated rather than glossed.** The answers for a keeper whose file is gone. The `landmark` of a described photo, which is a small model's guess about a place and lives nowhere but the database — recovering it would mean paying for the caption again, which is not worth a field in a JPEG for something that should never be trusted as a fact. And, for the photos with no JPEG of their own — the duplicates a keeper answers for — the numbers of the *source file*: its size, its mtime, and the format it was read as. Those are why every stamped packet carries them, and a photo that produced no file has no packet. A content hash is the exception and survives: the keeper's list carries one for every copy it stands for. The loss is one read per photo on the next ingest, which re-meets the source, puts the row back the way it was, and asks nobody anything — a hash answers for a copy and the decoder answers for a RAW.

**Occasion names are the one thing deliberately left behind, and only until the naming pass derives them.** The grouping comes back on its own — sessions are a function of `taken_at`, which every stamped file carries, so a rebuild refreshes them at the end — but a label a person typed lives in the database and nowhere else, and no file describes it. [PLAN.md](../PLAN.md) step 5 makes a name a cache entry recomputable from the categories and captions; until it lands, a rebuilt library is unnamed and `occasions --name` is the way to say it again. The box test asserts the loss rather than the recovery, so the day the derivation lands the assertion has to be reversed and somebody has to have noticed.

**A failure is the one row a rebuild cannot see, and it does not pretend otherwise.** A photo the model refused, or a file this build cannot decode, wrote nothing — so after a rebuild the library simply has no row for it, and the next ingest walks the source, asks again from the beginning, and files it. That is the retry rather than a gap: an error is a to-do item, and a recovery that quietly filled one in would be a decision nobody made. It is also why a failure keeps no content hash on its row. A row with one enters the dedup index at the next `load_hashes`, and a photo that was never placed must not start answering for other people's bytes — `process_file` gives back its index claim for exactly that reason, and a rebuild that invented one would hand it back one database swap later, under a library that now files a burst's remaining frames `dup_exact` of a failure.

**The salt is inherited, never minted.** `Manifest::inherit` says why: a rebuild that minted a second salt would orphan every `dir=` digest in the library, turning one recovery into the 120 GB read pass this design refuses to schedule. A `--from` rebuild with no prior database therefore refuses to run until the salt is handed to it.

## manifest

The schema is this build's. There are no migrations: `SCHEMA` is the whole of it, and a database this build cannot read is a finding for `check` and a job for `rebuild`, not something to repair column by column. The `status` column is TEXT and `Status::ALL` is its vocabulary, so a `sqlite3` query a reader has bookmarked keeps working across a build.
