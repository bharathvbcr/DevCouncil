# Security Impact: the write gate reads DevMap's declared subsystems

Issue #16, part 2. Two changes are described here:

- The gate reads the declared subsystems. This **widens** which unplanned writes the DevCouncil write gate allows, and to decide whether it may, opening the gate **runs a program**: `devmap status`, described in section 3. Before, opening the gate only read files.
- The gate uses a code graph only when it is shown to be this checkout's own. This **narrows** the gate: an agent without a lease could put another graph there and open the directories its false imports name. Where nothing shows whose the graph is, the gate has no map and lends only the planned file's own directory. The owner chose this over keeping the graph with a warning.

## 1. What was wrong

The gate's subsystem-neighbour rung judges an unplanned write by a map of the repository: which subsystem a file is in, and which subsystems are coupled. DevMap writes that map as two files in its state directory:

| File | Written at | Says |
|---|---|---|
| code graph | `<state>/graph/code_graph.json` | every symbol, every coupling, and an area that is always the file's own directory |
| repo map | `<state>/repo_map.json` | the declared subsystems, which are usually larger (a package, a crate) |

The Go loader looked for the second one at `<state>/graph/repo_map.json`. No producer has ever written it there:

- `rust/devmap-extract/src/paths.rs` has held `REPO_MAP_RELPATH = "repo_map.json"` since the constant was added (`ee595607c`, 2026-09-11). The Rust CLI and the retired Python producer before it wrote `.devcouncil/repo_map.json`.
- `graph/repo_map.json` first appears in Git history in `25ca606f5` (2026-12-11), the commit that added the Go reader, and only in Go readers and their tests since.

So the declared subsystems never reached the gate, and the tests did not notice because they put the file where the reader looked. The wrong location is gone, with no fallback to it.

## 2. What the declared subsystems change

This section compares a gate that uses only the code graph ("before") with one that also uses the declared subsystems, where both files are believed. What is believed is section 3.

`openGate` now loads both files from the resolved state directory. Files in one declared subsystem count as one subsystem, and a coupling between any two files couples the whole of both subsystems.

Which subsystem a file is in is read from the file's own row in `repo_map.json`. The lists of subsystems and auxiliary areas are not used for it, because DevMap writes at most 64 entries of each (this repository has 253 and 618). A new file belongs to the longest area, listed or not, that contains it. So an area nested in another (`rust/fuzz` in `rust`) stays separate from it, and so do two packages that the lists left out. A manifest without a row for every file of the code graph is not applied. `TestOpenGateKeepsNestedAndUnlistedAreasApart` checks this.

Example, from `TestOpenGateAppliesTheManifestARealBuildWrites`: three npm packages, and `packages/web/src/page.ts` imports `packages/svc/src/auth/login.ts`.

| Task plans | Agent writes | Before | After |
|---|---|---|---|
| `packages/svc/src/auth/login.ts` | `packages/svc/src/billing/charge.ts` | refused, `scope.unplanned` | **allowed**, same subsystem |
| `packages/web/src/page.ts` | `packages/svc/src/billing/charge.ts` | refused, `scope.unplanned` | **allowed**, neighbouring subsystem |
| `packages/web/src/page.ts` | `packages/svc/src/auth/login.ts` | allowed | allowed |
| `packages/web/src/page.ts` | `packages/iso/src/alone.ts` | refused | refused |

**In this repository the effect is large.** `backend/go_orchestrator` is one declared subsystem. A task that plans only `backend/go_orchestrator/console/console.go` was refused a write to `backend/go_orchestrator/policy/file.go`, the gate's own rules, and is now allowed it. Measured on a clean `devmap build --manifest` of `da38ade32`, with DevMap 0.2.5, over every ordered pair of indexed files (one planned, one written, files at the repository root left out):

| | Before | After |
|---|---|---|
| Areas the gate knows | 434 | 251 |
| Pairs the rung allows | 5.2 % | 21.4 % |
| Pairs that went from allowed to refused | | 0 |

What does not change: secret paths, protected paths, paths outside the repository, `forbidden_changes`, read-only planned files, and the rule that a root-level planned file lends nothing. Those are judged before this rung. Verification still judges the planned files only, so a write allowed here can still be reported there as unplanned. An operator who does not want the rung at all can turn off its flag (`flags.PolicyNeighborScope`), as before.

## 3. A file that cannot be trusted never widens

The two files are judged separately, and by different questions:

| | Used when | Otherwise |
|---|---|---|
| code graph | this checkout's own store wrote it, and it is unchanged since. **It may be out of date** | the gate has **no map**: decisions record `repo_map.unavailable` and only the planned file's own directory is lent |
| repo map | the code graph is used, and both files are DevMap's current account of the tree | **graph only**: the gate answers as the code graph alone would, exactly as if the file did not exist |

Either is said on stderr when the gate opens. A manifest is applied whole or not at all.

Age does not disqualify the code graph, because that would cost it in ordinary work: an edit, a commit, a `devmap build` without `--manifest` and a refresh of `repo_map.json` alone all leave it behind. Its couplings were real in the tree it was made from.

| State of `repo_map.json` | Result |
|---|---|
| Missing | graph only, reported |
| Not JSON, wrong types, or written by another tool | graph only, reported |
| Larger than 256 MiB | graph only, reported, not read |
| A symbolic link, directory, FIFO or device | graph only, reported; a link is not followed |
| It has a second hard link anywhere | graph only, reported |
| The record beside the store has a second hard link anywhere, or is missing | **no map**, reported: nothing else says who wrote the code graph |
| Its generation, file list or content digest differs from the code graph's, in either direction, or either file has none | graph only, reported |
| Files were pending, the inventory was capped, or a file has no row | graph only, reported |
| The tree has changed since the build: an edit, a new or deleted file, or a commit that changes files. Exporting the files again without a build does not help | graph only, reported |
| Not the file this repository's own store last wrote | graph only, reported |
| The `devmap` speaks a store schema older than 48 | graph only, reported. No such `devmap` says where an index was made, so in practice the row on that below applies |
| Built for another worktree or directory (`DEVMAP_HOME` or a link names its state) | **no map**, reported |
| The code graph is not the file this repository's own store last wrote, or it is a link or has a second name | **no map**, reported |
| `devmap` is not installed, fails, or has not answered after 5 seconds | **no map**, reported |
| The `devmap` does not say where the index was made, or the store does not (one made before DevMap recorded it) | **no map**, reported |
| The index was imported: unpacked from an archive, pulled from a relay, seeded from another checkout than the main one, or made for another directory | **no map**, reported |
| The index began as a copy of the main checkout's own, and the judged agent could write that store | **no map**, reported |
| The index began as a copy of the main checkout's own, as in a worktree that DevMap's session hook seeds | **applied** |
| The judged agent could write the `devmap` that would be asked: it is in the repository, or in a temp directory | **no map**, reported; it is not run |
| The judged agent could write the code graph, the store or its record, because the state directory is not a protected path | **no map**, reported |
| The producer marked its analysis partial (`graph_degraded`) | **applied**, reported. The code graph of the same build is partial in the same way and is already used |
| Present, but `code_graph.json` is not | **no map**: the decision records `repo_map.unavailable`, only the planned file's own directory is lent, and the missing file is named. Subsystems without couplings are not a map |

The rows that say "no map" for a reason other than a missing code graph hold for the write gate, which judges an agent. The other readers in section 5 use the code graph whoever wrote it.

`openGate` prints every line of `Map.Degraded()`, which it used to drop, so problems in the code graph are now shown too.

**How "current" is decided.** Nothing inside the two files can prove it. `devmap manifest` accepts any store (`--db`) and any digest (`--content-fingerprint` and others), and stamps the commit that is checked out at that moment even when the store is older. So the loader asks two things from outside them. `devmap status` on this repository's store must say that the index matches the working tree, which it reads to answer, and that the files it wrote are unchanged. And the record DevMap keeps beside that store (`devmap.sqlite.artifacts.json`) must name this repository, by an absolute path, and these two files.

**How "this checkout's own" is decided for the code graph.** From the same answer and the same record, without the questions about age. `devmap status` reports for each file whether it is still exactly as the store wrote it (`artifacts.outputs.code_graph`), separately from whether it is current, and a refresh of `repo_map.json` alone keeps the code graph's entry. The record must name this repository and the file that was read, with the same size and time, and the index must have been made here, as described next. A full build that replaces an imported store also removes the record, so a graph the import left behind is not taken for the new store's (`TestAFullBuildDoesNotVouchForTheGraphAnImportLeft`).

**How "made here" is decided.** Both answers above compare the files with hashes that the store holds, so whoever made the store chose the answer. The store therefore also records where its index was made, in a table `index_origin` that `devmap status --json` reports as `index_origin`, and the loader reads that:

| `kind` | Written when | Believed |
|---|---|---|
| `built` | DevMap creates the store file, empty, and first binds it to a checkout | yes |
| `seeded` | the index is copied from the main checkout of this worktree, whose own store says `built`. `donor` names that store | yes, unless the judged agent could write the donor |
| `imported` | the index is copied from anywhere else. Also reported when the record names another directory than the one the store is bound to, as after moving or copying a repository | no |
| `unrecorded` | never written: the store has no record | no |

The record is about the file and not about its last build, so no build changes it in place. Every copy goes through one function, `seed::rebind_staged`, which throws away the record that came with the index before it writes its own. What an archive says about itself is not read.

`devmap build --full` is the way back. On a store that is not `built` it writes a new file from the working tree and puts that in the old one's place. Writing into the old file was not enough: a write keeps a stored row when the digest beside it is the one it was about to store, so rows with a forged body and an honest digest stayed (`a_full_build_keeps_nothing_of_an_imported_index` failed on the code before this change). It also removes the directories of resolved edges beside the old store (`resolution-reuse-*`, `resolution-delta-*`, `lsp-reuse-*`), which an archive or a seed brings along and a later build reads (`a_full_build_keeps_no_reuse_cache_of_an_imported_index`). `devmap build --full --seed-from` copies the main checkout's index first and rebuilds in that copy, so its record stays `seeded` or `imported`.

The table is optional and additive. It moves neither the store schema (48) nor the reader floor (48), so this change by itself asks nothing of a reader or a pin.

**The program that runs.** The command is `devmap status --json --summary --no-daemon --db <state>/codeintel/devmap.sqlite`, in the repository, with the host's environment. `devmap` is the one `DEVMAP_BIN` names, else the first on `PATH`, else `~/.local/bin/devmap`. One found on `PATH` or in `~/.local/bin` is refused when it is in the repository or another checkout of it. It is the same search the host uses for `dev map`. The command changes neither the store, the two files nor the record, but SQLite leaves `devmap.sqlite-shm` and an empty `devmap.sqlite-wal` beside the store if they were not there.

**Which `devmap` is new enough.** Couplings also come from files that no index hashes, such as an ignored `tsconfig.json` that a tracked one extends. The devmap installed here on 2026-12-27 (0.2.5, build `f80fd7802805`, schema 45) still called the index current after such a file was deleted. A devmap that speaks store schema 48 notices. The schema stands in for the build, because the status names no build that can be put in order: `main` reached schema 48 with the merge `3401f3eef`, which already compares these files, and so does every merge since. Three commits of the branches it merged (`c219c5fe4`, `ba2c5c744`, `e36c4210a`) have schema 48 and do not, so a devmap built from one of those would be believed. `TestOpenGateNoticesThatAnIgnoredFileTheCouplingsCameFromIsGone` checks the devmap of this source tree.

**This has a cost.**

- **Until a devmap that reports `index_origin` is installed, the gate has no map.** The one installed here on 2026-12-27 does not report it. The code graph that was used until now is then not used either, and each task can write only its planned files and their own directories. On this repository that is 1.4 % of the ordered pairs of section 2, where the code graph alone allows 5.2 % (3,760 files, measured on `854369498`).
- **Every store made before this change has no record**, so each checkout needs `devmap build --full --manifest` once before the gate uses its map. The gate says so when it opens. A worktree is seeded with `seeded` only from a main checkout that has done this.
- Later, the map is lost in the same way whenever `devmap` is missing or does not answer in time. The gate asks again when it next opens.
- That build starts a new store: generations count from 1 again and `devmap history` starts over. The build says so. Paths queued while it runs are carried over. On Windows a file that another process has open cannot be replaced, so there the build stops before it starts and asks to stop the devmap daemon and the programs that run a devmap MCP server for the checkout. On a store that is `built`, `--full` does what it did before.
- Opening the gate runs `devmap status` once whenever there is a code graph. It took 0.8 seconds on this repository, and 1.1 to 1.9 seconds in eight runs on a host with a load of 56. The MCP host opens the gate before it answers `initialize`, so a devmap that never answers delays the host by 5 seconds. What starts the host allows 30.
- `CurrentGate` opens a new gate when `config.yaml` changes, and other policy checks on that server wait for it, up to the same 5 seconds. They are not answered from the old gate, because the new `config.yaml` may be stricter.
- The PR gate and the lease areas call `LoadForRoot`, which takes no deadline from them. They can overrun their own by up to 5 seconds when devmap does not answer. For `devcouncil_checkout_task` that wait comes after the lease is taken.
- A DevMap refresh (the daemon, a hook, `devmap manifest --repo-map-only`) rewrites `repo_map.json` and leaves the code graph as it was. The two then disagree, and the declared subsystems are not applied until `devmap build --manifest` writes both. On 2026-12-27 that was the state of all four sibling checkouts that had both files.
- A gate that opens over uncommitted work done since the last build does not apply them either. A commit that changes no file does not matter, because the check is of the files and not of the commit's name.

**What is not checked again:** the gate keeps the map it opened with until `config.yaml` changes or the host restarts. Files edited in that time, by the judged agent too, do not change it. The code graph is used in that way too.

**The same write can get two answers.** `devcouncil tool call devcouncil_policy_check_write`, the fallback for when MCP does not work, opens a new gate for each call. After the agent's first edit the tree is newer than the build, so this path applies no declared subsystem until the next `devmap build --manifest`, while a running MCP host still does. It goes on using the code graph. A change of `config.yaml` has the same effect on the MCP host. The difference is always that the new gate is the narrower one.

## 4. Who can write the two files

- DevMap itself, run by the user, a hook or its daemon.
- Any process with the user's file permissions. The files are not signed and the digests in them are not secrets: they show that two files belong together, not who wrote them.
- A repository that commits its state directory. Its files are then the repository author's. The record and the store name the directory they were made in, so the files are used in another checkout only if the author guessed its path.

**Can the agent this gate judges edit them to widen its own access?**

- **By writing a file through the gate, no.** `.devmap` and `.devcouncil` are protected paths. The refusal is a hard rule that runs before the task is read, so no plan, posture or operation reaches it, including through `..`, a different letter case or a hard link inside the repository. Shell redirections, `cp`, `ln -sf` and `rm` onto the file are refused as well. `TestAnAgentCannotEditTheFilesThatDecideItsScope` checks this, and it held before this change too: no rule in `policy/file.go` had to change. It depends on `policy.hard_rules.enabled`. An operator who turns that off (a repository's own `config.yaml` cannot) turns off this protection with the others.
- **Through a second name in the temp directory, it could have.** The gate allows temp writes without looking for other names of the file. `ln .devmap/repo_map.json /tmp/m.json` is refused without a lease, but a task that allows `ln *` or `cp *` would have opened it. A manifest or a code graph with more than one name is not used, and neither is one whose record (`devmap.sqlite.artifacts.json`) has more than one.
- **By having DevMap write the files, it could have.** `dev map *` needs no lease and the gate does not check which store it is given. An agent can copy the tree to the temp directory, add an import to the copy, run `dev map build` on it with a store of its own, and run `dev map manifest . --db <that store>`. Both files in `.devmap` are then the forged ones, and every stamp in them agrees. Until this change the forged code graph was used, and opened the directory its false import names. Now neither file is, because this repository's own store did not write them. They also are not when the agent runs a second export to make the real store's record name two other files. `TestAMapExportedFromAnotherStoreOpensNothing` runs both. Such an export leaves the gate without a map until someone runs `devmap build --manifest`.
- **By having DevMap replace the store, it could have.** `devmap cache unpack` puts the index from an archive in the place of this repository's own and rebinds it to this repository, and `cache pull` and a daemon with relay settings do the same from a relay. (On Windows such a daemon's own pull fails, because it has the store open; it logs that and keeps the store it has.) `devmap seed` copies the index of another registered checkout, which may stand in the temp directory, where the gate lets an agent write. An agent could index a tree of its own, set the hashes in that index to the honest ones, import it here and export. Every other check passed, and the directory its false import names was opened, with the declared subsystem around it. Such an index is now recorded as `imported`, and neither file exported from it is used, whichever command, daemon or program ran DevMap to import it. `TestAnUnpackedIndexOpensNothing` and `TestAnIndexSeededFromAnotherCheckoutOpensNothing` make the forgery through `dev map`, and both then set the record to `built` by hand to show that it is the record that stops it. `rust/devmap-cli/tests/a_store_says_where_its_index_was_made.rs` checks each route into a store.
- **By seeding from the main checkout, no.** `devmap build --seed-from`, which the session hook runs and an agent can run too, takes the main checkout's store only. The copy is believed because the original is that checkout's own and the main checkout's gate would believe it. When the agent could write that store, for example because the main checkout stands in the temp directory, it is not (`TestAWorktreeSeededFromAStoreTheAgentCouldWriteOpensNothing`). Ordinary worktrees keep their declared subsystems (`TestAWorktreeSeededFromItsMainCheckoutKeepsItsSubsystems`).
- **When the state directory is somewhere unprotected, it could have.** `DEVMAP_HOME` may name a directory in the repository or in the temp directory, and `.devmap` or a directory in it may be a symbolic link to one. The gate now asks its own rules whether a task could be allowed to write the code graph, the manifest, the store or the store's record, and does not use what it could (`agentMayWrite`). `TestOpenGateIgnoresAMapTheAgentCouldEdit` covers the directory and the links in the repository. The temp directory was checked by hand only, because test repositories are themselves in it.
- **Outside the gate, yes.** A program the agent is allowed to run can write any file the user can. This gate has never contained that.

**Why the flags of `dev map` are not refused.** Refusing `--db`, `--output` and `--graph-output` on the lines that need no lease would close the export and not the import: `dev map cache unpack` and then a plain `dev map manifest .` use none of them. It would also have to follow every flag DevMap adds.

**`dev map` no longer refuses the commands that import.** A version of this change that was never released refused `cache pull`, `cache unpack`, `seed` and `build --seed-from` by name. That list had to follow every command DevMap adds, and the agent's `PATH` decided which `dev` ran. The record covers what it covered, so these commands work through `dev map` again. Two rules stay, because they protect other checkouts and not this gate: `dev map cache push` is refused, since an agent without a task should not decide what everyone on a relay reads (`TestDevMapThroughThisHostPublishesNoIndex`), and `dev map` hands the relay token to `cache` alone, since DevMap's daemon pushes by itself when it has one (`TestDevMapThroughThisHostHandsNoDaemonTheRelayToken`).

**An export that lands while this store exports is not recorded as this store's own.** This one is closed in DevMap, and only for a DevMap that has the fix. `write_consumer_artifacts` (`rust/devmap-query/src/artifacts.rs`) writes `repo_map.json`, the code graph and the compact graph, and then the record of them. It used to look at each file again by name for that. `devmap manifest` takes no lock, so an export from another store that landed in between was recorded as this store's own, `devmap status` called it intact, and the checks above believed it. An agent without a lease can run both exports. Now each file is recorded as the handle that wrote it, or that found it unchanged, saw it. A foreign file at the name does not match that, and the next export replaces it. Two exports of this store at the same time can also leave a record that does not match: the gate then has no map until the next export. With this store's export paused right after it wrote the file, in 8 rounds each:

| Foreign file recorded as this store's own | before | now |
|---|---|---|
| `repo_map.json` | 8 of 8 | 0 of 8 |
| `code_graph.json`, with `--compact-graph-output` | 8 of 8 | 0 of 8 |

Without the pause, the gap for `repo_map.json` was about 3 seconds on 1,923 files and was hit in 2 of 2 tries; for the code graph it was at most 27 milliseconds. `an_export_landing_before_the_record_is_not_recorded_as_ours` failed on the code before the change. No version number tells the two apart: a DevMap of schema 48 from before the change still has the gap. The measurements and tests ran on macOS; Linux takes the same path and was type-checked only. On Windows, where a file has no change time, the record holds a hash of the bytes that were written instead; that path, too, was type-checked only.

**Not closed here:**

- An agent with no lease can still replace this checkout's index by importing one, or its code graph by an export. That takes the map from its own gate, and from every other agent's in this checkout, and an import makes DevMap's answers here wrong until someone runs `devmap build --full --manifest`.
- The record is as good as the `devmap` that wrote it. One from before the export fix above still records a foreign file as its own. One of schema 48 from before this change copies an index with whatever record it holds, so an archive forged to say `built` for this repository's path would be believed. The gate refuses to start another devmap for an agent without a lease (`DEVMAP_BIN=…`, `PATH=…` and `env` in front of `dev map` are denied), so this needs an old one to be the installed one (`TestAnAgentWithoutATaskDoesNotChooseTheDevmap`).
- DevMap names file contents by a 64-bit FNV-1a hash, which is not made to resist someone who looks for two contents with the same one. An agent that finds such a pair could show the index one and the tree the other. This is so for a store built here too.
- Subsystems and couplings are derived from the repository's contents, package manifests and imports among them. An agent that changes those within its scope and runs `dev map build --manifest`, which it may, decides what the next gate reads. A real import it adds to its own planned file now opens the whole subsystem that import names, where it used to open one directory. The change has to stay in the tree for that: taking it out again makes the map stale. The one directory stays open until the next `devmap build --manifest`, because a stale code graph is still used.
- The check trusts the `devmap` that `DEVMAP_BIN` or `PATH` names, as the rest of the host does, unless it is where the gate's own rules would let the agent write. A developer of DevMap whose `DEVMAP_BIN` is a build in the repository gets no map.
- A task that allows `devmap *`, or any program that can write a file, can replace the store. That is the last case in the list above.

## 5. Other readers of these files

| Reader | Effect |
|---|---|
| `Registry.SubsystemAreas` (lease areas) and the PR gate pipeline, through `repomap.LoadForRoot` | now see the declared subsystems and layers; the PR gate report uses them for labels, not for its verdict. Each load over a matching pair now runs `devmap status`, with the `devmap` from `DEVMAP_BIN` or `PATH` even when the PR gate was given `--devmap`; without one they get the single-directory areas. They do not ask whether the agent could write that `devmap`, so one in the repository or a temp directory is run and believed here, and so is an index seeded from a store there; the write gate alone refuses both. They also use the code graph whoever wrote it, for these labels: a forged one can still give `devcouncil_checkout_task` and the PR gate report wrong area names. The lease areas come from the gate's own map when it has one. The PR gate judges a commit in a snapshot whose store it unpacks, copies or moves there, so its index counts as imported and its labels are single directories |
| `verify.HasDevMapIndex`, through `repomap.RepoMapPath` | now finds a real `repo_map.json` and no longer accepts one at `graph/repo_map.json` |
| Manvi, through `repomap.Load` and `LoadIfPresent` | **no wider.** Both now read only the graph they are given. Neither applies the declared subsystems, so at its next pin bump Manvi's gate stays narrower than this one until it calls `LoadForRoot` or `LoadForRootContext`, which run `devmap status`. Its cache is keyed on the graph file alone and would have to cover the manifest and the tree too |

Manvi also accepts a code graph at `<state>/code_graph.json`. There the old same-directory lookup did find the real `repo_map.json`, so for that layout the change narrows Manvi's gate.
