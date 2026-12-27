# Security Impact: the write gate reads DevMap's declared subsystems

Issue #16, part 2. This change **widens** which unplanned writes the DevCouncil write gate allows, and to decide whether it may, opening the gate now **runs a program**: `devmap status`, described in section 3. Before, opening the gate only read files.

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

## 2. What changes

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

## 3. A manifest that cannot be trusted never widens

A manifest is applied whole or not at all. When it is not applied, the gate answers as the code graph alone would, exactly as if the file did not exist, and says so on stderr when it opens.

| State of `repo_map.json` | Result |
|---|---|
| Missing | graph only, reported |
| Not JSON, wrong types, or written by another tool | graph only, reported |
| Larger than 256 MiB | graph only, reported, not read |
| A symbolic link, directory, FIFO or device | graph only, reported; a link is not followed |
| It or the record beside the store has a second hard link anywhere | graph only, reported |
| Its generation, file list or content digest differs from the code graph's, in either direction, or either file has none | graph only, reported |
| Files were pending, the inventory was capped, or a file has no row | graph only, reported |
| The tree has changed since the build: an edit, a new or deleted file, or a commit that changes files. Exporting the files again without a build does not help | graph only, reported |
| Built for another worktree or directory (`DEVMAP_HOME` or a link names its state) | graph only, reported |
| Not the file this repository's own store last wrote | graph only, reported |
| `devmap` is not installed, fails, or has not answered after 5 seconds | graph only, reported |
| The `devmap` speaks a store schema older than 48 | graph only, reported |
| The `devmap` does not say where the index was made, or the store does not (one made before DevMap recorded it) | graph only, reported |
| The index was imported: unpacked from an archive, pulled from a relay, seeded from another checkout than the main one, or made for another directory | graph only, reported |
| The index began as a copy of the main checkout's own, and the judged agent could write that store | graph only, reported. This row too holds for the write gate alone |
| The index began as a copy of the main checkout's own, as in a worktree that DevMap's session hook seeds | **applied** |
| The judged agent could write the `devmap` that would be asked: it is in the repository, or in a temp directory | graph only, reported; it is not run. This row holds when the gate opens. The other readers in section 5 do not ask it |
| The producer marked its analysis partial (`graph_degraded`) | **applied**, reported. The code graph of the same build is partial in the same way and is already used |
| Present, but `code_graph.json` is not | **no map**: the decision records `repo_map.unavailable`, only the planned file's own directory is lent, and the missing file is named. Subsystems without couplings are not a map |

`openGate` prints every line of `Map.Degraded()`, which it used to drop, so problems in the code graph are now shown too.

**How "current" is decided.** Nothing inside the two files can prove it. `devmap manifest` accepts any store (`--db`) and any digest (`--content-fingerprint` and others), and stamps the commit that is checked out at that moment even when the store is older. So the loader asks two things from outside them. `devmap status` on this repository's store must say that the index matches the working tree, which it reads to answer, and that the files it wrote are unchanged. And the record DevMap keeps beside that store (`devmap.sqlite.artifacts.json`) must name this repository, by an absolute path, and these two files.

**How "made here" is decided.** Both answers above compare the files with hashes that the store holds, so whoever made the store chose the answer. The store therefore also records where its index was made, in a table `index_origin` that `devmap status --json` reports as `index_origin`, and the loader reads that:

| `kind` | Written when | Believed |
|---|---|---|
| `built` | DevMap creates the store file, empty, and first binds it to a checkout | yes |
| `seeded` | the index is copied from the main checkout of this worktree, whose own store says `built`. `donor` names that store | yes, unless the judged agent could write the donor |
| `imported` | the index is copied from anywhere else. Also reported when the record names another directory than the one the store is bound to, as after moving or copying a repository | no |
| `unrecorded` | never written: the store has no record | no |

The record is about the file and not about its last build, so no build changes it in place. Every copy goes through one function, `seed::rebind_staged`, which throws away the record that came with the index before it writes its own. What an archive says about itself is not read.

`devmap build --full` is the way back. On a store that is not `built` it writes a new file from the working tree and puts that in the old one's place. Writing into the old file was not enough: a write keeps a stored row when the digest beside it is the one it was about to store, so rows with a forged body and an honest digest stayed (`a_full_build_keeps_nothing_of_an_imported_index` failed on the code before this change). It also removes the directories of resolved edges beside the old store (`resolution-reuse-*`, `resolution-delta-*`, `lsp-reuse-*`), which an archive or a seed brings along and a later build reads (`a_full_build_keeps_no_reuse_cache_of_an_imported_index`). `devmap build --full --seed-from` copies the main checkout's index first and rebuilds in that copy, so its record stays `seeded` or `imported`.

The table is optional and additive. The store schema stays 48 and its reader floor 30, so no reader and no pin has to change.

**The program that runs.** The command is `devmap status --json --summary --no-daemon --db <state>/codeintel/devmap.sqlite`, in the repository, with the host's environment. `devmap` is the one `DEVMAP_BIN` names, else the first on `PATH`, else `~/.local/bin/devmap`. One found on `PATH` or in `~/.local/bin` is refused when it is in the repository or another checkout of it. It is the same search the host uses for `dev map`. The command changes neither the store, the two files nor the record, but SQLite leaves `devmap.sqlite-shm` and an empty `devmap.sqlite-wal` beside the store if they were not there.

**Which `devmap` is new enough.** Couplings also come from files that no index hashes, such as an ignored `tsconfig.json` that a tracked one extends. The devmap installed here on 2026-12-27 (0.2.5, build `f80fd7802805`, schema 45) still called the index current after such a file was deleted. A devmap that speaks store schema 48 notices. The schema stands in for the build, because the status names no build that can be put in order: `main` reached schema 48 with the merge `3401f3eef`, which already compares these files, and so does every merge since. Three commits of the branches it merged (`c219c5fe4`, `ba2c5c744`, `e36c4210a`) have schema 48 and do not, so a devmap built from one of those would be believed. `TestOpenGateNoticesThatAnIgnoredFileTheCouplingsCameFromIsGone` checks the devmap of this source tree.

**This has a cost.**

- Until a devmap of schema 48 or later is installed, no declared subsystem is applied and this change has no effect.
- **Every store made before this change has no record**, so each checkout needs `devmap build --full --manifest` once before its declared subsystems are applied. The gate says so when it opens. A worktree is seeded with `seeded` only from a main checkout that has done this. No declared subsystem that is applied today is lost, because the devmap installed today is already refused for its schema.
- That build starts a new store: generations count from 1 again and `devmap history` starts over. The build says so. Paths queued while it runs are carried over. On a store that is `built`, `--full` does what it did before.
- Opening the gate runs `devmap status` once when both files are present and agree. It took 0.8 seconds on this repository. The MCP host opens the gate before it answers `initialize`, so a devmap that never answers delays the host by 5 seconds. What starts the host allows 30.
- `CurrentGate` opens a new gate when `config.yaml` changes, and other policy checks on that server wait for it, up to the same 5 seconds. They are not answered from the old gate, because the new `config.yaml` may be stricter.
- The PR gate and the lease areas call `LoadForRoot`, which takes no deadline from them. They can overrun their own by up to 5 seconds when devmap does not answer. For `devcouncil_checkout_task` that wait comes after the lease is taken.
- A DevMap refresh (the daemon, a hook, `devmap manifest --repo-map-only`) rewrites `repo_map.json` and leaves the code graph as it was. The two then disagree, and the declared subsystems are not applied until `devmap build --manifest` writes both. On 2026-12-27 that was the state of all four sibling checkouts that had both files.
- A gate that opens over uncommitted work done since the last build does not apply them either. A commit that changes no file does not matter, because the check is of the files and not of the commit's name.

**What is not checked again:** the gate keeps the map it opened with until `config.yaml` changes or the host restarts. Files edited in that time, by the judged agent too, do not change it. The code graph has always been used in that way.

**The same write can get two answers.** `devcouncil tool call devcouncil_policy_check_write`, the fallback for when MCP does not work, opens a new gate for each call. After the agent's first edit the tree is newer than the build, so this path applies no declared subsystem until the next `devmap build --manifest`, while a running MCP host still does. A change of `config.yaml` has the same effect on the MCP host. The difference is always that the new gate is the narrower one.

## 4. Who can write `repo_map.json`

- DevMap itself, run by the user, a hook or its daemon.
- Any process with the user's file permissions. The file is not signed and the digests in it are not secrets: they show that two files belong together, not who wrote them.
- A repository that commits its state directory. Its `repo_map.json` is then the repository author's.

**Can the agent this gate judges edit it to widen its own access?**

- **By writing the file through the gate, no.** `.devmap` and `.devcouncil` are protected paths. The refusal is a hard rule that runs before the task is read, so no plan, posture or operation reaches it, including through `..`, a different letter case or a hard link inside the repository. Shell redirections, `cp`, `ln -sf` and `rm` onto the file are refused as well. `TestAnAgentCannotEditTheFilesThatDecideItsScope` checks this, and it held before this change too: no rule in `policy/file.go` had to change. It depends on `policy.hard_rules.enabled`. An operator who turns that off (a repository's own `config.yaml` cannot) turns off this protection with the others.
- **Through a second name in the temp directory, it could have.** The gate allows temp writes without looking for other names of the file. `ln .devmap/repo_map.json /tmp/m.json` is refused without a lease, but a task that allows `ln *` or `cp *` would have opened it. A manifest with more than one name is not applied, and neither is one whose record (`devmap.sqlite.artifacts.json`) has more than one.
- **By having DevMap write the file, yes, but it gains no subsystem.** `dev map *` needs no lease and the gate does not check which store it is given. An agent can copy the tree to the temp directory, add an import to the copy, run `dev map build` on it with a store of its own, and run `dev map manifest . --db <that store>`. Both files in `.devmap` are then the forged ones, and every stamp in them agrees. The gate does not apply such a manifest, because this repository's own store did not write it. It also does not when the agent runs a second export to make the real store's record name two other files. `TestAMapExportedFromAnotherStoreDeclaresNothing` runs both. **The forged code graph is still used.** It opens the directory its false import names, as it did before this change. Closing that means either refusing `--db`, `--output` and `--graph-output` on the always-allowed `dev map *` commands (`policy/command.go`) or not using a code graph the store did not write.
- **By having DevMap replace the store, it could have.** `devmap cache unpack` puts the index from an archive in the place of this repository's own and rebinds it to this repository, and `cache pull` and a daemon with relay settings do the same from a relay. `devmap seed` copies the index of another registered checkout, which may stand in the temp directory, where the gate lets an agent write. An agent could index a tree of its own, set the hashes in that index to the honest ones, import it here and export. Every other check passed, and the declared subsystem its false import names was opened. Such an index is now recorded as `imported` and lends no declared subsystem, whichever command, daemon or program ran DevMap to import it. `TestAnUnpackedIndexDeclaresNothing` and `TestAnIndexSeededFromAnotherCheckoutDeclaresNothing` make the forgery through `dev map`, and both then set the record to `built` by hand to show that it is the record that stops it. `rust/devmap-cli/tests/a_store_says_where_its_index_was_made.rs` checks each route into a store. **The forged code graph is still used**, as in the case above.
- **By seeding from the main checkout, no.** `devmap build --seed-from`, which the session hook runs and an agent can run too, takes the main checkout's store only. The copy is believed because the original is that checkout's own and the main checkout's gate would believe it. When the agent could write that store, for example because the main checkout stands in the temp directory, it is not (`TestAWorktreeSeededFromAStoreTheAgentCouldWriteDeclaresNothing`). Ordinary worktrees keep their declared subsystems (`TestAWorktreeSeededFromItsMainCheckoutKeepsItsSubsystems`).
- **When the state directory is somewhere unprotected, it could have.** `DEVMAP_HOME` may name a directory in the repository or in the temp directory, and `.devmap` or a directory in it may be a symbolic link to one. The gate now asks its own rules whether a task could be allowed to write the manifest, the store or the store's record, and applies no manifest if it could (`agentMayWrite`). `TestOpenGateIgnoresAManifestTheAgentCouldEdit` covers the directory and the links in the repository. The temp directory was checked by hand only, because test repositories are themselves in it.
- **Outside the gate, yes.** A program the agent is allowed to run can write any file the user can. This gate has never contained that.

**`dev map` no longer refuses the commands that import.** A version of this change that was never released refused `cache pull`, `cache unpack`, `seed` and `build --seed-from` by name. That list had to follow every command DevMap adds, and the agent's `PATH` decided which `dev` ran. The record covers what it covered, so these commands work through `dev map` again. Two rules stay, because they protect other checkouts and not this gate: `dev map cache push` is refused, since an agent without a task should not decide what everyone on a relay reads (`TestDevMapThroughThisHostPublishesNoIndex`), and `dev map` hands the relay token to `cache` alone, since DevMap's daemon pushes by itself when it has one (`TestDevMapThroughThisHostHandsNoDaemonTheRelayToken`).

**Not closed here:**

- An agent with no lease can still replace this checkout's index by importing one. That narrows its own gate and makes DevMap's answers here wrong until someone runs `devmap build --full --manifest`.
- The record is as good as the `devmap` that wrote it. One of schema 48 from before this change copies an index with whatever record it holds, so an archive forged to say `built` for this repository's path would be believed. The gate refuses to start another devmap for an agent without a lease (`DEVMAP_BIN=…`, `PATH=…` and `env` in front of `dev map` are denied), so this needs an old one to be the installed one (`TestAnAgentWithoutATaskDoesNotChooseTheDevmap`).
- DevMap names file contents by a 64-bit FNV-1a hash, which is not made to resist someone who looks for two contents with the same one. An agent that finds such a pair could show the index one and the tree the other. This is so for a store built here too.
- With such a `DEVMAP_HOME`, `code_graph.json` is just as editable and is still used, as it was before this change. An agent that can edit it can add couplings.
- Subsystems and couplings are derived from the repository's contents, package manifests and imports among them. An agent that changes those within its scope and runs `dev map build --manifest`, which it may, decides what the next gate reads. A real import it adds to its own planned file now opens the whole subsystem that import names, where it used to open one directory. The change has to stay in the tree for that: taking it out again makes the map stale.
- The check trusts the `devmap` that `DEVMAP_BIN` or `PATH` names, as the rest of the host does, unless it is where the gate's own rules would let the agent write. A developer of DevMap whose `DEVMAP_BIN` is a build in the repository gets no declared subsystems.
- A task that allows `devmap *`, or any program that can write a file, can replace the store. That is the last case in the list above.

## 5. Other readers of these files

| Reader | Effect |
|---|---|
| `Registry.SubsystemAreas` (lease areas) and the PR gate pipeline, through `repomap.LoadForRoot` | now see the declared subsystems and layers; the PR gate report uses them for labels, not for its verdict. Each load over a matching pair now runs `devmap status`, with the `devmap` from `DEVMAP_BIN` or `PATH` even when the PR gate was given `--devmap`; without one they get the single-directory areas. They do not ask whether the agent could write that `devmap`, so one in the repository or a temp directory is run and believed here, and so is an index seeded from a store there; the write gate alone refuses both. The PR gate judges a commit in a snapshot whose store it unpacks, copies or moves there, so its index counts as imported and its labels are single directories |
| `verify.HasDevMapIndex`, through `repomap.RepoMapPath` | now finds a real `repo_map.json` and no longer accepts one at `graph/repo_map.json` |
| Manvi, through `repomap.Load` and `LoadIfPresent` | **no wider.** Both now read only the graph they are given. Neither applies the declared subsystems, so at its next pin bump Manvi's gate stays narrower than this one until it calls `LoadForRoot` or `LoadForRootContext`, which run `devmap status`. Its cache is keyed on the graph file alone and would have to cover the manifest and the tree too |

Manvi also accepts a code graph at `<state>/code_graph.json`. There the old same-directory lookup did find the real `repo_map.json`, so for that layout the change narrows Manvi's gate.
