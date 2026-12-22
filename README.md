# photo-collect

Turns a sprawling photo library into one flat folder of curated JPEGs.

It reads your originals — never copying or modifying them — converts each new photo to a 2048px oriented JPEG, drops exact and near duplicates, and asks a small local model sixteen yes/no questions about what's in the picture. Keepers land in `final/`, and everything else — what the model would throw out, what the size floor threw out, what a person vetoed — lands in `exclude/`. A photo a run couldn't decide gets no file at all and is asked again next time.

```
library/
  final/    keepers — one flat folder, named for when the photo was taken
  exclude/  out of the library, every one of them with a JPEG
  thumbs/   one small copy per photo, for a wall display
```

One setting names where all of that lives: `[paths] library = "/mnt/photos"`. Write `final` and `exclude` themselves only to rename a folder (`final = "keepers"`, still under the library) or to put one on another mount, which means dropping `library` — an absolute path beside a library is refused rather than silently prefixed, because the two would disagree about where the library is. A whole path on `--final` or `--exclude` still re-roots one run: the flag is the later word, and it takes the prefix with it while the folder the flag never mentions stays in the library. A wall display from [photo-frame](../photo-frame) is aimed at the same folder by its `PHOTO_LIBRARY` and derives the same three names, so the two agree by construction: a hide pressed on the glass renames a file into the `exclude/` that the next `ingest` reconciles, and neither program has to be told where the other's work is.

Correcting the tool is a drag and a drop: the folder a JPEG ends up in is the answer. No SQL to fix a wrong call, and nothing to re-enter. One level deep and `.jpg` only is the reach of that answer — a JPEG dropped into a subfolder of `exclude/`, or spelled `.jpeg`, is in the library and read by nothing.

There is no queue. A photo whose answers clear no bar is excluded rather than parked, because a folder someone has to work through is a decision that never gets made — and an exclusion is cheap to undo: its JPEG is in `exclude/`, and dragging it into `final/` is the whole appeal.

Runs on macOS and Linux, one binary, no runtime system dependencies (SQLite is compiled in). Deciding needs a [llama-server](https://github.com/ggml-org/llama.cpp) running [d1-2B](https://huggingface.co/LiquidAI/d1-2B) somewhere on your network. Captions need a second, vision-language model on the same server.

## Quick start

```sh
cargo build --release
photo-collect init                                        # writes $XDG_CONFIG_HOME/photo-collect/config.toml
$EDITOR ~/.config/photo-collect/config.toml               # set [paths].library, [paths].sources, [model].url
photo-collect ingest --dry-run                            # what would be processed
photo-collect ingest                                      # convert, dedupe, decide, place
```

Then, whenever you feel like it: open `exclude/` in a file manager, move the ones you disagree with into `final/`, and run `ingest` again. It reads your moves before it does anything else, and asks nobody about them.

## Triage: the folders are the interface

Move a JPEG and the folder it ends up in is the answer. `ingest` reconciles the folders at the start of the next run and updates the manifest.

| file ends up in | meaning | manifest |
|---|---|---|
| `final/` | accepted | `status=placed`, `decision=keep` |
| `exclude/` | out of the library | `status=excluded`, `decision=exclude` |

There are two folders, and you can write to either. A model exclusion goes to `exclude/`, and so does a photo you drag there, and the manifest writes both the same way: the folder is the answer, and `decision` is the verdict on the photo rather than a note about who reached for it. What a hand is visible in is that its row now stands where its own stored probabilities would not have put it — which is the count `ingest` prints as `left alone (a hand decided them)` and `stats` reports as `disagrees`. The probabilities ride in the JPEG either way, so the overrule stays legible in the file that travels.

A library with `[thumbs].on` — which is the default — has a third folder beside these two, and it is not in the table because it answers nothing about a photo. `thumbs/` holds one small JPEG per photo, in whichever folder the photo stands, under the keeper's stem with `.jpg` on the end; `rebuild` does not read it, `stats` does not count it, and deleting it is a refill rather than a repair. [What it is for](#what-gets-written).

`decision` is NULL where there is no verdict to record: a photo the run could not finish, and a copy in `final/` no row claims, which `rebuild` files as a keeper and says so about in `error`.

A failure gets no folder, and that is deliberate: "the model did not answer" is not an answer about the photo, so there is nothing to file. The source is untouched, the reason is on the row, `stats` lists the failures with it, and the next run asks again.

- The model's probabilities are left untouched by your moves. A `decision` that disagrees with the answers behind it is how you see where you overruled it — and it is what the criteria check reads when a threshold moves, so an overrule is the one thing a config change does not sweep away.
- Both gestures work, and neither costs a model call. `exclude → final` is a rescue and `final → exclude` is a veto; the row keeps the probabilities either way, so the disagreement stays visible in the file that travels with the photo.
- **One rule about deleted files: a target that is not there is made.** Both folders are the record, so a missing JPEG in either — or one with zero bytes, which is what a lost write leaves behind — is a hole in the record rather than a tidied-up one, and the next run encodes it again — from the row, without asking the model. Space is reclaimed by deleting the *original*, which this tool never touches.
- One exclusion the tool makes without asking anyone: a photo whose long side is under `[output].min_long_side` (default 640, judged on the original before any resize; `0` turns the rule off) is a thumbnail, not a photograph. It goes to `exclude/` with `too small: 600x800` as its reason. Drag it into `final/` and the next run leaves it a keeper.

## Commands

| command | what it does |
|---|---|
| `init` | write a starter config file |
| `ingest` | the whole pipeline: reconcile your hand moves, convert, dedupe, decide, place, regroup occasions — and name them, with `[occasions].name` |
| `stats` | manifest counts — statuses, decisions, categories, sizes, what's excluded |
| `rebuild` | write a fresh manifest out of the JPEGs in the two output folders, naming the occasions they spell once `[occasions].name` is on; `--dry-run` reports what the folders say and writes nothing, `--at DIR` reads a copy instead of the configured library |
| `occasions` | list the occasions the capture times spell, with the labels `[occasions].name` has derived for them |
| `grep WORDS…` | find keepers by the words in their captions |
| `backfill QUESTION` | ask one question of every keeper in `final/`, out of its own JPEG — for a category added or merged after the library was built; `--all` re-asks, `--workers N`, `--dry-run` prices it |

`ingest` flags:

| flag | effect |
|---|---|
| `--dry-run` | report what would be processed, touch nothing |
| `--workers N` | worker threads (default: one per CPU) |
| `--source`, `--final`, `--exclude`, `--server`, `--model`, `--identity` | override the matching config value for this run |

That is all of them, and it is deliberate. Every other reason a photo goes back to the model is read off the library rather than typed in, because a flag is a thing somebody has to remember to pass at three in the morning:

- **A failure is asked again on every run.** A photo whose last attempt failed has nothing on its row to retry *from* — no folder, no decision, no probabilities — so there is nothing to lose by asking once more, and a library whose server was down overnight should not wait for a remembered flag.
- **…and a run stops asking after eight photos in a row get no answer.** Because a failure is retried forever, an unreachable `[model].url` would otherwise be retried forever too — three attempts per photo, and the sleeps between them, on every run, for a library that was never going to be decided. So the run stops and says so, and exits non-zero. What makes it a *streak* rather than a total is the failure worth catching: a server misconfigured from the first photo costs eight requests either way, but one that dies at photo twenty thousand (an OOM, a rebooted box, a share that went to sleep under the weights) has already succeeded, and a counter any early success disarms can never see it coming. Eight photos in a row getting no answer is about the endpoint, not the photos — they arrive decoded, resized and oriented, and the request carries no path. The photos left in the queue are never opened, so they have no rows and nothing to tidy: restart the server and run the same command. A run that stops this way also skips the captions and the occasion names, since a run that stopped deciding has not finished deciding.
- **…and stops reading after eight photos in a row cannot be read from their sources.** An SMB share that goes away mid-run answers every later read the same way; without this rule the run would walk the rest of the queue recording an `error` row and printing a line for each photo left on it. It is the same streak and the same stop as the model's, counted on the one thing that says the source is gone — the `std::fs::read` itself, not a decoder's refusal of a file that did arrive. The rest of the queue is never opened, the captions and occasion names are skipped, and the line names `[paths].sources` (and the mounts behind it) rather than `[model].url`. Run the same command once the share is back.
- **A question nobody was asked goes back.** Add a question to the model and the next run queues exactly the keepers whose stored answers do not cover it, and nothing else. A row that holds no answers was never a candidate for the question set — the size floor excludes without asking — so it is never queued for an answer it could not be given.
- **A criteria change re-reads the library instead of re-asking it.** Take a category off `exclude_categories` or move `review_lo` and the next run re-runs every photo's stored probabilities against the new rules and moves the rows that changed, calling no model. It prints what it did and what it refused to do: `criteria: 341 rows reclassified · 12 left alone (a hand decided them, and the folder keeps their word)` — and prints nothing at all when both numbers are zero, because a threshold nudge that moved no photo is not news. The rows left alone are the ones standing where the *criteria on record* would not have put them, which is exactly what a person in a file manager looks like — so the old "this will overwrite your decisions" warning is now a count printed afterwards, and there is nothing to warn about.
- **Captions are a config key.** `[describe].enabled` is the whole switch, and the library says which keepers still have no sentence. Nothing needs passing beside it when the prompt changes, either: the prompt the captions were written under is stored beside them, so a new binary recaptions a library once and then leaves it. (The prompt is compiled in, so that day is always a new binary's.)

Of those four, only a criteria change reaches `exclude/`, and only the exclusions nobody argued with: a photo standing where the criteria *of the day* would not have put it is a photo a person filed, and the guard leaves it exactly where they left it. A new question never reaches `exclude/` at all — a photo that is out may be out because you put it there, and no question is evidence against that. Moving an exclusion back into the library is what a *folder* says, by dragging its JPEG into `final/`.

**…or ask the new question on its own, from the photos you already have.** `photo-collect backfill golden_hour` asks *one* question of every keeper in `final/`, reading the JPEGs the library wrote rather than the originals: no decode, no encode, no dedupe, no folder moves. It settles the same debt as the bullet above and costs a fraction of it, because an `ingest` re-decodes each source and re-asks every question per photo — which is what you want when the JPEGs have gone missing, and not when the library merely grew a question. The new number goes into the row *and* into the photo's own packet, so a `rebuild` still recovers it; every other probability on the row is left exactly where it was; and a keeper that has the answer is never queued again, so you can stop it halfway and run it again tomorrow. It refuses a question that is on `exclude_categories` — answering that one is deciding where a photo lives, and folders are not this command's to move — and it cannot fix a keeper that owes some *other* question too, so its last line counts what the next `ingest` will still take back to the model.

One keeper it does not leave cheaper than it found: a row holding *no* answers at all, which [the bullet above](#commands) says an `ingest` never queues. Handing that row the new number makes it a row that owes the set, so the next `ingest` takes it back and asks it all sixteen — and that is the point, because a full re-ask is the only thing that can fill a row whose answers were lost, and until it happens the keeper is a hole nothing will ever close.

**Upgrading across a rename is that same command.** `urban` and `architecture` are now one category, `buildings`, so an existing library owes the new key:

```sh
photo-collect backfill buildings --dry-run   # how many keepers, and what it costs
photo-collect backfill buildings
```

Your old `urban` and `architecture` numbers stay in the rows and packets as history and are never read again — nothing needs rewriting, and no packet version changes. Two things do need a hand: a config naming `urban` or `architecture` in `exclude_categories` now fails at startup with the list of real question names, and a `rebuild` before you've backfilled recovers rows without the new answer, which `backfill` then settles either way. Why the merge and the new-key rule rather than widening `urban` in place: [docs/design.md](docs/design.md#renaming-a-category-is-a-migration-not-an-edit).

`ingest` needs a model to decide with: `[model].url`, or `--server`. There is no flag that converts a library without one, because there is no folder left to put the undecided results in honestly. `--dry-run` is the run that asks for nothing and so needs nothing.

The manifest lives at `$XDG_STATE_HOME/photo-collect/db.sqlite3`. It keys each source by `(path, size, mtime)`, so a re-run only processes what is new or changed, and a killed run resumes where it stopped — a `.part` file left behind by the kill is cleared by the next run. The row that names a JPEG is written before the JPEG takes its name, so an interrupted run leaves a `.part` to sweep or a row owing a file — never a published JPEG no row claims. A run also proves both output folders can be written before it asks the model about anything, so a share mounted read-only costs you a sentence at the start rather than thirty thousand decisions. A source tree that has been renamed, remounted, or restored from backup follows its rows instead of being re-ingested ([the cascade](docs/design.md#why-re-running-is-cheap-the-cache-key-and-the-cascade)) — and a run says which of its three cases each queued photo falls under before it starts, [below](#what-a-run-says-while-it-works), so "cheap instead of re-ingested" is a printed number rather than a promise.

One move it makes that no single rename could: two sources that trade places, where each file now sits on the path the other's row is keyed by. Neither row can follow its bytes alone — every path is occupied — but the pair is provable by content hash, so both rows move together, both JPEGs stay exactly where they are, and nothing is re-encoded or asked. What the hashes *cannot* explain is refused instead: a photo whose file has become a copy of something else keeps its JPEG, its answer and its row, and says `two files disagree about that name` in the run and in `stats` until it is sorted out. Either way your source tree is untouched, because this tool reads sources and writes only the two folders.

## What a run says while it works

`ingest` names its folders before it reads a single thing, so the question "did this start, and is it pointed where I meant" is answered in the first second:

```
ingest: /mnt/photos → final /vol/lib/final · exclude /vol/lib/exclude
```

Then, while the passes that have to read the whole library are still going, one line every five seconds:

```
… listing folders /vol/lib/exclude · 9021 JPEGs (6.4s)
… scanning /mnt/photos/2019/03 · 12410 photos (14s)
… scanning /mnt/photos/2024/06 · 34104 photos (1m04s)
```

Those two passes — the folders listed, the sources walked — scale with the *library*, not with what is new, so a first ingest over a big one spends minutes there before a single photo is queued. That was the quiet: not a hang, but a run with nothing it could honestly report yet. A pass that finishes inside five seconds prints nothing, so an ordinary run still ends with the one summary line below. The folder each line names is the point: a slow start then says which of your two output folders is the slow one, and how far into the sources the walk has got.

`rebuild` beats those two plus the pass that dominates it — reading every packet — and an ingest beats its packet read as well, but there it is only the JPEGs no row claims a name for, which on an ordinary run is none. Where that line does appear it counts out of a total, because the file list is known before the read starts:

```
… reading packets · 12400/33480 (22s)
```

A beat speaks when a thing *finishes*, so a run wedged on one `stat` that never comes back — a share asleep under a folder — goes silent rather than reporting the wedge, and its last `…` line names the folder the pass was last *in*: where to look first, not proof of where it stopped.

Once the walk is over, a run with work to do says what that work is made of before it opens a single photo:

```
queued 25159: 23100 cache key moved · 1203 no row · 856 missing JPEG
```

This is the answer to "is this run redoing something I already paid for", and it comes at the front because that is when the question gets asked — a run you stop twenty thousand photos in prints no summary at all. `no row` is a path the manifest has never read, which is the only thing knowable this early: a photo that is genuinely new and one whose folder was renamed both look like that, and rule 2 has not hashed anything yet. So this line is a forecast and the `cascade:` line under the summary is the invoice — a renamed share prints `no row` at full volume and then reports `renamed` with nothing in `asked`. `cache key moved` is a source whose `(size, mtime)` changed — touched, restored, re-exported — and its content hash usually settles that for one database update rather than a re-encode, which the run reports at the end as `re-keyed`. `missing JPEG` is a keeper or an exclusion whose file went away: it is written back out of the row's own answers, so it costs an encode and no request. `new question` is the one that reopens a photo a model has already answered, so a queue full of them means this binary is asking something an older one never did; `retry` is a failed row being asked again, and `source returned` a retired row's source turning up. What any of them really costs is `asked`, below.

During the queue itself a run prints every hundredth photo, in the summary's words for the numbers a run in progress can honestly answer:

```
[700/25159 done] asked 12 · wrote 588 (final 576 · exclude 0 · small 12) · dup 46 · unsupported 0 · errors 0
```

The `[n/total]` head counts photos finished, out of the *queue* — not out of the library the scan reported a minute earlier. What it leaves out is what a run in progress cannot know yet: `untouched` until the queue is built, `gone` until the retirements run, and the `exact`/`near` split, which is worth one number while the line is moving.

A run then prints one summary line, in the order it earns the numbers, plus a second one only when the cascade moved rows:

```
scanned 34104 · untouched 33500 · queued 604 · asked 590 · wrote 590 (final 512 · exclude 78 · small 0) · dup 14 (exact 8 · near 6) · unsupported 0 · errors 0 · gone 0
cascade: 41 renamed · 306 re-keyed
```

It reads as four questions in the order they get answered — what did you look at, what did you need to do, what did it cost, what is different now — and one word per idea:

| word | meaning |
|---|---|
| `scanned` | source files the walk found, under every root it searched |
| `untouched` | of those, the ones the run never opened: their rows matched their files and their folders. This is the cache key doing its job, the number to watch on a re-run, and the one figure on the line that is derived rather than counted — `scanned − queued`, always |
| `queued` | the ones it owed something to — the same number as the `queued …` line above, and the denominator of `[n/total]` |
| `asked` | photos handed to the decision model, counted as they leave the machine, so one that timed out still counts. The only number on the line that costs money — and a floor on the spend rather than the total, because one ask is retried up to three times inside the client on transport trouble and 429/5xx |
| `wrote` | JPEGs written, into either folder. Deliberately not `placed`, which means "standing in `final/`" everywhere else in this tool while this count includes exclusions |
| `final` · `exclude` · `small` | where those writes landed, with the size floor's share called out: `final + exclude + small = wrote` |
| `dup` | sources folded into a keeper rather than written — `exact` by content hash, `near` by perceptual hash. They own no file, so they are not in `wrote` |
| `unsupported` | photos this *binary* cannot decode, a HEIC without `heic`. Not the standing count `stats` prints: a run records only what it met today |
| `errors` · `gone` | rows that failed, and rows whose source stopped being under a root this run searched |

Every one of those is *this run's* number. The library's own totals — how many keepers, how much space, what is out — are `stats`, which reads the manifest rather than the run. And what the cascade did to rows that were not re-decided is the line under it: `renamed` moved to a new source path, `re-keyed` had its `(size, mtime)` refreshed after the content hash vouched for the bytes, `re-stamped` had its packet rewritten to name a path that moved.

An idle run ends `nothing queued · 42279 photos untouched · 3140 rows this build cannot read` when a stripped binary is sitting on formats it can't decode — it never says nothing is left to do when the build is what's short.

The one pass that can outlast the rest without asking anything of a model is the thumbnails. Turning `[thumbs].on` on over a library you ingested last year means decoding every photo you already decided about, once, and a run doing that is indistinguishable from a hung one unless it says so:

```
thumbs: 41220 to make
… thumbnails /vol/lib/final · 6120/41220 (52s)
thumbs: 41220 made
```

`--dry-run` prints the first line and stops. After the folder is full neither line ever appears again: the pass is a folder listing and a name comparison, and it opens a file only for a photo with no thumbnail.

A run that stopped asking says so under its summary, last on the screen because it is the thing to act on, and exits non-zero:

```
scanned 34104 · untouched 0 · queued 34104 · asked 8 · wrote 0 (final 0 · exclude 0 · small 0) · dup 0 · unsupported 0 · errors 8 · gone 0
stopped: 8 photos in a row got no answer from the decision model, so the other 34096 wait for the next run — as do the captions and the occasion names · check [model].url and [model].name; each reason is printed above, beside its own path
```

A source stop prints the same shape with the mounts named instead — `could not be read from their sources … check that every root in [paths].sources is mounted` — and the speech is the same: the rest of the queue was never opened, so run again once it is back.

`stats` reads the same library back out:

```
status:   dup_exact=1204  dup_near=611  error=3  excluded=9021  gone=37  placed=33480
          37 of the retired ones still name a JPEG, which `placed:`, `occasions` and `grep` do not count
decision: exclude=9021  keep=33517
categories: portrait=8123  occasion=951  nature=4402
excluded: blur sensitive document screenshot
near-duplicate flagged: 611
placed: 8211.4 MiB of JPEGs, from 41022.9 MiB of originals
failures: 3
  /mnt/share/Photos/2024/DSC_0417.CR3: the model refused this photo
  /mnt/share/Photos/2024/DSC_0418.CR3: read timed out after 30s
  /mnt/share/Photos/2023/IMG_2201.jpg: reply held no probabilities at all
names: 397 of 412 occasions named (from their own categories and captions; [occasions].name)
identity: plain (what the next run writes; files already stamped keep their own form)
```

Nothing lists photos waiting on you, because nothing is: the pile you would work through is `exclude/`, and every file in it carries the probabilities that put it there. A failure is the one thing with no file to look at, so `stats` prints it with the reason the row recorded — and the original is always one `open` away. (The exception is a run that could not reach the model over a photo an earlier run had already placed: the photo keeps its JPEG, so `rebuild --dry-run` reports it as `unfiled` — the file says keeper, the row says unfinished — and the next `ingest` squares the two, because a failed row is asked again on every run.)

A retired row is the other place `ls` and the numbers part. `gone` says only that the *source* left, so the row goes on naming the JPEG an earlier run stamped — a file a file manager shows you in `final/`, while the byte totals, `occasions` and `grep`, all of which read the row, pass it by. That is what the indented line under `status:` in the sample above counts: retired rows still naming a JPEG, as a number rather than a listing, because a library with a drive unplugged has one of these per photo. It is also why `decision:` in that sample reads 33517 keepers against a `placed:` line 37 short of it: a retired photo keeps the answer it earned, so the two lines count the same keepers with different questions. The count reads the rows rather than the folder, which is what keeps `stats` a command that opens no photo — and so a retired row whose JPEG you deleted by hand afterwards is still counted.

## Auditing

`photo-collect rebuild --dry-run` says what the folders and the manifest disagree about, writes nothing, and exits non-zero while a person still has something to look at — so it works from a script. `ingest` reconciles the same way before it queues a single photo, printing `folders: into final 4 · into exclude 11`, and ends by naming what it left standing: `2 in the folders are not what a row says they are`.

The two reads differ in cost and not in vocabulary, because they are the same read. `ingest` stats every row that claims a file and then opens the packet of every file *no row claims by name* — one read per gesture rather than one per photo, which is the only way a hide survives a file manager numbering a name on a collision (`IMG_1 (1).jpg`). A `rebuild` reads every packet, which is what writing the manifest costs anyway, and so is the one pass that can ask a JPEG whether the provenance inside it agrees with the row pointing at it. A filename can carry a hash, but only the packet says where the file came from.

| finding | what it means |
|---|---|
| `moved` | a JPEG is standing in the folder its row does not name |
| `missing` | a row that names a folder holds no file, under any name |
| `orphan` | a stamped JPEG names a source no row stands behind |
| `disagrees` | the file's `sha=`, `phash=` or source identity contradicts its row |
| `unstamped` | the file holds no packet, so nothing in it vouches for it |
| `unreadable` | it could not tell, and says why |
| `unfiled` | a failed row's JPEG is still standing in a folder; the next run asks again |
| `unread row` | the row's `status` holds something this build has no name for |

Everything but `disagrees`, `unstamped` and `unreadable` is settled by `ingest` — which files the photo where it stands, or re-creates the JPEG it owes — or by a `rebuild`, which writes the rows the folders imply. Those three are left to a hand on purpose: a file whose own bytes contradict the manifest is not a thing to guess at. "No packet" is evidence about a photo; "I could not read it" is evidence about the read — a share that timed out is not a folder of unprovenanced files. A disagreement is settled by your hand, or by deleting the JPEG it is standing behind: a folder's row with no file is a row owed one, and the next run writes the packet again from the source.

## Configure

`photo-collect init` writes `$XDG_CONFIG_HOME/photo-collect/config.toml` with every key commented out and every default spelled out; `--config` points at a different file.

```toml
[paths]
library = "/mnt/photos"                   # the one line a library needs: keepers go to <library>/final,
                                          # exclusions to <library>/exclude, small copies to <library>/thumbs
sources = ["/mnt/share/path/to/photos"]   # originals, scanned recursively
final   = "final"                         # a folder name beside a library; a whole path only with none
exclude = "exclude"                       # out of the library; every exclusion keeps a JPEG here

[model]
url  = "http://192.0.2.50:8080"         # llama-server base URL; a trailing /v1 is tolerated.
                                          # ingest needs it: a run that cannot ask cannot decide
name = "d1-2B"
exclude_categories = ["blur", "sensitive", "document", "screenshot"]
review_lo = 0.35                          # at or above this, an excluded answer takes the photo out
category_min = 0.5                        # the floor at which an answer counts as a category

[dedup]
near = "skip"                             # "skip" keeps the first of a burst; "keep" places all
near_threshold = 6                        # Hamming distance of 64

[output]
long_side = 2048
quality = 92
min_long_side = 640                       # under this, exclude it as a thumbnail; 0 disables
identity = "plain"                        # what a JPEG says about where it came from

[thumbs]                                  # small JPEGs of every photo, in `thumbs/` beside the other two
on = true                                 # on by default: the consumer is a frame pointed at final/,
                                          # and a feature that must be enabled to be seen ships off.
                                          # The honest cost is the first run after you turn it on —
                                          # every keeper already decided about gets decoded once,
                                          # which is minutes on a big library and prints as it goes.
long_side = 640                           # the long edge, resized to *fit*: the photo's own shape is
                                          # kept and nothing is padded out to a square, so a tile and
                                          # the full photo it grows into agree about where the picture
                                          # ends. 640 is a wall tile baked at a retina device pixel
                                          # ratio, which is what the frame renders at too. Changing
                                          # this does not re-make the thumbnails that are already
                                          # there; emptying `thumbs/` is what asks again.
quality = 72                              # these are drawn at a fraction of their own pixels

[occasions]
gap_hours = 4                             # the longest gap that is still the same occasion
min_photos = 5                            # a shorter run gets no occasion
name = false                              # label each occasion, from its own photos' categories and captions.
                                          # The one occasions key that costs model calls: one short
                                          # generation per occasion that has no label yet, at the end of
                                          # every `ingest` and `rebuild`. Needs [describe].url.

[workers]
# count = 8                               # omitted or 0 = one per CPU

# [describe]                              # a SECOND model: a vision-language model that can write
# enabled = false                         # write alt text for keepers at the end of every `ingest`.
#                                         # The whole switch: the library says which keepers have no
#                                         # sentence, and the prompt its captions were written under
#                                         # is stored beside them, so a changed prompt recaptions
#                                         # everything once with nothing passed on the command line.
# url = "http://192.0.2.50:8080"        # deliberately not defaulted from [model].url
# name = "lfm-vl"
# workers = 4                             # match this to llama-server's --parallel
# max_tokens = 2048                       # the ceiling on one generation, sent as `max_tokens`. A fuse
                                          # on a runaway decoder, not a budget for an answer; keep it
                                          # under the -c the server runs with
```

Notes worth reading once:

- `sources` takes as many roots as you have drives, shares, or import folders, and they are **one library**: dedup is global. A root nested inside another is walked once. A root that could not be scanned — unmounted, asleep, or mounted-but-empty — is skipped with a warning and its rows are left alone, so the drives that *are* there still get ingested and nothing is recorded as deleted.
- `exclude_categories = []` excludes nothing by content; only the size floor still applies. A typo there fails at startup, naming the known questions.
- Taking a category *off* `exclude_categories`, or moving `review_lo`, reaches the library you already have. The next run re-reads the stored probabilities of every photo that has any and moves the rows the new rules place differently — arithmetic, no model — and prints both halves of what it did: `criteria: 341 rows reclassified · 12 left alone`. What it leaves alone is every photo standing where the criteria *of the day* would not have put it, which is a gesture made in a file manager, and that keeps your word.
- `[thumbs].on = true` is the default, and the run that turns it on over a library you ingested last year is the one that pays for it: every photo gets decoded once to fill the folder, which is minutes on a real library and prints as it goes. `--dry-run` says how many first. Changing `long_side` afterwards does not re-make anything — thumbnails are keyed on their name and nothing else — so emptying `thumbs/` is what asks for them at the new size, and `on = false` writes nothing, reads nothing, and creates no folder to wonder about.

## The model servers

The decision model answers sixteen `noul` questions per photo and generates no tokens, which is what makes a 30,000-photo library cheap. Point `llama-server` at it and set `[model].url`:

```sh
llama-server -hf LiquidAI/d1-2B-GGUF:Q8_0 -b 8192 -ub 8192 --port 8080
```

The questions, which are also the library's categories. Fourteen describe what a photo is **of**:

`portrait` `child` `selfie` `pet` `food` `nature` `golden_hour` `buildings` `vehicle` `occasion` `sports` `art` `screenshot` `document`

Two judge the photo itself, and are stored as probabilities and never listed as categories: `blur` `sensitive`.

Every one is answerable from the frame alone, by someone who has never met the photographer — which is why there is no `travel` question, why `occasion` asks whether a celebration is *visible* rather than whether the photo was taken at one, and why the sky question is named `golden_hour` rather than `sunset`: no frame says whether the sun is rising or setting, and plenty of the photos you'd browse for it have no sun in them at all. Answerable is not the same as *reliably* answered, though: `buildings` used to be two categories, `urban` for a street and `architecture` for a single building, and the boundary between them was a count — the kind of question a small model gets wrong on the same photo twice.

There is no cap on how many questions d1-2B answers in one pass, so the limit that matters is the batch: `llama-server` reads a request in one batch, which has to hold the picture *and* the words, and a picture takes at most half of `-ub`. At the `-b 8192 -ub 8192` above that is 4096 tokens of photo and about 4096 of questions, and these sixteen render to roughly 1200 — so room for several more, and the thing to watch is a question whose yes/no criteria run to a paragraph, not the count. A build that pushes the set past the batch fails every photo, and a test says so before you find out that way.

Calibrate before trusting the defaults: the model ships calibrated in general, not for your library, and `review_lo` is where a bad number bites — set it too low and keepers start landing in `exclude/`. Run a few hundred labeled photos through and read what came back: `exiftool -UserComment` prints one photo's probabilities out of its own file, `review_lo` is the line they are read against, and whichever excluded question cleared it is why that photo is out. Nothing spells the sentence for you — `stats` prints the configured exclusion list and the counts, and the numbers are where the detail lives.

Two server-side details are worth confirming before a long run, because if either is wrong it fails *every* photo rather than a few: `/v1/systemone` reads label probabilities, so llama-server may need `--logprobs-mode raw_logprobs`; and every request sends `"state": null` with the image as the whole state, which some checkpoints reject. The cheap test is an `ingest` over a handful of photos — a server that has this wrong fails all of them, and the summary line says so in seconds.

Captions need a generative model, which d1-2B is not. It is a second `llama-server` process, so it needs a port the first one is not holding:

```sh
llama-server -hf LiquidAI/LFM3-VL-2B-GGUF:Q4_0 -c 16384 --port 8383 --jinja
```

`[describe].url` is a separate key rather than a default from `[model].url`, because pointing it at the deciding model would fail every photo in a way that looks like a broken server. If you do get that pairing wrong, the caption pass notices — it stops after eight failures with nothing succeeded, rather than spending the afternoon failing thirty thousand times. Aimed straight at a server holding only d1-2B, that mistake answers 501 and the server says so in its own words. The quieter version is a router serving both models, which answers 200 with an empty completion; the per-photo line above the stop then reads the numbers out of the reply. `completion=0 finish_reason=length` is no room left in `-c`. An empty `content` beside a full `reasoning_content` is a model that ran out inside its own thinking. `completion=0 finish_reason=stop` from a model answering under a name you did not ask for is a checkpoint that cannot write. `curl http://127.0.0.1:8383/v1/models` prints what is behind the address, and `architecture.output_modalities` is the field to read: `["text"]` writes, `["decisions"]` does not.

**`max_tokens` is a fuse, not a budget.** `[describe].max_tokens` — 2048 unless the file says otherwise — caps one generation. The ceiling used to be sized for the answer, 128 tokens for a 15-to-25-word caption, and a thinking model spends its budget *before* it answers, so the generation stopped mid-thought and every keeper came back with an empty caption at HTTP 200. A ceiling that small is a second prompt nobody wrote. What a ceiling is actually for is a decoder in a repetition loop, which otherwise runs until the server's context is gone while every other worker waits behind it; 2048 stops that in seconds and still leaves a thinking model room to think. Keep it under the `-c` the server was started with, because an answer that reaches either number stopped mid-sentence — and a stopped answer is refused rather than stored. Half a sentence is what a screen reader reads aloud, and a half a *label* is worse than that: having a name is what takes an occasion off the naming queue, so a truncated one is the single outcome no later run would ever revisit.

The other length rules live where the length is understood, since a byte ceiling cannot tell a runaway from a thinker. A caption over 40 words, or an occasion label over 60 characters, is refused and sent back to the model as a transcript — your ask, its own answer, and one line naming the rule it broke — and a second refusal is a counted failure that leaves the row's `alt` NULL, or the occasion unnamed, for the next run. The retry has to change what the model is shown: both writer passes are greedy, so repeating the request earns the same answer back. A landmark claim over six words is the exception, and the mildest one — the claim is dropped and the caption beside it kept, because a description is worth more than a guess about a place.

Cost is still the thing to measure before a long run, and it is not where it looks. A caption request is mostly *reading*: a couple of thousand prompt tokens for the photograph against a few dozen for the sentence, so a keeper that thinks for 400 tokens costs a fraction more in tokens and a great deal more in seconds. Seconds are what a pass over thirty thousand keepers is measured in, and one inference slot serves them one at a time. `photo-collect ingest --dry-run` counts what is owed before anything is asked; if the answer is too slow rather than too dear, turn reasoning off on the server.

Why sixteen independent questions rather than one multiple choice, and why exclusion is a configured list rather than a keeper score: [docs/design.md](docs/design.md#the-decision-model).

## What gets written

**Filenames** are `20240714-143022_a1b2c3d4.jpg` — EXIF capture time (file mtime as fallback), plus the first 32 bits of the perceptual hash. Names sort chronologically and the suffix is a visible dedup handle. A taken name becomes `-2`, `-3` rather than overwriting.

The first fifteen characters are the capture second, and they sort on their own: `20231231-235959…` before `20240101-000000…`, and every `-2` a collision adds comes after them. That is a promise to the reader as much as a property of the writer — an ordering by capture time is a directory listing, not a database query or forty thousand `exiftool` calls — and it is held down by a test rather than by this sentence, because a format with two readers is a format somebody eventually tidies.

**`thumbs/` holds a small JPEG per photo**, in whichever folder the photo stands, under the keeper's stem with `.jpg` on the end — a thumbnail is a JPEG whatever the keeper was — for anything that wants to draw a wall of photos without fetching the library:

```
final/20240714-143022_a1b2c3d4.jpg    the keeper, 2048px on the long side
exclude/20240714-143022_a1b2c3d4.jpg  the same photo, out of the library
thumbs/20240714-143022_a1b2c3d4.jpg   that photo, 640px on the long side
```

The name *is* the mapping, so finding a thumbnail is one string comparison and no program needs this tool, its config or its database to draw one. `final/` is flat for this tool and the fill pass does not recurse into it, so a keeper in a subfolder is named by photo-frame alone; the two rules agree wherever this tool can produce a name. Four things about it are worth knowing:

- **It is a cache, not a third folder.** `final/` and `exclude/` are the two answers a photo can get; `thumbs/` is an answer about nothing, and a `rebuild` does not see it. Delete the whole folder and the next run makes it again; `stats` says the same thing either way.
- **Contained, never cropped, and upright in its own pixels.** A 4000×3000 gives 640×480 and a 3000×4000 gives 480×640 — the photo's shape survives and nothing is padded out to a square. A square tile looks better on its own and disagrees with the full photo about where the picture's edges are, which is exactly what a viewer that grows a tile into the whole screen cannot afford. And the turn a phone recorded is in the samples, not in a tag: a `thumbs/` copy carries no EXIF at all, because some renderers obey `Orientation` and some — iOS 9's canvas, for one — paint the stored pixels and never look, so the only arrangement correct on both is the one with nothing to disagree about.
- **Both folders get one, and the frame decides what to draw.** A tile belongs to the photograph, not to the verdict, so a photo a rule or a person threw out has one too — and a photo you drag out of `final/` keeps its tile while it is out, which is why dragging it back is free. What decides whether a display may *see* a tile is the reader, not the cache: `photo-frame` answers `/thumbs/<name>` only for a photo in its own scan of `final/`, so an exclusion's tile is never sent to a client. *Photo* here means whatever stands in either folder — the fill pass asks the folders, not the manifest — so a JPEG no row claims still gets a tile.
- **A missing one is a hole, not a mystery.** The end of every `ingest` lists both folders and decodes whatever has no thumbnail — so a library that turns `[thumbs].on` on after the fact is filled in by one run, a tile deleted beside an exclusion is made again on the next run, and a run with nothing missing opens no file at all. A keeper the pass cannot decode prints its own name and is left a hole; it does not stop the pass, because one unreadable file says nothing about the folder beside it. A folder that will not *receive* a thumbnail is the opposite case — it answers the same way forty thousand times in a row — so it prints once, the rest of the run stops trying, and the summary says how many were `left for the next run`.

Nothing here waits on a reader: the folder is written whether or not anything draws from it. `photo-frame` is the reader it is written for — it keeps a `thumbs/` out of its scan, serves a small copy at the photo's own path under `/thumbs/` — only for a photo in its own scan of `final/` — and fills a wall of tiles from those rather than from the keepers — but no part of `ingest` asks whether a frame exists, and a library nobody displays still pays the same small decode to hold one.

**Every output JPEG carries an EXIF packet** describing the photo it came from, so a keeper is readable by something that has never heard of this tool. Every one written into `final/` or `exclude/`, that is, and not a thumbnail: a copy in `thumbs/` carries no EXIF at all, which is the other half of its drawing the same way everywhere.

| tag | what |
|---|---|
| `DateTimeOriginal`, `DateTimeDigitized` | the capture time the filename is spelled from |
| `ImageDescription` | the caption, once `[describe].enabled` has written one |
| `Software` | `photo-collect` and the version that wrote the file |
| `UserComment` | a line-oriented `key=value` packet: `pc=1`, `fmt=`, `size=`, `mtime=`, `w=` and `h=` (the source's pixels, before any resize), `sha=`, `phash=`, `taken=`, the source identity, `ans=` (the model's probabilities as JSON), and one `dup=` line per source folded in by dedup |

`exiftool -UserComment final/20240714-143022_a1b2c3d4.jpg` prints it. Three things follow from the packet being written rather than copied:

- **The models are never sent any of it.** The bytes POSTed for a decision are the JPEG with no EXIF segment in them at all, so `[model].url` can name a machine that is not yours.
- **Nothing about the camera survives.** No makernote, serial, lens data or GPS reaches an output. What is embedded is what this tool measured.
- **The source's metadata is replaced, not merged.** The packet is spliced into the finished JPEG, so stamping touches no pixels and a stamped photo hashes exactly as the unstamped one did.

**`[output].identity` controls what a file says about where it came from.**

| | in the JPEG |
|---|---|
| `plain` *(default)* | `src=/photos/source-c/DSC_0412.CR3` |
| `none` | nothing; `sha=` is the only handle |

A library assembled from four people's drives puts four names and their folder habits into every path, and none of that is yours to publish in a JPEG that leaves the house — which is what `none` is for. `plain` is the default because it is the form you can read with `exiftool` and no database: the packet says where the photo came from, in the same words `ls` does.

There is no middle setting, and the reason is the manifest. A form that hashes part of a path and writes the rest in the clear makes the database as durable as the photos, because the hashed part cannot be turned back into a folder without the value it was hashed with — so a recovery needs that value handed to it, and losing it costs a read pass over every source. Both forms here spell their claim in full, so neither can be lost and `rebuild` needs nothing but the folders.

A file keeps whichever form it was written in until it is rewritten for a reason that already existed, so changing this key moves the library forward lazily. ([More](docs/design.md#why-identity-is-two-forms-not-three))

**The manifest is a cache, not the only record.** Everything it knows about a photo lives inside that photo's own file, and `photo-collect rebuild` is the proof: it writes a fresh database out of the two output folders and nothing else — one packet read per JPEG — and prints what it could not recover.

```sh
photo-collect rebuild                    # over the configured folders
photo-collect rebuild --at /mnt/backup   # out of a copy, nothing configured
photo-collect rebuild --dry-run          # the report only, and nothing written
```

It needs nothing beside the folders: no database to inherit a secret from, and no source tree to resolve a name against — every row it writes takes its identity from the packet it read, so the same folders give the same library whether or not the share is mounted. The database it replaces is kept beside the new one under a timestamped name. [What does and doesn't come back](docs/design.md#what-does-not-come-back).

## Occasions

An **occasion** is a run of placed photos whose capture times have no gap longer than `[occasions].gap_hours` (default 4) and number at least `min_photos` (default 5). Everything else is an ordinary Tuesday. The grouping is recomputed from capture times at the end of every `ingest`, in milliseconds, and it decides nothing: no photo changes folder or category because of the occasion it landed in.

```sh
photo-collect occasions                            # the newest 30 occasions
photo-collect occasions --since 2024-06-15 --limit 200
photo-collect occasions --refresh                  # recompute, then list
photo-collect occasions --occasion 20240615-180000  # one afternoon, in full
```

```
20240615-180000    312 photos  18:00→21:10   wedding, backyard, ~20   portrait,occasion,food  20240615-180000_a1b2c3d4.jpg .. 20240615-211012_9f8e7d6c.jpg
20240609-120233     18 photos  12:02→13:05   picnic, dog, park        nature,pet              20240609-120233_5c3d2e1f.jpg .. 20240609-130510_77aa00bb.jpg

412 occasions · 30112 of 33480 placed photos grouped · gap 4h · min 5 photos · 397 of 412 named ([occasions].name is on)
```

An occasion's label is derived, not typed: with `[occasions].name = true` the end of each `ingest` and each `rebuild` asks the description model once per occasion that has no label yet — from its categories and the captions under it, no images — and stores what it says. It is off by default because it is the one part of a run measured in generations rather than milliseconds, and it needs `[describe].url`.

Because having a label is what takes an occasion off that queue, an interrupted sweep finishes itself, a nightly run asks about nothing, and a label you change yourself outlasts every run after it:

```sh
sqlite3 $XDG_STATE_HOME/photo-collect/db.sqlite3 \
  "UPDATE occasion_names SET name = 'Sample wedding' WHERE occasion_id = '20240615-180000'"
```

Delete the row instead of updating it and the next pass derives a fresh one. A name is a cache entry, which is also why a rebuild names a recovered library rather than leaving it anonymous.

Being a cache entry costs one thing worth knowing about. An occasion's id *is* its first photo, so a regroup that gives an afternoon an earlier start gives it a new id, and the label filed at the old one goes with it — a `gap_hours` you corrected re-derives the whole library's names once. Both `ingest` and `occasions --refresh` print that when they do it (`· 3 occasions lost their labels — …`), because with `[occasions].name` off a label is the only value in the database nothing recomputes, and a listing that cost you three of them without a word would be the worst way to find out.

Why occasions are derived rather than asked, why the naming pass never overwrites a name, and how the tool resolves EXIF-vs-mtime timezones without a timezone database or a config key: [docs/design.md](docs/design.md#occasions).

## Captions and search

Sixteen yes/no questions cannot say anything that isn't one of those sixteen, so alt text is a second model on the same server. Turning it on is one config key:

```toml
[describe]
enabled = true                            # keepers with no caption, at the end of every ingest
url = "http://192.0.2.50:8080"
```

```sh
photo-collect ingest --dry-run            # how big that job is, generating nothing
photo-collect ingest                      # the captions, at the end of the run
```

The purpose is accessibility first: alt text for a screen reader, and a sentence that survives a photo being emailed somewhere its filename can't follow. The pass is opt-in — a config key rather than a flag, because it generates tokens and nobody can say in advance what a library will cost — it runs over keepers only, and it runs last: captioning the pile about to be excluded is pure waste.

Two things decide which keepers get a sentence, and both are read off the library. `photos.alt` is the resume marker, so an ordinary run describes only the keepers that have none, and a backfill works oldest-first so an interrupted sweep covers your history rather than last weekend. And the prompt the captions were written under is recorded beside them: when the prompt in this binary is not the one on record, every sentence in the library is a reply to something nobody is asking, so the next run queues them all — once. (The prompt is compiled in, so that day is a new binary's.) A `rebuild` is deliberately not such a day: it recovers captions out of the JPEGs, which carry the sentences but not the question that asked for them, and re-paying for readable ones is the expensive direction to guess.

The prompt refuses to guess at names, brands, or relationships. Read a dozen captions of your own photos before trusting it: an invented detail gets read aloud to someone who cannot see the photo.

```sh
photo-collect grep sandcastle dusk
photo-collect grep "harbour bridge" --limit 200
```

It is called `grep` rather than `search` on purpose: it matches the words the captioner happened to choose, every term has to appear, and `%` is a character rather than a wildcard. It cannot find a sandcastle captioned "a child digging in the sand".

## Dedup

- **Exact duplicates** (identical sha256) are always skipped and recorded.
- **Near-duplicates** (perceptual hash within `near_threshold`, default Hamming 6 of 64) cover bursts, re-encodes, and the same shot stored as JPEG and RAW. `near = "skip"` keeps the first photo and records the rest; `near = "keep"` processes everything and flags them.

Duplicates are skipped before the model call, so bursts cost zero inference. Nothing is ever deleted — duplicates are queryable rows. A duplicate has no JPEG, so the keeper carries one `dup=` line per folded source instead, refreshed at the end of every run ([which row is the keeper, and why the list is capped](docs/design.md#dedup)).

Which photo of a burst wins is whichever one a worker reached first, not the sharpest or the earliest shot.

## Building

```sh
cargo build --release                        # JPEG, PNG, TIFF, HEIC
cargo build --release --no-default-features  # without HEIC support
cargo build --release --features raw         # and RAW (CR2, NEF, DNG, ARW, …)
```

Building needs a C compiler for the bundled SQLite.

| feature | default | why you'd change it |
|---|---|---|
| `heic` | on | `zune-heic` is a pure-Rust decoder whose output is bit-identical to libheif, but HEVC *patents* are unsettled — build without it if you hand the binary to anyone else |
| `raw` | off | `rawler` is LGPL-2.1 (a distribution obligation) and pulls in a whole RAW pipeline. It also raises the Rust you need to 1.89 |

A format this build can't decode is recorded as `unsupported` and skipped, counted on the summary line. Rebuilding with the feature *is* the migration: the next `ingest` picks those rows up on its own. And stripping a feature never undoes what a build with it placed — a photo already in `final/` keeps its JPEG, its decision and its capture time when a stripped binary walks over it ([why](docs/design.md#why-a-build-with-fewer-decoders-never-costs-a-photo)).

## Known rough edges

- RAW orientation is read from EXIF and applied here; if a RAW ever comes out double-rotated, rawler is already applying it and the `apply_orientation` call in `decode.rs` should go.
- HEIC rotation is applied by `zune-heic` and the EXIF date is read separately — verify on a sample that iPhone photos come out upright exactly once. 10-bit HEIC is rejected and recorded as an error.
- Timestamps mix two bases: EXIF capture times are local, the mtime fallback is UTC. Inside the tool the difference is voted out of the library itself; outside it, a `sqlite3` query over `taken_at` is still comparing two clocks.
- Filenames that are not valid UTF-8 are skipped and reported, not ingested: rows are keyed by path text, and a lossy conversion would let two files claim the same row.
- Schema changes are one-way doors: a binary from before a column change and a database written after one do not open each other's files, and nothing migrates them for you. Copy `db.sqlite3` before the first run of a new build if you want the option of going back ([why that is the rule](docs/design.md#migrations-are-one-way-doors)).
- Categories and captions are descriptive only — nothing routes a photo on either, so a wrong one costs you a bad query and never a photo. `photos.landmark` is the sharpest form of that: a place name in `grep` output is a small model's claim. The same goes for an occasion's label, which is why nothing files a photo because of the afternoon it was named into.

## Documentation

- [docs/design.md](docs/design.md) — why it works this way. The reasoning behind every choice above, including the ones that look like quirks.
- [docs/plan.md](docs/plan.md) — the plan in progress, always at that path: version the library, stop re-decoding a file that refuses to be read, stamp the packet at encode, and where a disagreement repairs itself rather than reporting.
- [docs/archive/](docs/archive/) — the retired record of each finished phase, with the table that resolves the `vN step M` citations in code comments. When a document and the code disagree, the code is right.
