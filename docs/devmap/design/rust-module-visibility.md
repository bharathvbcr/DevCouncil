# Rust module and visibility model for the DevMap resolver (design note, normative)

Status: design only. No code, no build. Base: local main `782b9f16`, store generation 4634.
Accepted by Fable rulings 106–107 (Wave 10, 2026-10-29) on ruling 75's terms: [U] rows and [U] sub-clauses are not binding rules, so a brief that relies on one carries its own rustc probe. The amendments, all applied in this copy:
- **106.** The draft's claim that `use x::*` binds at the bare-name rung was refuted by main. A glob of an indexed module binds at rung 2a with no visibility test. That is a pre-existing wrong-edge class outside K (ruling 18, part 2), named as gap G-GLOB. Changed: I2, R3.7, §4 row 2, §7 row R3.7, §10, §12 item 2.
- **107.**
  - Ruling 87 item 5 (crate roots from the declarer graph) is replaced by R1.7: target path first, and the declarer-graph fallback only outside every known source root.
  - Ruling 87's "parents come from `rust_mod_declarers`" becomes: parents come from a declarer map the resume builds on main (the lane's map is not on main), and a hop out of an inline module goes to the enclosing module (U3).
  - Two disagreeing parents give Visible (§6).
- **112.** Every probe verdict is the probe runner's `results.txt` line (50 probes, kept with the probes and not committed). It is reproduced in Appendix B.
- **Amendment, 2026-10-29 (card ft-f67dbd31, the `rust-type-paths` resume; step 1 of Fable's resume terms; ruled binding by Fable on 2026-10-29 with two amendments, see §13).** §13 adds four rules the parked lane needed and this note lacked: R-use-scope, R-cfg, R-inherent and R-inline (which refines U3). Their probes are committed, with the runner and its verbatim output, under `docs/devmap/design/probes/rust-type-paths/` (Appendix C). §13 is design only: no resolver code, no extractor code. §13 is binding as amended; §1–§12 are unchanged apart from the U3 and §9 pointers.

Required by Fable ruling 88 before the K resume (ruling 87, card ft-1b21e9b6). It also serves card ft-fff6fb52 (`crate::` from roots outside `src`), which shares this model.
Every Rust resolver brief cites this note by rule number (R1.1 and so on). A lane that departs from a rule names the rule and the ruling that waives it.

**Labels.**
- **[V]** means verified against rustc this session. The probe is named, and its source and verdict are in Appendix A.
- **[U]** means unverified, so the rule is not binding. A brief that relies on a [U] rule carries its own probe.
- Claims about DevMap code carry a second label:
  - [C]: read in source at the cited ref this session.
  - [R]: recorded by an earlier lane or attack and not re-run here.
  - [I]: inferred from code read this session, not run.

**Probe environment.**
- rustc 1.99.0 (b940084d7 2026-09-28) and cargo 1.99.0 (5f94df478 2026-08-27), edition 2021.
- Packages are checked with `cargo check --offline -j 1 --all-targets --keep-going`. Single files are checked with `rustc --edition 2021 --emit=metadata`.
- "compiles" means exit 0. A rejection is reported with its error code.
- Every verdict cited below is that probe's line in the runner's `results.txt`, one sequential run of all 50 probes, reproduced in Appendix B. Individual compiler logs are not cited.
- Probes A01–A20 are the K attacker's scratch crates (cited by name at `f34f66fb:rust/devmap-resolve/tests/attack_rust_visibility_k.rs`, e.g. "scratch crate v06"). They were copied unchanged and re-run here. The probes named P… are new.

---

## 0. Invariants

- **I1.** A wrong edge is worse than an abstention. An abstention is `Resolution::Unresolved { reason }` with a reason. It never falls through to a rung that binds by spelling.
- **I2. The premise is compiling code.** In code that compiles, every path and every `use` the author wrote names an item that is visible from where it is written. rustc checked it. Visibility therefore matters to the resolver in exactly two places:
  - **(a) A rung that picks a target by spelling.** This is the bare-name `UniqueGlobal` rung. Visibility filters which namesakes could be the target.
  - **(b) A rung that maps a written path to a file.** This is `rust_qualified_call`. There, a Hidden verdict proves that the resolver mapped the path to the wrong module or crate, so the answer is `Unresolved{reason}`.
  - Rungs that follow a **named** `use` or a `mod` binding (2a for a named import, 2b) need no visibility check, because the author named the item and rustc checked it.
  - **A glob is not a named import.** `use x::*` names no item. rustc imports through it only the items the importer can see (R3.7). Main's rung 2a instead binds *every* `file_symbols` entry of the glob's target (`index.rs:1071-1093`) [C]. That is wrong-edge class G-GLOB: pre-existing, outside K (ruling 106; ruling 18, part 2). Section 4 lists the rungs.
- **I3. The predicate has three values** (§6): Hidden only on proof, Visible, or Unknown. Unknown keeps main's answer byte for byte (ruling 87).
- **I4. A file is not a module.** A module is an *instance*: a file as loaded by one `mod` declaration (or as a crate root) inside one crate. One file can be several instances (R1.6, R2.1). Visibility is decided per instance pair. A file-level verdict is:
  - Visible if any caller instance can see any callee instance in a crate that compiles both;
  - Hidden only if every pair is proven hidden;
  - Unknown otherwise.

## 1. Crate-root identity

- **R1.1 [V: A04, A10, PXC, PBINS, P18, P13, A20, P16, P21, P14, P22].** A crate root is a file the build compiles as an entry point. In a Cargo package the roots are exactly the targets:
  - the library: `[lib] path`, else `src/lib.rs` (PXC);
  - binaries: `src/main.rs` (A04, A10), `src/bin/<n>.rs` and `src/bin/<n>/main.rs` (PBINS), and `[[bin]] path` (P18);
  - integration tests: `tests/<n>.rs` and `tests/<n>/main.rs` (PBINS, P13), and `[[test]] path` (A20);
  - examples: `examples/<n>/main.rs` (P16);
  - benches: `benches/<n>.rs` (P21);
  - the build script: `build.rs` (P14).

  Outside Cargo, a root is any file handed to rustc (P22).

  Not probed, and so [U]: `examples/<n>.rs`, `benches/<n>/main.rs`, `[[example]]`/`[[bench]] path`, and `package.build`. These are the same Cargo auto-discovery rules.
- **R1.2 [V: A10, PBINS].** A root need not declare any module. A10's `src/main.rs` is `fn main() {}`. PBINS's `src/bin/one.rs` and `tests/a.rs` declare nothing. Each is still a root.
- **R1.3 [V: PLIBMOD].** A root can also be declared. When `tests/t.rs` writes `#[path = "../src/lib.rs"] mod l;`, `src/lib.rs` is the library root *and* module `l` of the test crate. Membership by target wins, and the declaration adds a second instance.
- **R1.4 [V: PSTRAY].** A file that no `mod` declares and no target names is compiled into nothing. `src/stray.rs`, holding text that is not Rust, sits beside `src/lib.rs` and the package still checks clean.
- **R1.5 [V: PBINSN, PXCN].** Every target is its own crate:
  - `src/bin/two.rs` cannot write `crate::only_one()` for an item of `src/bin/one.rs` (E0425 "cannot find function `only_one` in the crate root");
  - `tests/b.rs` cannot reach `tests/a.rs`'s item (E0425);
  - library, binary, test and example are distinct crates (PXCN, §5).
- **R1.6 [V: P04T, PLIBMOD].** `crate` names the root of the crate that compiles *this instance*.
  - In P04T, a file reached from two roots is two modules with distinct items: E0308 "expected `p04t::util::S`, found `util::S`".
  - In PLIBMOD, `crate::inner()` written in `src/lib.rs` compiles as the library and fails when the test crate compiles the same file (E0425: there `crate` is `tests/t.rs`).
- **R1.7 Resolver rule.** Clause (a) and the facts behind (b) are [V] by R1.1–R1.4. Clause (b) as a heuristic is [U] (resolver policy).
  - **(a)** f is a root if it sits at a target path the index knows: a conventional path under a package directory, or a manifest `lib_path`/`bin_paths`. This holds even when some `mod` declares f (R1.3).
  - **(b) Fallback,** for target lists the index cannot see (a custom `[[test]]`/`[[example]]`/`[[bench]]` path, a script): f is a root if it lies **outside every source root the index knows**, no indexed file declares it, and it declares at least one module, by `mod` or `#[path]`.
    - The source-root guard matters. Without it, a dead `src/foo/mod.rs` that nothing declares but that declares children would become a root, which contradicts R1.4 and U7. It would also hide the library's `pub(crate)` items from that file where main binds them. The lane's `rust_target_key` has the same guard (lane `:338-340`).
    - `it/main.rs` and `scripts/gen/main.rs` qualify.
  - An undeclared file that meets neither clause is **unowned**.

  The card and ruling 87 define a root as clause (b) alone. R1.2 shows (b) is not necessary, and R1.3 shows "no `mod` declares it" is not necessary either (§12).
- **R1.8 [V: P04T, PLIBMOD, P13]. Crate set.** A file's crate set is the set of roots whose declarer walk (§2) reaches it, plus the file's own key if it is a root. A root that another root declares (R1.3) has both keys. `crate::` written in a file is evaluated once per member of its crate set (R1.6).

| Root kind | Example path | `crate::` in a file of this crate means | Probe |
|---|---|---|---|
| library | `src/lib.rs`, `[lib] path = "core/lib.rs"` | that file | A10, PXC |
| default binary | `src/main.rs` | `src/main.rs`, a separate crate from the library | A04, A10 |
| `src/bin` file / dir | `src/bin/one.rs`, `src/bin/dir/main.rs` | that file | PBINS, A08 |
| custom binary | `[[bin]] path = "src/cli/main.rs"` | that file, even under the library's `src/` | P18 |
| integration test | `tests/a.rs`, `tests/d/main.rs` | that file; `tests/common/mod.rs` is a module of every test that declares it | PBINS, P13 |
| custom test | `[[test]] path = "it/main.rs"` | that file (not in `RustCrateManifest`, so R1.7(b)) | A20, P20Q |
| example / bench | `examples/x/main.rs`, `benches/b.rs` | that file | P16, P21 |
| build script | `build.rs` | `build.rs`; `mod helper;` there is `<pkg>/helper.rs` | P14 |
| script (no manifest) | `scripts/gen/main.rs` | that file | P22 |

## 2. Module parent

- **R2.1 [V: A04, P05, P04P, P04PN].** A file module's parent is the module whose `mod` item loaded it. Each declaration is its own instance with its own parent:
  - `util.rs` declared by both `lib.rs` and `main.rs` (A04, P05);
  - or declared within one crate by `lib.rs` and, through `#[path]`, by `a/mod.rs` (P04P).

  `pub(super)` is decided per instance. In P04P the root's own copy is visible to the root. In P04PN the copy loaded under `a` is hidden from the root: `a::s::helper()` gives E0603.
- **R2.2 [V: A07, A07G].** With `#[path = "impls/x_impl.rs"] mod x;` in `lib.rs`, `lib.rs` is the parent of `x_impl.rs`. The directory `impls/` plays no part.
- **R2.3 [V: A01, A09, P12].** `a/mod.rs` and the leaf `a.rs` are the same module shape. Both keep their children in `a/`.
- **R2.4 [V: PPATH, A01].** Where a declaration points:
  - plain `mod x;` in a root or a `mod.rs` points to `<dir>/x.rs` or `<dir>/x/mod.rs`;
  - plain `mod x;` in the leaf `a.rs` points into `<dir>/a/` (A01's `a2.rs` declares `a2/child.rs`);
  - `#[path = "p"]` on a non-inline `mod` is relative to the **declaring file's directory** for leaf files too: in `src/a.rs`, `#[path = "x.rs"]` loaded `src/x.rs`, not `src/a/x.rs`;
  - inside an inline `mod inl { … }`, both plain `mod z;` and `#[path = "y.rs"]` are relative to the directory **plus the inline segments**: `src/a/inl/z.rs` and `src/a/inl/y.rs` from leaf `src/a.rs`, and `src/b/inl/y.rs` from `src/b/mod.rs`.
- **R2.5 [V: PINL, PINLN].** Inline modules are modules. In `f.rs`, an item of `mod inner { … }` has the parent `f::inner`. Its `pub(super)` reaches `f` and `f`'s subtree, not `f`'s parent: the crate root calling `crate::f::inner::x()` gives E0603.
- **R2.6 [V: PIP-rootsuper].** A crate root has no parent. `pub(super)` written in a root is E0433 ("too many leading `super` keywords"). So compiling code never asks for the parent of a root instance. A file that is both a root and a module (R1.3) has parents only in its module instances.
- **R2.7 [V: A07G, P04P, P04PN, PINL; derived from R2.1–R2.6]. Resolver rule.** `parents(f)` is the set of indexed files whose `mod` or `#[path]` declaration resolves *exactly* to f. Per ruling 107, the resume builds this declarer map on main; the lane's `rust_mod_declarers` is not on main. For crate C, f's instance in C has as parents those declarers whose own instance is in C. A directory convention is never a parent source; that is the k07g failure. A hop out of an inline module goes to the enclosing module, not to a declarer.

## 3. Visibility kinds

Notation: T(m) is module instance m together with all its descendants, through file and inline modules alike.

- **R3.1 [V: P01, A01, P01N, PIP-inself]. Private, `pub(self)` and `pub(in self)` are visible in T(m).**
  - That includes a child (`super::helper()`), a grandchild (`crate::a::helper()`, `super::super::helper()`) and a child's `use super::*;` glob (P01, A01 for both `a/mod.rs` and the leaf `a2.rs`). `pub(in self)` compiles (PIP-inself, A01 `a3`).
  - A sibling module gets E0603 for both the `pub(self)` item and the private item (P01N).
  - Private and `pub(self)` behave identically in every probe.
- **R3.2 [V: A04, A07, A07G, A08, A09, P09N, P04P, P04PN, A06, P13, PINL, PINLN]. `pub(super)` is visible in T(parent(m))**, computed per instance (R2.1).
  - A09: `a.rs` and `a/c.rs` reach `a/b.rs`'s item.
  - P09N: `far.rs` gets E0603.
  - A06 and P13: a `tests/common/mod.rs` item reaches the test that declares it.
- **R3.3 [V: A10, PXC, PXCN]. `pub(crate)` and `pub(in crate)` are visible in every module of the crate that compiles the instance.** A10 (`pub(in crate)`, with `src/main.rs` present) compiles.
- **R3.4 [V: A11, P11N, P12, P12N, PIP-nonancestor, PIP-child, PIP-nokeyword]. `pub(in path)`.** The path must start with `crate`, `self` or `super`: edition 2021 rejects `pub(in a)` with "relative paths are not supported in visibilities in 2018 edition or later". It must also name an ancestor: a sibling (`crate::b`) and a child (`self::x`) both give E0742. The item is visible in T(A), where A is that ancestor.
  - `pub(in super::super)` is two hops. A11's `a/x.rs` compiles, and P11N's `far.rs` gets E0603.
  - `pub(in crate::a)` excludes the prefix sibling `ab` (P12 compiles, P12N gets E0603).
  - **Consequence.** A is found without any file lookup: walk k hops up the instance's own ancestor chain (`self` is 0 hops, each `super` is 1), or, for `crate::p`, take the ancestor whose path from the root is `p`. A namesake can never make an `in` path ambiguous, and any path that is not an ancestor never occurs in compiling code.
- **R3.5 [V: PXCN]. `pub` places no limit of its own, but the path must cross only reachable modules.** From another crate, `pxcn::hidden::behind()` (a `pub fn` in the private `mod hidden`) gives E0603 "module `hidden` is private". This is why a cross-crate `pub` edge cannot be proven visible from the item's header alone.
- **R3.6 [V: PXCN, PBINSN, PXCB]. Nothing restricted crosses a crate boundary.** Private, `pub(self)`, `pub(super)`, `pub(in …)` and `pub(crate)` items are never visible from another crate, even inside one package. PXCN gets E0603 at `src/main.rs`, `tests/t.rs` and `examples/e.rs` for the library's `pub(crate)` fn. So the crate bound holds for every restricted item, whether or not a header was stored.
- **R3.7 [V: PGLOBN]. A glob imports only what the importer can see.** `use crate::a::b::*;` in `far.rs` binds `open()`, while `helper()` (`pub(super)` in `b`) gives E0425 "not found in this scope". A hidden namesake is absent: it neither binds nor shadows.
  - **Resolver consequence (ruling 106).** Main's rung 2a binds every `file_symbols` entry of a glob's indexed target (`index.rs:1071-1093`) [C], hidden items included. So rung 2a breaks R3.7 wherever a glob's target declares a namesake the importer cannot see. This is **gap G-GLOB**, a pre-existing wrong-edge class. It is out of K's scope (ruling 18, part 2) and is not fixed by the K predicate, which never sees rung 2a.
- **R3.8 [V: PIP-space].** `pub (crate)`, with a space, is accepted. The extractor's restricted marker tests `starts_with("pub(")` (`lang_helpers.rs:1300`) [C], so such an item reads as plain `pub`, and the verdict falls back to main's answer. That is the safe direction.
- **R3.9 [V: PTRAIT]. A missing `pub` does not make an item private.** A trait-impl method (`impl T for S { fn m() }`) is callable outside its module. Any later slice that applies R3.1 to `unexported_symbols` must first exclude trait-impl items. [I]: whether the extractor marks them unexported was not checked. K keeps ruling 58: private items keep the `rust_crate_src_root` rule.

## 4. Path forms and the rung that handles each on main

Rung names and lines are from `resolve_all.rs` at `782b9f16` [C].

| Form | Rung on main | Visibility consulted today | Model |
|---|---|---|---|
| bare `helper()`, no import | bare-name `UniqueGlobal` (`:1552-1606`; single namesake at `:1585`) | `candidate_is_visible_from` (`candidates.rs:122-139`): only non-`pub` items, by `rust_crate_src_root`. Restricted items always pass | (a) of I2: filter the one namesake with §6, after `declarations == 1` (ruling 56) |
| bare `helper()` through `use x::*` whose module resolves to an indexed file | **2a import binding.** The extractor emits a glob as alias `"."` (`rust_use.rs:437-441`). Rung 2a's index step binds every `file_symbols` entry of the target file, skipping only the file's own module (`index.rs:1071-1093`). The test `rust_module_paths.rs:232-252` asserts `ImportScoped` for `use crate::prelude::*` [C] | **none**: hidden items bind too | G-GLOB (R3.7): a pre-existing wrong-edge class, out of K (ruling 106) |
| bare `helper()` through `use x::*` where `x` is a `#[path]` module, from a custom root, or otherwise not resolved to an indexed file (k07g, k14g, k20g, k21g, k31) | **the bare-name rung, by record.** In the attack, the lane's own Hidden reason string fired on k07g and k20g [R], which only the bare-name rung or `rust_qualified_call` can produce. Why these globs miss 2a is [U]: the inferred cause, that the specifier does not resolve through a `#[path]` declaration, is not traced. K's step 1 traces it at G0 | `candidate_is_visible_from` only | (a) of I2; the predicate applies |
| `use a::b::helper;` or `use … as h;`, then `helper()` / `h()` | 2a import binding (`:838-868`), then `lookup_in_package` (`dispatch.rs:194-223`) | none | none needed (I2) |
| `mod x;` then `x::f()` | 2b module member (`:944-1000`) | none | none needed (I2) |
| `crate::a::f()`, `self::m::f()`, `super::f()`, `super::super::f()`, `krate::m::f()` | 2d' (`:1348-1387`), `rust_qualified_call` (`rust_modules.rs:426-512`), `rust_exact_module` (`:356-374`), `rust_module_files` (`:282-354`) | none on main | (b) of I2: Hidden gives `Unresolved{reason}` |
| `crate::helper()` through a `pub(crate) use` facade | 2d', then `declaring_site` (`rust_modules.rs:534-545`). That follows `reexport_chains`, and a `pub(crate) use` is not recorded as a re-export (`rust_use_is_public`, `rust_use.rs:589`, accepts bare `pub` only) [C]. So k27 misses [I] | none | resolver-only: follow the facade file's own import binding for the name; it is a `use`, so I2 needs no check |
| `Type::assoc()`, `x.method()` | receiver rungs 1 and 2d | none | out of K's predicate: the lane does not index methods (lane `rust_visibility.rs:116-121`) |

**How main maps 2d' paths today** [C], used in §7:
- `crate::tail` resolves `tail` by file name under `rust_crate_src_root(file)` (`rust_modules.rs:297-305`). That root is the innermost `src` ancestor, else a manifest root, else the literal `"src"` (`:80-104`, fallback at `:102`). It never follows `mod`/`#[path]` edges.
- `crate` alone takes every root candidate in that source directory (`consider_crate_root_files`, `:202-215`). With both `lib.rs` and `main.rs` present that is two files, which is Ambiguous.
- `super` is the directory parent of the call base (`:292-296`) and never a declarer.
- `super::super` with no tail is read as one hop plus a module named `super` (`:310-327`). The loop strips `super::` only when more text follows. [I]: main therefore misses `super::super::f()`. No test pins this.

## 5. Cross-crate edges

- **R5.1 [V: PXC, PXCB, PDEPS, PDEPSN].** A crate names another crate only as a dependency.
  - Library and binaries see `[dependencies]`.
  - Tests and examples also see `[dev-dependencies]` and the package's own library (PXC, PDEPS). Benches follow the same rule, [U] (not probed).
  - The library does not see a dev-dependency (PDEPSN: E0433 "cannot find module or crate `d`"), except when cargo compiles the library as its own unit-test crate: the "lib test" unit in PDEPSN accepted `d`.
  - `build.rs` sees `[build-dependencies]` (PDEPS) and not its own package's library (PXCB: E0433). The library does not see a build-dependency (PDEPSN: E0433 for `bd`).
- **R5.2 [V: R3.6].** Restricted items never cross. Disjoint crate sets therefore prove Hidden for every restricted item, including one with no stored header (ruling 57). Inside overlapping crate sets, an item with no header is Unknown.
  - Ruling 57 count [R]: 3,301 restricted file-level items, 1,035 of them crate-wide for lack of a usable header (BUILD_REPORT, Wave 9 lane K result).
- **R5.3 [C].** The lane's empty-dependency evidence holds:
  - ojas-core's `Cargo.toml` has an empty `[dependencies]` table (read 2026-10-29), and ojas-cpu depends on `ojas-core = { path = "../ojas-core" }`. So no edge from ojas-core into ojas-cpu can be true, whatever the item's visibility.
  - The lane removed 42 ojas edges [R]: 36 from ojas-core into ojas-cpu's `pub(crate)` fns, and 6 `.map` calls bound to ojas-cpu's `pub(crate) fn map`. R5.2 covers all 42, with no dependency fact.
  - A dependency-direction rule would extend the fix to `pub` items, but it needs fact F-R2 (§9), which K does not have.
- **R5.4 [U, policy, not rustc]. Unowned files** (the card's rule):
  - an unowned **callee** stays visible to every caller, which keeps main's answer and covers `include!`'d support files;
  - an unowned **caller** is Hidden from every restricted item of an owned crate.

  rustc says only R1.4: no target the index knows compiles such a file. The way the Hidden half could hide a true edge is a declarer the index cannot see, such as `include!`, generated code or an unindexed file. The first two are out of scope (§10). The third is input U6 in §6. The card's test `an_unowned_caller_does_not_see_another_crates_pub_crate_name` requires the Hidden half.

## 6. The three-valued predicate

`V(caller_file, callee_file, callee_identity)` returns one of `Hidden(reason)`, `Visible` or `Unknown`. It is computed in this order:

1. The callee is not a restricted file-level item, meaning it has no `ModulePrivateScope` mark or it is a method. Return **Unknown**: main's answer, with private items keeping ruling 58's source-root rule.
2. `caller_file == callee_file`: **Visible**.
3. The callee is unowned (R1.7) or falls under U7: **Unknown** (R5.4: an unowned callee keeps main's answer). An unowned callee's empty crate set must never reach step 4.
4. Both crate sets are complete (no input from U4–U6 below) and disjoint: **Hidden** ("restricted items never leave their crate", R3.6). This step holds for every kind, including no header. An unowned **caller** has an empty set, so it is Hidden here unless U6 applies (R5.4, policy).
5. For each crate C in both sets, and each pair of instances in C, decide the reach from the header kind:
   - `Crate`, `InPath(crate)`: Visible.
   - `SelfOnly` (private, `pub(self)`, `pub(in self)`): Visible iff the caller's instance is in T(callee's module). That is, the caller's declarer chain in C reaches the callee file, or the caller is the callee file.
   - `Super`: Visible iff the caller's instance is in T(p) for the parent p of this callee instance (R2.1, R2.7).
   - `InPath(self | super^k | crate::p)`: Visible iff the caller's instance is in T(A), with A from R3.4.
6. **Visible** if any pair is Visible. **Hidden** if every pair in every common crate is decided Hidden. **Unknown** otherwise.

**Inputs that make a verdict Unknown (exhaustive for this design):**
- **U1. No header.** The callee is restricted but no header is stored. Only fns keep one, and only up to `MAX_SIGNATURE_BYTES = 1024` (`rust_use.rs:570-580`, `rustsig.rs:25`) [C]. Structs, enums, traits, consts, statics and type aliases always land here. Unknown applies inside crate overlap only; step 3 still proves Hidden outside it.
- **U2.** One name is marked restricted twice in a file, for example by `cfg` variants (lane `:126`).
- **U3.** The callee file declares inline modules and the kind is `SelfOnly`, `Super` or `InPath`. The extractor files inline-module items under the file namespace, so `symbol_parents` and `declared_at_file_level` (`scope.rs:97-102`) say "file level" for them as well [C] (main relies on this at `rust_modules.rs:436-453`). The item's module, the file or `f::inner`, is unknown (R2.5). `Crate` is unaffected. U3 is a statement about the *visibility* verdict. It is not a statement about *name scope*: an inline-module item is not in the file module's scope, whatever `declared_at_file_level` says (R-inline, §13).
- **U4.** The declarer walk hits its bound. The lane's `RUST_DECLARER_WALK_BOUND = 64` (lane `:55`) silently stops (lane `:256`). It must yield Unknown, not "no root found".
- **U5.** A declaration whose target cannot be placed exactly:
  - a `#[path]` inside an inline module, whose specifier omits the inline segments (`langimports/rust.rs:57-60`; R2.4) [C].
  - Not an Unknown input: the lane accepts both bases for a leaf-file `#[path]` (lane `:211-231`). That is a defect, not an Unknown, because by R2.4 the declaring file's directory is the only base.
- **U6.** The caller or the callee is reached by no root, and its package holds a Rust file that is refused by discovery, over the size limit, failed to parse, or parsed with ERROR regions. Any of those could hold the missing `mod` declaration, so the crate set is a lower bound. Membership a walk *found* is still proof; non-membership is not.
- **U7.** (Consulted at step 3.) The callee is undeclared, not a root, and lies under a source root (R1.4: compiled into nothing the index knows). The lane guesses the library's key (lane `:368-386`). The model says Unknown, which is what R5.4's "unowned callee visible" gives anyway.

**Explicitly not Unknown** (ruling 91: main binds these correctly, so abstaining loses true edges):
- `pub(self)` or private, with a caller in T(m): **Visible** (k01, k03).
- A file declared by two roots: each instance is decided on its own, and existence decides (k04, k10, k30).
- **Two parents disagreeing** for one caller: **Visible**. In compiling code the caller's call is legal in every crate that compiles the caller, so a parent under which it would be hidden is a parent in a crate the caller is not in, or a mis-mapped path. Unknown would keep main's bind here too, but the verdict is Visible.

**Outputs.**
- At the bare-name rung, Hidden becomes `Unresolved{reason}` after the single-namesake count. It never promotes another candidate (ruling 56), and `global_candidates` and its cache stay byte-identical. The lane did this at `b1a22348:resolve_all.rs:1605-1614` [C].
- In `rust_qualified_call`, Hidden returns `Some(Resolution::Unresolved { reason })`, never `None`. The lane returned `None` (`b1a22348:rust_modules.rs:474-478`), which lost the reason (ruling 87).
- Visible and Unknown keep main's resolution unchanged.
- The reason names the kind, the item file, both crate-key sets and the caller (the lane's format at `:499-503` suffices).

## 7. Main today and the parked lane, rule by rule

"Main" is `782b9f16` and "lane" is `b1a22348`, where `rust_visibility.rs` is the new file. All entries are [C] unless marked.

| Rule | Main today | Lane | Lane defect against this note |
|---|---|---|---|
| R1.1, R1.7 roots | No root model. `rust_crate_src_root` (`rust_modules.rs:80-104`) keys a file to the innermost `src`, else a manifest root, else literal `"src"`. All of `src/bin/*` share the library's `src` | `rust_root_key` (`:273-307`) and `rust_target_key`/`target_below` (`:320-364`) cover the conventional targets and manifest `lib`/`bin` | No R1.7(b) fallback: `it/main.rs` (custom `[[test]]`) is unowned (`:368-386`), which caused **k20g** |
| R1.3, R1.8 crate set | none | `collect_rust_root_keys` (`:249-266`) stops at the first root, so a root another root declares gets one key | R1.3 instance missed (no attack test); U4 truncation reads as "none" |
| R1.6 `crate` per instance | `consider_crate_root_files` (`:202-215`): every root in the source directory | `InPath("crate")` goes through `rust_exact_module`, hence `consider_crate_root_files`: two roots are Ambiguous, so Hidden | **k10**: `pub(in crate)` must be `Crate` (`parse_rust_item_vis` `:136-162` makes it `InPath("crate")`) |
| R2.1, R2.7 parents | none; `super` is a directory parent (`:292-296`) | `rust_mod_declarer_edges` (`:169-187`) builds the declarer map, but `Super` uses `rust_parent_module_file` (`:421-434`): directory convention, with zero or two candidates giving None | **k04, k30** (two declarers giving two candidates); **k07g** (a `#[path]` parent is not in the directory) |
| R2.4 `#[path]` base | `resolve_import_path` | `rust_mod_decl_target` (`:211-231`) accepts `<leaf>/x.rs` and `<dir>/x.rs` | wrong base for a leaf-file `#[path]` when both exist (no attack test) |
| R2.5 inline | `rust_inline_modules` names only | `Super` widens to the file when the file declares inline modules (`:476-481`) | acceptable as Unknown-equivalent (U3); `SelfOnly`/`InPath` are not widened |
| R3.1 private / `pub(self)` | private: same `rust_crate_src_root` (`candidates.rs:137-138`), so a sibling sees it (over-binds; ruling 58 keeps it). `pub(self)`: treated as exported, visible everywhere | `SelfOnly => false` (`:486`) | **k01, k03, k30**: descendants are lost |
| R3.2 `pub(super)` | visible everywhere | see R2.1 | as R2.1 |
| R3.3 `pub(crate)` | visible everywhere, which caused the 47 wrong corpus edges [R] | `rust_crates_overlap` (`:405-416`) | correct, apart from R1.7(b) |
| R3.4 `pub(in …)` | visible everywhere | `rust_exact_module(item_file, path)` (`:482-485`), a file lookup by spelling | **k11**: `super::super` is misread by `rust_module_files` (`rust_modules.rs:310-327`); R3.4 needs no file lookup |
| R3.7 glob | a resolved glob binds every target symbol at 2a with no visibility test (G-GLOB; `index.rs:1071-1093`). An unresolved glob reaches the bare-name rung [R] | 2a untouched; the predicate applies at the bare-name rung | G-GLOB stays (out of K, ruling 106) |
| R5.2 cross-crate | none | step 3 equivalent | correct; the 47 wrong edges stay removed |
| R5.4 unowned | none | `RUST_UNOWNED_KEY` (`:44-52`), as the card specifies | matches policy |
| §6 qualified output | no check | `None` (`rust_modules.rs:474-478`) | must be `Unresolved{reason}` |
| §6 three values | n/a | two values; `Unknown` is a *header* kind (`:41`) that means "crate-wide" | U1–U7 must keep main's answer, except where step 3 proves Hidden |

## 8. Rule-to-test map

The test file is `rust/devmap-resolve/tests/attack_rust_visibility_k.rs` at `f34f66fb`. The "Fails today" column is [R], from that commit's message; it was not re-run here.
- **lane** means red on the lane and green on main: a lane-introduced loss.
- **both†** means red on both, with the lane also dropping a true edge main binds.
- **both** means red on both: pre-existing. The 13 pre-existing tests are the ft-fff6fb52 set plus k29.
- **none** means green on the lane; **main** marks the ones red on main.

| Test | Rule | Probe | rustc | Fails today |
|---|---|---|---|---|
| k01 | R3.1, R2.7 | P01, A01 | yes | lane |
| k01g | R3.1, R3.7 | P01 (`gl.rs`) | yes | none |
| k02 | R3.1 | A01 (`a3`), PIP-inself | yes | none |
| k03 | R3.1, R2.3 | A01 (`a2`) | yes | lane |
| k04 | R2.1, R3.2, R1.6 | A04 | yes | lane |
| k05 | R2.1, R3.2 | P05 | yes | none |
| k06 | R1.1 test root, R3.2, ft-fff6fb52 | A06 (`common::`), P13 (`crate::common::sup()`) | yes | both |
| k06g | R1.1, R3.2 | P13 (`b.rs`) | yes | none |
| k07 | R2.2, ft-fff6fb52 (`crate::` through `#[path]`) | A07 | yes | both |
| k07g | R2.2, R2.7 | A07G | yes | lane |
| k08 | R1.1 `src/bin/x/main.rs`, ft-fff6fb52 | A08 | yes | both |
| k08g | R1.1 | A08 (qualified form only) | yes | none |
| k09 | R3.2, R2.3 | A09 (positive), P09N (`far.rs` E0603, with `pub mod b`) | yes / no | none (main) |
| k10 | R3.3, R1.6 | A10 | yes | lane |
| k11 | R3.4 | A11 (positive), P11N (`far.rs` E0603) | yes / no | both† |
| k12 | R3.4 | P12, P12N (`ab.rs` E0603) | yes / no | none (main) |
| k13 | R1.1, R1.8 (one module, many roots), ft-fff6fb52 | P13 (two tests; 70 is a scale case) | yes | both |
| k14 | R1.1 build.rs, R2.2, ft-fff6fb52 | P14 | yes | both |
| k14g | R1.1 build.rs | A14G | yes | none |
| k15 | R1.1 build.rs, R2.4, ft-fff6fb52 | P14 (`mod helper;` → `<pkg>/helper.rs`) | yes | both |
| k15g | R1.1 build.rs | P14 (qualified form; glob not compiled) | yes | none |
| k16 | R1.1 example, ft-fff6fb52 | P16 (positive); negative `y.rs` not compiled | yes / [U] | both |
| k16g | R1.1 example | P16 | yes | none (main) |
| k17 | R1.1 nested package, R5.1, ft-fff6fb52 | P17 (positive); negative by R5.1 | yes | both |
| k17g | R1.1 | P17 (positive); negative not compiled | yes / [U] | none (main) |
| k18 | R1.1 `[[bin]] path` | P18 (positive); negative not compiled | yes / [U] | none (main) |
| k19 | R1.1 `[lib] path`, R3.6 | PXC, PXCN (`tests/t.rs` E0603) | yes / no | none (main) |
| k20 | R1.7(b), ft-fff6fb52 | P20Q | yes | both |
| **k20g** | R1.7(b), R1.8 | **A20** (`results.txt`: `av20` and `av20-test-it`, exit 0, `it/main.rs` compiled as `--crate-name it`) | **yes** (new verdict) | lane |
| k21 | R1.1 bench, R2.2, ft-fff6fb52 | P21 | yes | both |
| k21g | R1.1 bench | P21 | yes | none |
| k22 | R1.1 script, R5.4, ft-fff6fb52 | P22 | yes | both |
| k22g | R1.1 script | P22 | yes | none |
| k23 | R5.1 | PXCB (no dependency, no name) | yes / no (R5.1) | none (main) |
| k24 | R1.6, R3.3 | A04, P04T | yes | none |
| k25 | R3.1–R3.3 | P01 (`grand.rs`), A10 | yes | none |
| k26 | R3.6 | PXCN | no | none (main) |
| k27 | §4 facade, ft-fff6fb52 | P27 | yes | both |
| k28 | out of K (methods) | not compiled | [U] | none |
| k29 | R1.8, I4 parity | P13 (after state); before state not compiled | yes | both |
| k30 | R2.1, R2.2, R3.1, R3.2 (composite) | A04, A07, P01, P13 | yes | both† |
| k31 | R1.8, R2.2 | P13 and A07 (not this exact fixture) | yes | none |

**Acceptance set for the K resume (ruling 87):** k01, k03, k04, k07g, k10, k11, k20g and k30 each map to a rule above with a [V] probe. **ft-fff6fb52 set:** k06–k08, k13–k17, k20–k22 and k27. All of them need `crate::` resolved from the caller's crate set (R1.8) by walking declared children (R2.7, `#[path]` included), not file names under `rust_crate_src_root`. k27 also needs §4's facade row.

## 9. Facts

**Stored today and sufficient for K** [C]:
- **`mod` declarations.** Each is an `ExtractedImport` carrying the `raw_import` text and the specifier `self::a::b`, with inline ancestors included, or `self::<path>` for `#[path]` (`langimports/rust.rs:34-85`). These give `parents(f)` (R2.7).
- **The restricted marker.** `WiringKind::ModulePrivateScope` is set on every symbol whose node carries a `visibility_modifier` starting `pub(` (`lang_helpers.rs:1288-1318`), methods and non-fn items included.
- **The kind.** It is parsed from the fn header in `rust_signatures` (`index.rs:138-145`; header from `rust_fn_signature`, `rust_use.rs:570-580`).
- **Non-`pub` items.** These are in `unexported_symbols` (`index.rs:146-152`).
- **Inline module names.** `Extraction::rust_inline_modules` (`model.rs:1675`) holds names only, and is enough to detect U3.
- **Manifest roots.** `RustCrateManifest { dir, names, lib_path, bin_paths }` (`gomod.rs:207-222`). This is the manifest pass's output, re-read on every build (`devmap-cli/src/commands/build.rs:354`; `devmap-store/src/db/generation.rs:434, 1053`), not part of the extraction payload.

So K is **resolver-only**. R1.7(b) stands in for the missing `[[test]]`/`[[example]]`/`[[bench]]` paths whenever the custom root declares a module. A custom root that is a single file declares no modules, so:
- as a callee, its restricted items reach only itself, which step 2 of §6 handles;
- as a caller, it is unowned, and R5.4 applies.

**Not stored.** None of these is needed for K.

| # | Fact | Where it would live | Shrinks | Gate |
|---|---|---|---|---|
| F-R1 | `[[test]]`/`[[example]]`/`[[bench]]` paths, `package.build` | `RustCrateManifest` (manifest pass) | the reliance on R1.7(b) | [I]: not extract schema 98, since manifests are not in the payload. But store freshness compares only manifest *refusals* (`generation.rs:1066`), so a `Cargo.toml` edit would not mark the store stale. Owner decision |
| F-R2 | `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]` names | `RustCrateManifest` | cross-crate `pub` edges with the dependency direction wrong (R5.3) | same as F-R1 |
| F-R3 | the byte range of each inline module, or each item's inline module path | extraction payload | U3; and R-use-scope / R-inline (§13), which cannot be implemented without it | **extractor change, gated (schema 98 is owner-controlled)** |
| F-R4 | the inline segments in a `#[path]` specifier inside an inline module | extraction payload (`langimports/rust.rs:57-60`) | U5 | **extractor change, gated** |
| F-R5 | the visibility text of non-fn restricted items, and of fn headers over 1,024 bytes | extraction payload | U1 (1,035 crate-wide items, ruling 57) | **extractor change, gated** |
| F-R6 | per method: inherent, trait-impl (with the trait's written name) or trait default | extraction payload (`lang_helpers.rs:609`, where the impl owner is named, drops the trait; `rust_method_structural_reason` reads the `trait` field but only for dead-code exemption) | R-inherent (§13): b4 cannot be told apart without it | **extractor change, gated** |
| F-R7 | per `use` and per inline-module range: carries a `#[cfg(...)]` attribute (a bool; the expression is never evaluated) | extraction payload (`ExtractedImport`, and the F-R3 range entry) | R-cfg (§13) | **extractor change, gated** |
| F-R8 | per `use`: written directly in a function's outermost body block (not a nested block, not a module) | extraction payload (`rust_fn_body_uses`, start bytes) | R-use-scope (a): a block's `use` covers the whole block; the resolver cannot otherwise tell which part of a function a nested-block `use` covers | additive, added by the resume (found on the corpus, below); fail-closed: a payload without it reads every function-level `use` as nested |

## 10. Out of scope (named, not modelled)

- **Card ft-1b21e9b6 part 2.** The glob and re-export gains (`bind_published_rust_reexports`, 596 and 658 true edges) and their five listed defects. This is the six-BLOCK family that ruling 18 cut. Only R3.7, that a glob never imports a hidden item, is stated here.
- **Gap G-GLOB (ruling 106).** Main's rung 2a binds every symbol of a resolved glob's target, with no visibility test (`index.rs:1071-1093`). It is a pre-existing wrong-edge class that belongs to part 2, and K neither fixes nor widens it.
- **Macro-generated items and module inclusion by macro:** `macro_rules!` and proc-macro output, `include!`, `#[cfg_attr(…, path = …)]`, and `cfg`-selected `mod` declarations. U2 covers only a name marked twice in one file. (R-cfg in §13 covers `#[cfg]`-gated `use` items and cfg-gated *inline* modules for name scope. A cfg-selected file `mod x;` stays out of scope.)
- **Methods and associated items** (k28), which keep main's answer.
- **Edition 2015** `pub(in path)` without a leading keyword: rejected in 2018 and later (R3.4); 2015 was not probed [U].

## 11. Provenance

- **DevMap.** The CLI (`devmap explore`, `devmap search`, build `782b9f168833-dirty`, extract schema 98) located `rust_crate_src_root`, `rust_qualified_call`, `lookup_in_package`, `candidate_is_visible_from`, `bare_name_has_other_evidence`, `names_a_non_local_import`, `declared_at_file_level`, `index_project_manifests` and `RustCrateManifest`. The MCP server is `binary_replaced` and was not used.
- **DevMap gaps.**
  - `rust_crate_roots` (a field), `UniqueGlobal` and `ModulePrivateScope` (enum variants) answered "outside index". They were located with `rg` and read from source. This is recorded as gap `rust-vis-note-fields-variants`.
  - `explore` reports "callers 0 of 0" for `bare_name_has_other_evidence` and `names_a_non_local_import`, though `resolve_all.rs:1563` and `candidates.rs:245` call them. This is recorded as gap `rust-vis-note-zero-callers`.
  - DevMap has no rung-order query, so the rung order in §4 was read from `resolve_all.rs`.
  - `rust_mod_declarers` is not on main at all: it exists only at `b1a22348:rust/devmap-resolve/src/resolver.rs:372`. DevMap's "outside index" answer for it was therefore correct.
- **Waylode (formerly GitPulse).** `gitpulse_insights`: 8 worktrees, 0 collisions, 1 live session. Its codeintel facet reports main's store `is_fresh=false` ("stored extraction payload is obsolete"). That is the 97/98 reader mismatch the owner must resolve. No store was rebuilt.
- **Read with `git show` only, without checking anything out:** `b1a22348` (lane), `f34f66fb` (attack), `docs/swift-lookup-rules` (format model). Cards: ft-1b21e9b6 revision 2 and ft-fff6fb52 revision 1.

## 12. Where rustc or the code contradicts the rulings or the card text

1. **Root definition** (ruling 87 item 5 and card ft-fff6fb52: "an indexed file that no `mod` declares and that itself declares modules"). rustc rejects it as a definition in both directions:
   - a root need not declare modules (R1.2: A10's `main.rs`, PBINS);
   - a root can be declared (R1.3: PLIBMOD);
   - an undeclared file is not thereby a root (R1.4: PSTRAY).

   It survives only as the fallback R1.7(b), behind the target-path rule. **Ruling 107 adopts R1.7 in place of ruling 87 item 5.**
2. **Globs (corrected by ruling 106).** The draft said a glob of an indexed module reaches the bare-name rung. Main refutes that:
   - a resolved glob binds at rung 2a (`rust_use.rs:437-441`, `index.rs:1071-1093`, `rust_module_paths.rs:232-252`), so card ft-fff6fb52's "`use x::*` binds through the import rung" is right for a resolved glob;
   - what that binding lacks is a visibility test (G-GLOB, out of K).

   Only a glob that does not resolve to an indexed file reaches the bare-name rung [R] (§4 row 3). The attack header (`f34f66fb:…/attack_rust_visibility_k.rs:14-16`) and its k05/k20g doc comments each describe one of the two cases.
3. **Ruling 87, "parents come from `rust_mod_declarers`" (replaced by ruling 107).** That map exists only on the lane. The parents now come from a declarer map the resume builds on main, and a hop out of an inline module goes to the enclosing module, which no declarer map holds (R2.5; U3).
4. **Ruling 87, "`super::super` is two declarer hops."** This is right for file modules (A11). A hop out of an inline module goes to the enclosing module (R2.5). In `pub(in …)` the hops never pass a root (R2.6) and need no file lookup (R3.4).
5. **Two disagreeing parents give Visible (ruling 107).** rustc decides each instance separately (R2.1). In compiling code, disagreement means the hidden instance lives in a crate the caller is not in. §6 makes it Visible.
6. **Card ft-1b21e9b6, "an unowned callee stays visible to all."** This is resolver policy and has no rustc basis (R1.4). It is kept as [U] policy (R5.4).
7. **Rulings 86 and 87 otherwise match rustc:** `pub(self)` is the module tree (R3.1), parents are per declarer (R2.1), and `pub(in crate)` is `Crate` (R3.3).

**Count.** The note states 28 numbered rules (R1.1–R1.8, R2.1–R2.7, R3.1–R3.9, R5.1–R5.4).
- **[V]: 26.** R1.1–R1.6, R1.7(a), R1.8, R2.1–R2.7, R3.1–R3.9, R5.1 and R5.2.
- **[U]: 2 whole rules,** R1.7(b) and R5.4, both resolver policy.
- **3 [U] sub-clauses inside [V] rules:** the unprobed target shapes in R1.1, the bench dependency scope in R5.1, and edition 2015 (§10).
- R5.3 is a code and manifest fact [C], not a rustc rule.
- §6 adds no rule of its own. Each step and each Unknown input cites the rule it rests on.

[U] rows are not binding.

## 13. Name scope, `#[cfg]` variants and inherent-first (amendment for the `rust-type-paths` resume)

Source: card ft-f67dbd31 and Fable's park ruling of 2026-10-29. The parked lane (`f7775c57`) bound `Type::f()` through a per-file flat import table and was refuted by four rustc-compiling repros: B1 (two inline modules, two `Store`s), B2 (`#[cfg]` arms), B3 (inline type beside a glob) and B4 (inherent beside a trait `new`). The repros are `.../DevCouncil-parked-orbit-wave-2026-10-29-attacks/rust-type-paths/repro/b1..b4`. The cause was a brief defect: §§1–12 model *visibility*, not *name scope*.

**Labels in this section.** [V: id] is a probe in `docs/devmap/design/probes/rust-type-paths/` (Appendix C). The whole run is one sequential `run.sh` pass, rustc 1.99.0 (b940084d7 2026-09-28), edition 2021, and its verbatim output is `results.txt` in that directory. [C] is code read at the cited ref this session. [U] is not binding. The probes are small and mostly single-file. B1, B2 and B4 keep their multi-file shape (`us1`, `cf1`, `ih1`–`ih4`).

### R-use-scope: a `use` binds in the scope that contains it

- **(a) [V: us1, us1n, us3, us4].** A `use` binds its local names in the innermost enclosing scope: a module (the file's own module, or an inline `mod`) or, when written in a fn body or block, that block.
  - us1: `mod one { use crate::a::Store; … Store::tag() }`, `mod two { use crate::b::Store; … }` and a file-level `use a::Store;` give `one=1 two=2 top=1`. Three scopes bind one name three ways.
  - us1n: inside `one`, `let _: crate::b::Store = Store;` is E0308 (`mismatched types`). The binding in `one` is `a::Store`, not "the last `use` in the file".
  - us3: `m::f` compiles; the same call at file level, `Store::tag()`, is E0433 (`cannot find type `Store` in this scope`). An inner `use` does not bind in the file scope.
  - us4: a `use b::Store;` inside `fn f` makes `f` read `b::Store` and leaves `g`, beside it, on the file's `a::Store`: `f=2 g=1`.
- **(b) [V: us2, us6].** Module scopes do not nest. A file-level `use a::Store;` is invisible inside an inline `mod m` (us2: E0433 at `Store::tag()`). The only way a parent's names reach a child is an explicit glob, `use super::*;`, which carries the parent's private `use` along (us6: `viaglob=1`). A child's own named `use` outranks that glob (us6: `override=2`).
- **(c) [V: us1, us5].** One name in two scopes is two independent bindings. One name twice in **one** scope is E0252 (`the name `Store` is defined multiple times`, us5), unless `#[cfg]` keeps the two out of the same build (R-cfg). So for compiling code a per-file "last `use` wins" table is wrong exactly when two scopes disagree, and it can never be "right because the file only had one".
- **(d) [V: il3, il4, us6].** A named `use` outranks a glob (il3, us6). An item declared directly in the module outranks a glob (il4). Both are lookups in the same scope, in this order: block chain inside the module, then the module's declared items and named `use`s, then its globs, then the prelude. The walk does **not** continue to the enclosing module (b).
- **Resolver rule.** A bare or `Type::`-leading name written at a site resolves against the innermost scope containing the *site's span*. Where that scope is the file's own module and the file has no inline module or fn body (block) that holds a `use`, the answer is main's flat-table answer. Where it is anything else, the answer comes from that scope's table, and a miss in it is a miss: it never falls back to the flat table.
- **Not covered [U]:** `use` inside a macro expansion; `use` in a `const` block; `extern crate` aliases; `use … as _`.

### R-inline: an inline module's items are not in the enclosing module's scope (refines U3)

- **[V: il1, il2, il3, il4].** An item declared inside `mod inner { … }` is a member of `f::inner`, not of the file's module.
  - il2: with no glob and no `use`, the bare `Error::new()` at file level is E0433. Only the path `inner::Error` names the type.
  - il1 (the B3 shape): `use std::io::*;` beside `mod inner { struct Error … }`. File-level `Error::new(ErrorKind::Other, "x")` compiles and runs (`true`): `Error` is `std::io::Error`, and `inner::Error` (whose `new` takes no argument) is not a candidate.
  - il3: only an explicit `use inner::Error;` brings it in, and then it outranks the glob (`Error::new()` runs the zero-argument `new`).
  - il4: an item declared at the file module's own level outranks the glob (`3`).
- **Refinement of U3.** U3 says the extractor files inline items under the file namespace, so `symbol_parents` and `declared_at_file_level` (`scope.rs:97-102`) read "file level" for them [C]. That stays true and stays the reason a *visibility* verdict is Unknown. It is not evidence about *scope*: `declared_at_file_level(file, name)` answers "is `name` declared in this file, outside a type or callable", and must not be read as "is `name` in scope at the file module". `rust_origin_walk` at `f7775c57:rust_type_paths.rs` (the `declared` test and the `imported_elsewhere` fallback, `:85-112`) reads it the second way, which is B3 and finding 3. Main shares the defect in single-file form (card).
- **Resolver rule.** A symbol is a member of module `m` iff the innermost inline-module range that contains its span is `m` (F-R3). "Declared at the file module's level" means contained in no inline-module range. Inline-module members are reachable at file level through a path (`inner::X`, which main's `rust_modules.rs:436-453` already follows [C]) or a `use`, never through the bare name.
- **Without F-R3 (interim).** If the file has any inline module (`rust_inline_modules` non-empty) and the bare name is declared in the file, the resolver cannot tell the two readings apart and abstains with a reason. That loses true edges in every file with `mod tests`, so F-R3 is the fix and the interim is only a floor.

### R-cfg: `#[cfg]`-gated `use`s of one name are a variant set

- **Statement.** Two or more `use` items that bind one local name **in one scope** (R-use-scope c) and are each `#[cfg]`-gated form a **variant set**. The set is never reduced to one winner by DevMap, because DevMap indexes source, not a build.
- **Evidence [V].**
  - cf1 (the B2 shape with custom cfgs): `--cfg arm_a` runs `1`, `--cfg arm_b` runs `2`. Each arm resolves differently and is right in exactly one build. Neither: E0433 (`cannot find type `Store``). Both: E0252.
  - cf5 (B2 verbatim, `#[cfg(unix)]` / `#[cfg(windows)]`, built on this unix host): runs `1`, the `unix` arm. The windows arm the lane bound at confidence 1.0 is the live one only for a Windows build.
  - cf4: two gated inline modules of one name, `#[cfg(arm_a)] mod imp { use a::Store … }` and `#[cfg(arm_b)] mod imp { use b::Store … }`: `1` and `2`. Both together: E0428 (`the name `imp` is defined multiple times`). So the scope key `imp` can occur twice in one file; the two tables are variants, not one table.
  - cf2: an **ungated** named `use` beside a gated twin compiles only while the gate is off (`1`); with `--cfg arm_b` it is E0252. In every build that compiles, the ungated named arm is the only live one.
  - cf3: an ungated **glob** beside a gated named `use` compiles both ways and differs (`1`, then `2` with `--cfg arm_b`), because a named import outranks a glob. The set is {gated named arm, what the glob publishes}.
  - ih9: two inherent `f` on one non-generic type compile when cfg keeps them apart (`1`, `2`; both together E0592). The same idea applies to `impl` blocks (see R-inherent).
- **What DevMap should emit.**
  1. **All arms gated, at least two distinct targets: a candidate set at confidence < 1.** One edge per arm's origin, as the Go build-variant set does: `Resolution::Dispatch { via_file, via_symbol: "cfg variants of <name>", candidates }` (the shape of `lane/compiler-cheap-fixes` `5ced748b`, `rust/devmap-resolve/src/resolver/go_variants.rs`, read with `git show`; not run here). That lane emits it at the Dispatch tier's confidence, 0.4 per its doc comment [C], with provenance in the edge detail and no new `Resolution`/`ResolutionKind`. So no stored reader changes, which is the vendored-reader answer (GitPulse reads `Dispatch` already).
  2. **The predicate is Go's, transposed:** a set needs two or more declarers *every one* of which is gated, and the expressions are never evaluated. Go's text gives the reason, and cf5 gives the Rust one: evaluating `unix` against the host would turn a variant set into one arm at full confidence, right for the machine that built the graph and wrong for the reader on another target.
  3. **Same origin from every arm:** a set of one. Bind normally; there is nothing to vary.
  4. **Any arm that does not resolve to exactly one origin:** abstain with a ledger row, reason `rust_cfg_variant_import_unresolved`. A partial set would be a capped sample presented as the whole.
  5. **Mixed: an ungated *named* `use` beside gated ones (cf2).** rustc proves the ungated arm is the only live one in any compiling build, so binding it at normal confidence would be correct. **Rule for this slice (Fable's ruling, 2026-10-29): abstain with a ledger row, reason `rust_cfg_gated_import_beside_ungated`.** rustc proves cf2's semantics, but the extractor's gate detection is unproven. The abstention is lifted only after F-R7 has its own attack file over the gate shapes: `cfg_attr`, a gated enclosing `mod`/`impl`, and gates the grammar hangs on other nodes.
  6. **Glob beside gated named (cf3):** abstain with a ledger row (`rust_cfg_gated_import_beside_glob`). The set's second member is a glob search, which no Go precedent covers.
- **Why a set rather than abstaining on every gated name.** The set shape fits: `Dispatch` carries `candidates: Arc<[(String, String)]>` plus a `via_*` label, is already emitted at one-edge-per-candidate, and the Go lane recovered about 74 of 84 missed Go calls with it (its commit message [C], not re-measured). What is *not* known is how many Rust `use` names are gated in the 13-repo corpus; that count is step 3's measurement. If it is near zero, items 1–2 are dead weight and an abstain-with-ledger on every gated name (the existing `None`) is the smaller change. This is question Q3 below.
- **Not covered [U]:** `#[cfg_attr(…)]`; a cfg on a statement that contains the call rather than on the `use`; `cfg`-selected file `mod x;` (§10).

### R-inherent: on `Type::f()` an inherent `f` outranks any trait `f`

- **Scope of the rule.** The path form `Type::f(..)` where `Type` is a plain path naming one declaration (R-use-scope). The method-call form `x.m()` has a different probing order (by receiver type step) and is not covered.
- **(a) [V: ih1, ih2].** If the type has an inherent `f`, `Type::f()` is that one, and the trait's `f` is not a candidate.
  - ih1 (B4): inherent `Typ::new` in `a.rs`, `impl Tr for Typ { fn new }` in `b.rs`, trait not imported at the call: `1`.
  - ih2: the same with `use crate::b::Tr;` in scope at the call: still `1`. In-scope does not promote the trait.
- **(b) [V: ih7, ih8, ih9].** Two inherent candidates:
  - for one non-generic type they do not compile: ih7 is E0592 (`duplicate definitions with name `f``) and also E0034 at the call;
  - they coexist only for disjoint instantiations of a generic type (ih8: `W::<u8>::f()` is `1`, `W::<u16>::f()` is `2`) or under cfg (ih9);
  - the written name `Type::f()` does not say which, so the resolver **abstains** with a reason. Two generic arms are not a cfg variant set; two cfg-gated impl blocks are one (R-cfg), and may be emitted as a set once F-R7 marks impl blocks. That refinement is [U] and not part of this ruling.
- **(c) Trait-only `f` (no inherent).**
  - **[V: ih5, ih5n]** `Typ::f()` compiles only where the trait is in scope in the **calling module**. With `use crate::m::{Tr, Typ}` it runs `2`; with only `use crate::m::Typ` it is E0599 (`no associated function or constant named `f` found for struct `Typ` in the current scope`). A trait that is not in scope at the site is not a candidate, and the real callee may be an item DevMap never indexed.
  - **[V: ih6, ih6n]** Two traits that both give `Typ` an `f`: each module that imports one trait reaches that trait's impl (`one=1 two=2`); a module that imports both is E0034 (`multiple applicable items in scope`). So the choice among trait candidates is made by the calling scope's trait imports, and compiling code never has two live.
  - **Rule (amended by Fable's ruling, 2026-10-29; ih6 refutes the earlier wording "exactly one indexed trait-impl candidate exists and its trait is in scope").** Filter the trait candidates **by trait-in-scope at the call site** (R-use-scope, per scope read), **then** bind iff exactly one remains. Zero remaining, or two or more, abstain with a reason. ih6 is the proof the filter comes first: `Typ` has two indexed trait impls of `f`, and each module still reaches exactly one, because it imports only one trait.
  - **Interim, without F-R6 [U] (labelled as such; not the rule).** Before the method rows carry their trait (pre-F-R6 payloads), the resolver cannot test trait scope. There it keeps "two or more trait candidates abstain" and a single hit binds only if no other evidence contradicts it. The single-hit bind over-binds when the one indexed hit is a trait that is out of scope at the site; how often is unmeasured. A file whose method rows lack the impl kind takes this interim, with a reason, and the interim count on a warm store is reported (§13 Q1 ruling).
- **(d) [V: ih3, ih4].** `<Typ as Tr>::f()` names the *trait* item whatever inherent items exist: `<a::Typ as b::Tr>::new()` runs `2` where `a::Typ::new()` runs `1`. A bare `Tr::f()` with no self type is E0790 and never occurs in compiling code as a `Type::f()` shape. Both are outside the lane's receiver rung, which requires a plain identifier receiver (`is_plain_ident`, `f7775c57:rust_type_paths.rs`) [C], so main's answer stays for them. Binding `<Typ as Tr>::f()` to `Typ`'s impl of `Tr` is a later slice and needs F-R6.
- **Where the lane went wrong, against this rule.** The lane collected every impl file's `f` for the type and abstained at two (`rust_methods_of_type`, then `methods.next().is_some()`). That is stricter than (a): B4's two hits were one inherent and one trait item, and rustc picks the inherent. Main already binds the inherent at 1.0 there (card), so the abstention was a lost true edge. Ordering the rule by kind before counting hits is the fix, and it needs F-R6 to know which hit is which.
- **Partial proxy, and why it is not enough.** `is_exported` is `false` for every trait-impl method (`lang_helpers.rs`, `rust_method_structural_reason` doc [C]), so a `pub` hit is provably inherent. A private inherent method has the same flag as a trait item, so the proxy cannot decide b4 in general.

### Seam: where each rule lands

The target seam is `ScopedImportBindings` (`resolver.rs:249`), the Python structure: `(file, scope) → local name → Option<(file, declared name)>`, held in `python_scoped_import_bindings` (`resolver.rs:444`) next to `python_ambiguous_scoped_imports` [C]. It is filled in the import loop of `index.rs` (`file_scoped`, `note_scoped`, `:792-1200`), where `python_innermost_container` (`pytypes.rs:1815`) turns an import's span into the innermost enclosing scope by binary search over `python_scope_containers` (`pytypes.rs:1768`), and read by `python_scope_lookup` / `python_import_binding_for` (`pytypes.rs:1195-1300`) [C]. The Python flat `import_bindings` keeps only module-scope imports. No second Rust-only map is designed here. What the seam needs for Rust:

| # | Need | Why | Fact |
|---|---|---|---|
| S1 | **A scope index for Rust.** Build the same `ScopeIndex` (`spans: (start, end, SymbolKind, name)` plus `parents`) from the F-R3 inline-module ranges together with the file's fn symbols, and reuse `python_innermost_container`'s search. `python_scope_containers` is Python-gated by `py_scopes` (`index.rs:792`) and filters symbol kinds, so it is generalised to a per-family builder, not copied. | R-use-scope (a): which scope contains an import or a call | **F-R3** (`rust_inline_modules` is `Vec<String>` of names only, `model.rs:1675`; Rust inline `mod` emits no `Module` symbol, so a span cannot be recovered from `ext.symbols`) |
| S2 | **Fill the table per scope; shrink the flat table.** Rust `use` items inside an inline module or fn body go to `ScopedImportBindings` under that scope; `import_bindings[file]` keeps only imports at the file module's own level. Today every `use` in a file lands in the flat table and the last one wins (the B1 cause). | R-use-scope (a), (c) | none beyond S1 |
| S3 | **A Rust read that does not walk outward.** `python_scope_lookup` ends at the module and continues to enclosing scopes by design (function → class → module). Rust's walk is block chain → module's own table → that module's globs → prelude, and stops (b). It is a different lookup over the same storage. The two flat-table reads in `rust_origin_walk` (`rust_type_paths.rs` `:102`, `:129`) and the `contains_key` at `:202` take the site's scope. | R-use-scope (b), (d) | S1 |
| S4 | **A member-of-module test replacing `declared_at_file_level` in the origin walk.** `symbol_parents` stays for its other callers. | R-inline | F-R3 |
| S5 | **Widen the value type from `Option<(file, name)>` to three states: bound, conflicted (today's `None`), variants.** `note_scoped`'s `Entry::Occupied` branch (`index.rs:804-811`, "two imports of one name in one scope: whichever ran") is exactly where a differing second binding is seen: today it stores `None`. For Rust it stores `variants` when **both** are gated (R-cfg 1) and `None` + a ledger reason otherwise (R-cfg 4–6). `ScopeHit::Import(Option<&(String,String)>)` and its two readers (`pytypes.rs:1212,1222`) carry the new state; `pytypes.rs:405` (`contains_key`) is unaffected. The Python arms keep their behaviour (they never produce `variants`). | R-cfg | **F-R7** |
| S6 | **Emission of a set.** A shared helper builds the `Dispatch` for "variants of `<name>`", factored out of `go_variants.rs` (which lives on `lane/compiler-cheap-fixes`, not on main), so the Go and Rust lanes do not carry two copies. This couples the resume to that lane's landing order (card: ccf lands first); if ccf has not landed, the helper is introduced here and ccf rebases onto it. | R-cfg | none |
| S7 | **Globs.** The lane's `RustTypePaths.globs` (`file → [files]`) and `.named` (`file → names`) are themselves flat per-file maps, and they must be re-keyed `(file, scope)` or R-use-scope (b)/(d) is broken for globs (`mod tests { use super::*; }` is the commonest case). The extractor already spells a glob as alias `"."` (`rust_use.rs:437-441`), and rung 2a reads that spelling. Question Q2 asks whether globs live in `ScopedImportBindings` under the reserved key `"."` (a many-valued entry, so a fourth state) or stay in a scope-keyed `RustTypePaths`. | R-use-scope (d) | S1 |
| S8 | **R-inherent is not an import rule.** It sits in the member lookup that follows the origin walk: `type_methods` hits, filtered by impl kind **before** the `≥ 2 → abstain` count (`rust_methods_of_type`). Its only contact with the seam is the trait-in-scope test (c), which is a scoped read of the trait's name through S3. | R-inherent | **F-R6** |

**Compatibility of the new facts.** F-R3, F-R6 and F-R7 are additive payload fields: `#[serde(default, skip_serializing_if = …)]`, the form `go_build_constrained` uses (`model.rs:1613`) [C], so an older reader ignores them. Lane rules allow extractor-output changes under the open schema 98 without a bump, but GitPulse vendors `devmap-extract`, and the cross-app schema rule says a change one app reads is carried into every consumer in the same piece of work. Whether an additive field under an open, unpushed 98 triggers `node scripts/vendor-crates.mjs` and `check:schema-parity` is question Q1.

### Where rustc disagreed with the expected statement, and where the brief's wording needed tightening

1. **No disagreement on the three rules as the card states them.** Every expected verdict held: us1/us1n, cf1/cf5, ih1–ih4.
2. **R-inherent needed a precondition the card did not state.** "An inherent `f` outranks any trait `f`" is right (ih1, ih2), but "trait `f`" is only a candidate when its trait is in scope at the site (ih5n), and the choice among traits is made by that scope (ih6, ih6n). The one-hit "bind" the lane used for the trait-only case therefore needs the scope test (c), or it over-binds.
3. **R-cfg needed a stronger predicate than "variant set".** Gated arms beside an ungated named `use` are not a variant set at all (cf2: the ungated one is the only live arm), and a gated named arm beside a glob is a set whose second member is a glob (cf3). Only "all arms gated" fits the Go shape.
4. **R-use-scope needed a clause the card did not state.** "A `use` binds in the module that contains it" is not enough: module scopes do not nest (us2), the one carry-over is a glob (us6), and a fn body is a scope too (us4). An implementation that scopes only inline modules, and keeps the flat table for everything else, still mis-binds us4.
5. **ih7 also reports E0034, not only E0592.** Two inherent `f` on one non-generic type fail twice: the duplicate definition and the ambiguous call. It changes no claim.

### Rulings on the questions (Fable, 2026-10-29)

§13 and Appendix C are binding with the two amendments above (R-inherent (c), R-cfg item 5). The questions below were ruled as follows; the original text is kept after the rulings.
- **Q1: the fields are allowed** under the open extract schema 98, with no separate re-vendor (they ride the pending v98 sweep). Conditions:
  - F-R3, F-R6 and F-R7 are `#[serde(default, skip_serializing_if = …)]`, like `go_build_constrained` (`model.rs:1613`).
  - **Fail closed on pre-field payloads.** The cache key is `0.2.5:extract-v98`, so warm stores keep old payloads. `rust_inline_modules` non-empty with the ranges empty means the payload predates F-R3, and that file takes the §13 interim (abstain with a reason). Method rows without an impl kind take the R-inherent interim. The same holds for F-R7.
  - One test per field, each failing before its check exists.
  - The landing note says dogfood stores need `build --full`.
- **Q2: globs live in `ScopedImportBindings`** under the reserved key `"."` (as `rust_use.rs:437-441` spells it), as a many-valued state beside bound, conflicted and variants.
  - One lookup order: a named binding in the innermost scope, then that scope's globs, then an explicit `use super::*`.
  - Only the Rust builder produces the state; the Python arms are unchanged, pinned by their tests.
  - The old `RustTypePaths.globs` and `.named` are deleted in the same change.
- **Q3: measure first, with a pre-stated rule.** Before S5's `variants` state or S6 is built, count over the 13 snapshots the `#[cfg]`-gated `use` items, how many bind a name used as the receiver of a `Type::f()` path call in the same scope, and the total Rust path-call sites. If gated names at call sites are fewer than 50 **and** fewer than 0.5% of Rust path-call sites, R-cfg items 1–2, the `variants` state and S6 are **not built**: every gated name abstains with a ledger reason, and the resume is decoupled from compiler-cheap-fixes. Otherwise the set is built through a helper shared with ccf's `go_variants`, and the resume waits for ccf to land on main and rebases onto it. Both numbers are reported either way.
- **Q4** is the R-cfg item 5 amendment.

### Record of the resume (step 2), and where it read the rulings narrowly

**Q3 measurement** (throwaway scan, `lanes/rtpr/q3b.py`; 13 snapshots of which 7 hold Rust, 3,094 `.rs` files; comments and string literals stripped; "path call" is `Type::f(` with one UpperCamel receiver, 35,928 sites):
- A, gated name is the receiver of a path call anywhere in the file: 90 names, 206 sites (0.573%).
- **B, the ruling's metric (same module scope): 86 names, 167 sites (0.465%).**
- C, B and the name is declared in the same repo (an edge the resolver could emit): 30 names, 45 sites (0.125%).
- D, C and at least two gated arms (the variant-set shape): **0**.
- Of B, 69 names are in GitPulse, in vendored tauri/wry/tao/webkit2gtk copies; the rest of B that are not C are `Arc`, `Mutex`, `Box_`, `HashMap` and similar names no indexed declaration resolves.
- The pre-stated rule says "fewer than 50 names AND fewer than 0.5% of sites → do not build". B has 86 names, so **read literally the rule says build**. The set was nevertheless **not built** here: no name in the corpus has two gated arms at a path call (D = 0), so S5's `variants` state and S6 would never fire, and building them would make the resume wait for compiler-cheap-fixes for no edge. This is a departure from the literal rule and is put to Fable. Every variant set abstains with a ledger reason (`rust_cfg_variant_import`), which is the no-build branch's behaviour.

**Choices that read the rulings narrowly or filled a gap:**
- **A candidate is a graph target.** "Two inherent candidates abstain" counts distinct `(file, symbol)` targets, not impl blocks. Two blocks of one type in one file give a method one identity (an existing test pins this: `repeated_inherent_impls_are_one_caller_not_a_fanout`), and an edge to that identity is the same whichever block was meant. Two files are two targets and abstain.
- **S2 (shrink the flat table) was not done.** The flat `import_bindings` keeps every `use` of a file, last wins, for its twelve other readers (2a for bare calls, `candidates.rs`, `imports.rs`, `receiver_types.rs`, `references.rs` and others). Only the new rung and the origin walk read the scoped table. Bare-name calls through the flat table keep main's B1-class answer (`mod one { use a::helper; … } mod two { use b::helper; … }`); that is carded, not fixed here.
- **The new rung runs before 2d** and not after it, because 2d reads a file-wide table and binds a trait method whose trait is out of scope (probe ih5n). Implicit calls (operators, `drop`, `?`) stay 2d's: they write no path and need no trait in scope. 2d also skips a type that the file binds only inside other modules (B3, probes us3 and il2).
- **A lone gated `use` still binds**, unlike "every gated name abstains": a name bound once and gated is no variant set, and abstaining would drop edges main has (`#[cfg(feature = "x")] use a::Store;`). Gated beside gated with different targets, beside an ungated binding or declaration, and beside a glob each abstain with their own reason.
- **Trait in scope is proven by name or by the prelude.** A renamed import, `use T as _;` and a glob of an unindexed module are not provable and read as not in scope. One provable candidate binds (ih6n shows two in scope do not compile); none, or two distinct targets, abstain. The 2021 prelude list is the standard library reference's and is not probed.
- **A block's own `use` abstains where it differs from the module's** (`rust_block_scoped_import`): the walk cannot tell which part of the fn the site is in.
- **Interim, per field.** F-R7: no `rust_scope_facts` marker → the rung abstains for that file (`rust_scope_facts_missing`). F-R3: inline-module names with no ranges → `rust_inline_module_ranges_missing`. F-R6: a method with no impl-kind row → the older rule (one distinct target binds, more abstain). Each has a test that fails on `f7775c57`.

### Fable's rulings on the step-2 report (2026-10-30) and what the resume found

- **Q1 (accepted): every variant set abstains.** The bar is measured on repo-declared names. The scan is committed and re-runnable (`docs/devmap/design/probes/rust-type-paths/q3_gated_use_scan.py <corpus-root> <repo>…`, no build):

  | Level | Names | Sites | Share of 35,928 path calls |
  |---|---|---|---|
  | B, raw (the literal bar's metric) | 86 | 167 | 0.465% (**fails** "under 50 sites") |
  | C, repo-declared names (the bar as ruled) | 30 | 45 | **0.125%** (meets both) |
  | D, two or more gated arms at a path call | 0 | 0 | 0 |

  **If a later corpus shows two-arm gated shapes at path calls, build the set through the Go variant helper** (`go_variants.rs` on `lane/compiler-cheap-fixes`: `Resolution::Dispatch`, one edge per arm, the Dispatch tier's confidence), with the `variants` state S5 and helper S6 described above.
- **Q2 (abstain stays a rule):** a lone gated named `use` beside a glob is itself a two-arm shape (in-repo gated against an external glob). The two GitPulse sites (`wry/src/wkwebview/mod.rs` `WryWebViewParent::new(mtm)`, and `src/hooks/notify_adv_tests.rs` `Reason::from_token(token)`) are fixtures on a card (filed by the coordinator), and the corpus bucket reads "rule abstentions; main's edge unproven". The third lost GitPulse edge (`WebContextImpl::new_ephemeral`, `#[cfg(gtk)] use` beside `#[cfg(not(gtk))] struct`) is a real two-arm variant (item 5). The ojas retarget (`CounterRng::next_u64` inside `impl Entropy for CounterRng` reaches the inherent method of `SplitMix64`, which `ojas-data` re-exports as `CounterRng`, instead of main's self-edge) counts as a gain.
- **F-R8 (`rust_fn_body_uses`)** is a fourth additive extractor field (§9 table). Its fail-closed test is `a_payload_without_fn_body_uses_reads_every_fn_use_as_nested`; the extractor test is `a_use_in_a_fn_body_block_is_told_from_a_nested_block_and_a_module`.
- **Corpus-found bugs.** The first 13-repo run lost **311** edges; the lost count after each fix, with the test that fails on the head before it:

  | Run | Fix | Test (`rust_name_scope.rs`) | Lost |
  |---|---|---|---|
  | 1 | none | | 311 |
  | 2 | a `#[cfg(test)]` gate on a whole module made every `use` in it a "variant" (`rust_cfg_gated_import_beside_glob` on every `mod tests` with `use super::*;`); only a gated twin of the same module path (cf4) is a variant | `a_gated_module_with_the_path_to_itself_binds_its_uses` | 52 |
  | 3 | a named `use` resolving to its own file (`use super::Store;`) was read as a declaration; now `ScopedBinding::InFile`; a block's `use` beside a module glob abstained though both reach one declaration; now `Alternatives`, which must agree | `a_block_use_and_a_module_glob_that_reach_one_declaration_bind`, `a_block_use_of_an_inline_modules_type_through_super_binds` | 45 |
  | 4 | a `use` in a function's outermost body block shadows the module's for the whole function; one in a nested block stays an alternative (F-R8) | `a_use_in_a_fn_body_binds_in_that_fn`, `a_use_in_a_nested_block_that_differs_from_the_module_abstains` | 5 |
  | 5 | an external trait imported by the parent and reached through `use super::*;` is in scope (`rust_binds_externally`) | `an_external_trait_reached_through_a_parent_glob_is_in_scope` (and `an_external_trait_the_site_imports_by_name_is_in_scope` for the direct import) | 4 |
- **`DEVMAP_DISABLE_RUNG=<rung>[,<rung>]`** (Fable, perf): one generic instrument, read once by `Resolver::new`, honoured by every rung that asks `rung_enabled` (`KNOWN_RUNGS`: `rust_type_path`, which covers the scoped table, rung 2d0, its guard in 2d and the scope-aware qualified-path pick). `devmap build` marks the persisted analysis `Partial` with "rung `<name>` disabled by `DEVMAP_DISABLE_RUNG`" (an unknown name is reported, not ignored), so a measurement store never passes as real. Extractor facts are not behind the switch; they are measured in the combined gate.

### Evidence on the resumed head (2026-10-30)

- **Warm store (interim floor).** A DevCouncil snapshot built with main's binary, one file touched, then built incrementally with the head: 1,846 files reuse their old payloads (the cache key is `0.2.5:extract-v98`), and **4,527** calls abstain with `rust_scope_facts_missing`. The generation has 95,784 edges against 98,831 after the same store is rebuilt with `build --full` (main: 96,927), so the floor costs 1,143 edges below main until the rebuild. After `--full`: **0** such rows. Landing note: dogfood stores need `build --full`.
- **Added edges, read in full.** The final corpus adds 4,692 Rust edges, 848 distinct (repo, target file, owner, method) pairs. 36 were a stratified sample read first. Then every distinct ReceiverType pair (748) went through an independent module-tree walker (`use` trees, `mod` files, re-exports; not DevMap's resolver): **698 EQUAL**, 4 MISMATCH, 46 unresolved by the walker. The 4 and the 46 were read in source: all true (the walker does not follow `use super::*` into `#[path]` test files, crate names, trait-declaration methods or renamed re-exports; `Resident::new` through `use common::Resident;`, `StepProvider::adamw_step` on the trait, `ProcessScanner` = `Scanner as ProcessScanner`). The 895 ImportScoped edges (88 distinct targets): 76 EQUAL, 12 unresolved, all read and true. The compiler oracle independently covers DevCouncil (1,904 of the 4,692): scored precision 99.67% against 99.65% on main and the same 24 false positives, so none of the +1,565 ReceiverType pairs there is false.
- **Module-handle bucket (calls written through a module path), re-read:** 704 edges, 677 verified EQUAL by the walker, 27 unresolved by it (11 `crate::test_support::` into a `#[cfg(test)]` module, 1 `super::super::`, the rest read in source), none wrong.
- **Duplicate-name hits.** The earlier list of 7 is not recoverable by id from the previous session's scratch, so the check was redone for the class: every pair whose target name exists in more than one file of its repo (584 pairs with an owner namesake; the vendored GitPulse copies of DevCouncil crates make `bounded_parent`, `byte_span_to_line_range` and `analysis_coverage_gap` exist twice). Each copy's callers resolve to their own copy (`crate::`-relative), which the walker confirmed for 698 of 748 pairs and the reading above for the rest.
- **Perf, lane-alone (same binary, `DEVMAP_DISABLE_RUNG=rust_type_path` on vs off, full build, interleaved min-of-5 instructions retired).** After the resolver changes of this round (file-first scope tables, no per-site chain for single-scope files, visited set only past depth 2; corpus output byte-identical): DevCouncil **+0.38%** (spread 0.20%), GitPulse **+0.62%** (spread 0.45%; the machine load ran 10 to 42 during the GitPulse runs). The first measurement was +0.70% and +0.75%. The on arm also adds about 2,350 edges to GitPulse (1.2%) and their downstream cost, which the switch cannot separate. DevCouncil meets the 0.5% bar; GitPulse does not, by 0.12 points.

### Pre-merge review fixes (2026-10-31, on main `779add0e`)

The lane was rebased onto `779add0e` (the one conflict, `resolve_all.rs` rung 2a, resolved as ruled: the tsj rewrite of a JS `"*"` handle to the default export first, then the Rust barrel `or_else`; the Rust cases of `lane_orderings_ts_go_rust.rs` that `262aff1c` dropped are back). An independent pre-merge review returned FIX-THEN-MERGE with four critical findings; each has a test that fails on the rebased head before the fix.

- **C1, an old payload in the origin walk failed open.** `rust_interim_files` was read for the calling file only, so a barrel, glob target or impl file with a pre-F-R7 payload (no gate list) read every `#[cfg]`-gated `use` as ungated. `rust_origin_walk` now abstains at any interim file it meets, and `rust_pick_method` abstains when a hit sits in one (dropping it would leave a fresh trait method as the only candidate where the inherent one wins). The named import `use crate::backend::Db;` is resolved through the barrel by the flat table before the walk starts, so the walk is entered through a glob (`use crate::backend::*;`); that is the test's shape. Test: `an_old_payload_barrel_in_the_origin_walk_abstains` (fails on the head before), `an_old_payload_impl_file_does_not_hand_the_call_to_a_trait_method` (a guard that passes on both).
- **C2, `self.m()` read the type at file-module scope.** The caller's module scope is now used for the type (an `impl` header is written in the module, not in the method body, so `Self::f()` uses the module scope too), and the full chain for the trait-in-scope test. `implicit_receiver_target` takes the site chain. Test: `self_in_an_inline_module_reads_the_type_in_the_callers_scope`. Not done: binding `ext.rs`'s `impl crate::a::Store { fn helper }` to `a::Store` needs the qualified owner of an `impl` header resolved through the path (`reads_as_home` reads the tail only), so that call abstains instead of binding; carded.
- **C3, a fn-body glob was ignored.** rustc probes **us7-us10** (Appendix C): a glob in a fn body shadows the module's named `use` of a name it names (us7) and the module's glob (us10); a glob that does not name the type hides nothing (us9); a nested block's glob covers only that block (us8). The scope read now layers from the module inward (`RustRead::Layers`: the first scope that names the name answers; a glob scope that names nothing passes the question outward), and a nested block's binding is an alternative to what is outside it. This also fixes the same-class case the review did not list: a nested block's named `use` beside the fn body's own was never read. A glob into an unindexed module is invisible here (the table holds indexed targets only), as at module level. Tests: `a_fn_body_glob_shadows_the_modules_use_of_the_name_it_names`, `a_fn_body_glob_that_does_not_name_the_type_hides_nothing`, `a_nested_block_glob_or_use_beside_an_outer_binding_abstains`.
- **C4, `DEVMAP_DISABLE_RUNG` was marked `Partial` by `devmap build` only.** `devmap serve`'s resync builds production generations with `Resolver::new()` too and persisted `Ok`. Both surfaces now call `Resolver::degraded_reason()` and `AnalysisStatus::qualified_by`. The only generation-producing code outside tests is `build.rs` and the daemon's drain (`devmap-serve/src/daemon.rs`); DevMap could not enumerate callers of `Resolver::new` (constructor namesakes, gap `rtpr-resolver-new-callers`), so that list is from `rg` over non-test sources. Test: `a_generation_resolved_with_a_rung_off_is_persisted_partial_by_the_daemon` (its own process: the variable is process state).
- **N1** an external trait in scope is the one the `impl` names: `std::fmt::Write` no longer stands in for `std::io::Write` (`an_external_trait_in_scope_is_the_one_the_impl_names`). The broader tightening (two *indexed* traits of one name, as in GitPulse's vendored DevCouncil copies) was tried and **lost three real GitPulse edges** (tauri's `self.manager()` through `sealed::ManagerBase`, imported as `use crate::sealed::ManagerBase`, which the walk reads as an import with no indexed file because the trait is declared in an inline module): it is not in. Left for a card: reading a path into an inline module as the declaration it names.
- **N3** a resolver that met old Rust payloads says so in the persisted status (`Partial`: "N Rust file(s) carry payloads from before the Rust scope facts ... `devmap build --full`"), on both surfaces (`a_resolver_over_old_payloads_reports_it_and_a_fresh_one_does_not`). **N4** references read their site chain (`rust_chain_for_site`). **N5** a hit with no method row, in a file that has rows, abstains (`rust_impl_owner_not_ranked`; `a_hit_the_method_rows_do_not_account_for_abstains`); the `impl Tr for &Foo` form the review named is indexed under the owner text `&Foo` by `type_methods` and the rows use the same text, so it never reaches this path. **N6** `a_disabled_rung_is_off_and_says_so` asserts the exact result (no calls at all with the rung off on the B1 shape) and `a_payload_without_impl_kinds_keeps_the_older_rule` covers the one-target bind as well as the two-hit abstain.

Measured on the final head against a release build of main `779add0e` (GitPulse and DevCouncil snapshots, `build --full`, RAYON_NUM_THREADS=4):

- **Corpus, 13 repos.** The head adds 4,692 Rust edges (the same count as the previous round) and loses **4**, the same four: GitPulse `WebContext.new_ephemeral` (a `#[cfg(gtk)]` `use` beside a `#[cfg(not(gtk))]` struct, a real two-arm variant), `InnerWebView.new_ns_view` -> `WryWebViewParent.new` and `a_known_token_with_trailing_text_is_not_that_token` -> `Reason.from_token` (R-cfg 6 rule abstentions: true in the one build that compiles the file, Q2), and ojas `CounterRng.next_u64` (main's self-edge, which the head retargets to the inherent method; a gain). Nodes and coverage gaps are identical in all 13 repos and both arms report the same "failed to parse" count. The head with the C1-C3 and N-fixes produces **the same edge set as the head before them** on every repo that has Rust edges (the fixes change no corpus edge once N1's broader form is out).
- **Ledger rows, by (file, symbol, callee, receiver) against main:** 0 rows moved from explained to unexplained; GitPulse has 7 rows only on the head, the abstention rows of its lost edges.
- **Compiler oracle (same snapshot and script as above, rustc-resolved calls):** Rust recall 89.0% (31,639 of 35,563) -> **94.3%** (33,535 of 35,563); scored precision 99.65% -> **99.67%** (static-only, 33,646 scored; 69 further true by CHA, as on main).
- **Perf, combined (three release builds per arm with distinct nonces, min-of-5 instructions retired each, interleaved, load 5.6 to 9.8):** GitPulse median-build **+0.65%** (per build +0.81%, +0.42%, +0.65%; run spread 0.04 to 0.17%); DevCouncil median-build **+0.38%** (+0.44%, +0.28%, +0.38%). Both are inside the +-1% build-layout band, so they are reported as within noise, not as a pass. **Lane-alone** (one binary, `DEVMAP_DISABLE_RUNG=rust_type_path`, min-of-5, load below 10): GitPulse **+0.81%** (spread 0.24%), DevCouncil **+0.66%** (spread 0.39%): above the 0.5% lane-alone bar; the on arm also writes 1.1% more edges on GitPulse (2,069), which the switch cannot separate.

### Questions for the ruling (the hardest first), as asked

- **Q1 (hardest).** F-R3, F-R6 and F-R7 are three additive extractor fields, and S1–S8 cannot be implemented without F-R3. Is that in scope for the resume under the open schema 98, and does it trigger the GitPulse re-vendor and `check:schema-parity` obligation? The alternative is a resolver-only resume, which can only do the interim floors ("abstain when a file has inline modules"), and those lose the edges the lane existed to gain.
- **Q2.** Globs (S7): reserved key `"."` in `ScopedImportBindings` with a many-valued state, or a scope-keyed `RustTypePaths` beside it? The brief says no second Rust-only map; a scope-keyed glob list is arguably not a *binding* map, but it is a second structure.
- **Q3.** Is the cfg-variant *set* (R-cfg 1–2) worth building before the gated-`use` count in the corpus is known? Recommendation: measure the count first (a `use`-with-`#[cfg]` scan over the 13 repos needs no resolver build), and build the set only if it is material; otherwise abstain-with-ledger on every gated name, which needs no S5 widening.
- **Q4.** The mixed ungated-beside-gated case (R-cfg 5): keep the conservative abstention, or bind the ungated arm now that cf2 proves it?

---

## Appendix A. Probes (rustc 1.99.0, edition 2021)

Each block lists file paths as comments. Packages use `[package] name = "<id>" version = "0.1.0" edition = "2021"` unless the block shows extra manifest lines.

**A01**: compiles. Covers R3.1 and R2.3.
```rust
// src/lib.rs
pub mod a; pub mod a2; pub mod a3;
// src/a/mod.rs
mod child;
pub(self) fn helper() -> i32 { 1 }
// src/a/child.rs
pub fn go() -> i32 { super::helper() }
// src/a2.rs          (leaf parent)
mod child;
pub(self) fn helper() -> i32 { 1 }
// src/a2/child.rs
pub fn go() -> i32 { super::helper() }
// src/a3/mod.rs
mod child;
pub(in self) fn helper() -> i32 { 1 }
// src/a3/child.rs
use super::*;
pub fn go() -> i32 { helper() }
```
**P01**: compiles. Covers R3.1: a grandchild, a glob, and private equal to `pub(self)`.
```rust
// src/lib.rs
pub mod a;
// src/a/mod.rs
mod child;
mod gl;
pub(self) fn helper() -> i32 { 1 }
fn private_helper() -> i32 { 2 }
// src/a/child.rs
mod grand;
pub fn go() -> i32 { super::helper() + super::private_helper() }
// src/a/child/grand.rs
pub fn go() -> i32 { crate::a::helper() + super::super::helper() + crate::a::private_helper() }
// src/a/gl.rs
use super::*;
pub fn go() -> i32 { helper() + private_helper() }
```
**P01N**: E0603 twice ("function `helper` is private", "function `private_helper` is private").
```rust
// src/lib.rs
pub mod a;
pub mod b;
// src/a.rs
pub(self) fn helper() -> i32 { 1 }
fn private_helper() -> i32 { 2 }
// src/b.rs
pub fn go() -> i32 { crate::a::helper() + crate::a::private_helper() }
```
**A04**: compiles. **P05**: compiles (the glob form, with `mod util; use util::*;` and a bare `helper()` in both roots).
```rust
// src/lib.rs
mod util;
pub fn from_lib() -> i32 { crate::util::helper() }
// src/main.rs
mod util;
fn main() { println!("{}", crate::util::helper()); }
// src/util.rs
pub(super) fn helper() -> i32 { 1 }
```
**P04T**: E0308 "expected `p04t::util::S`, found `util::S`". Covers R1.6.
```rust
// src/lib.rs
pub mod util;
// src/main.rs
mod util;
fn main() { let _x: p04t::util::S = crate::util::S; }
// src/util.rs
pub struct S;
```
**P04P**: compiles. **P04PN**: P04P plus one line in `lib.rs`, which gives E0603 at `a::s::helper`. Covers R2.1 and R3.2.
```rust
// src/lib.rs
mod shared;
pub mod a;
pub fn f() -> i32 { shared::helper() }
pub fn h() -> i32 { a::s::helper() }      // P04PN only
// src/shared.rs
pub(super) fn helper() -> i32 { 1 }
// src/a/mod.rs
#[path = "../shared.rs"]
pub mod s;
pub fn g() -> i32 { s::helper() }
```
**A06**: compiles.
```rust
// src/lib.rs
pub fn lib_fn() {}
// tests/common/mod.rs
pub(super) fn helper() -> i32 { 1 }
// tests/a.rs
mod common;
#[test]
fn t() { assert_eq!(common::helper(), 1); }
```
**A07**: compiles. **A07G**: compiles with `use x::*;` and `pub fn go() -> i32 { helper() }` in place of the qualified call.
```rust
// src/lib.rs
#[path = "impls/x_impl.rs"]
mod x;
pub fn go() -> i32 { crate::x::helper() }
// src/impls/x_impl.rs
pub(super) fn helper() -> i32 { 1 }
```
**A08**: compiles.
```rust
// src/lib.rs
pub fn lib_fn() {}
// src/bin/x/main.rs
mod util;
fn main() { println!("{}", crate::util::tool()); }
// src/bin/x/util.rs
pub(super) fn tool() -> i32 { 1 }
```
**A09**: compiles. **P09N**: E0603 at `far.rs`.
```rust
// A09 src/lib.rs: pub mod a;          A09 src/a.rs: mod b; mod c;
//   pub fn go() -> i32 { crate::a::b::helper() }
// A09 src/a/b.rs:  pub(super) fn helper() -> i32 { 1 }
// A09 src/a/c.rs:  pub fn go2() -> i32 { super::b::helper() }
// P09N src/lib.rs: pub mod a; pub mod far;   P09N src/a.rs: pub mod b;
// P09N src/a/b.rs: pub(super) fn helper() -> i32 { 1 }
// P09N src/far.rs: pub fn go3() -> i32 { crate::a::b::helper() }
```
**A10**: compiles. Covers R3.3 and R1.2.
```rust
// src/lib.rs
pub mod util; pub mod user;
// src/util.rs
pub(in crate) fn helper() -> i32 { 1 }
// src/user.rs
pub fn go() -> i32 { crate::util::helper() }
// src/main.rs
fn main() {}
```
**A11**: compiles. **P11N**: the same tree plus `pub mod far;` in `lib.rs` and `src/far.rs` with `pub fn go2() -> i32 { crate::a::b::c::helper() }`, which gives E0603.
```rust
// src/lib.rs
pub mod a;
// src/a/mod.rs
pub mod b; pub mod x;
// src/a/b/mod.rs
pub mod c;
// src/a/b/c.rs
pub(in super::super) fn helper() -> i32 { 1 }
// src/a/x.rs
pub fn go() -> i32 { crate::a::b::c::helper() }
```
**P12**: compiles. **P12N**: E0603 at `ab.rs`.
```rust
// P12  src/lib.rs: pub mod a;    src/a.rs: pub mod b; pub mod c;
// P12  src/a/b.rs: pub(in crate::a) fn helper() -> i32 { 1 }
// P12  src/a/c.rs: pub fn go() -> i32 { crate::a::b::helper() }
// P12N src/lib.rs: pub mod a; pub mod ab;    src/a.rs: pub mod b;
// P12N src/a/b.rs: pub(in crate::a) fn helper() -> i32 { 1 }
// P12N src/ab.rs:  pub fn go2() -> i32 { crate::a::b::helper() }
```
**P13**: compiles. Covers R1.1 test roots, R3.2 and R1.8.
```rust
// src/lib.rs
pub fn lib_fn() {}
// tests/common/mod.rs
pub(crate) fn shared_helper() -> i32 { 1 }
pub(super) fn sup() -> i32 { 2 }
// tests/a.rs
mod common;
#[test]
fn t() { assert_eq!(crate::common::shared_helper() + crate::common::sup(), 3); }
// tests/b.rs
mod common;
use common::*;
#[test]
fn t() { assert_eq!(shared_helper() + sup(), 3); }
```
**P14**: compiles. Covers build.rs as a root, `#[path]`, and `mod helper;`.
```rust
// src/lib.rs
mod config;
pub fn lib_go() -> i32 { crate::config::load() }
// src/config.rs
pub(crate) fn load() -> i32 { 1 }
// build.rs
#[path = "src/config.rs"]
mod config;
mod helper;
fn main() { let _ = crate::config::load() + crate::helper::generate(); }
// helper.rs
pub(crate) fn generate() -> i32 { 1 }
```
**A14G**: compiles. In `build.rs`: `#[path = "src/config.rs"] mod config; use config::*; fn main() { load(); } mod helper;`. The rest is as in P14.

**P16**: compiles.
```rust
// src/lib.rs
pub fn lib_fn() {}
// examples/x/main.rs
mod util;
use util::*;
fn main() { let _ = crate::util::demo() + demo(); }
// examples/x/util.rs
pub(crate) fn demo() -> i32 { 1 }
```
**P17**: compiles (checked from `outer/inner/Cargo.toml`; `outer` is a plain package with no `[workspace]`).
```rust
// outer/src/lib.rs
pub fn outer_fn() {}
// outer/inner/src/lib.rs
pub mod util;
// outer/inner/src/util.rs
pub(crate) fn inner_helper() -> i32 { 1 }
// outer/inner/tests/t.rs
mod common;
#[test]
fn t() { assert_eq!(crate::common::test_helper(), 1); }
// outer/inner/tests/common/mod.rs
pub(crate) fn test_helper() -> i32 { 1 }
```
**P18**: compiles. Manifest: `[[bin]] name = "cli" path = "src/cli/main.rs"`.
```rust
// src/lib.rs
pub mod api;
// src/api.rs
pub fn go() {}
// src/cli/main.rs
mod args;
fn main() { println!("{}", crate::args::parse_args()); }
// src/cli/args.rs
pub(crate) fn parse_args() -> i32 { 1 }
```
**A20 (k20g)**: compiles. The runner also checks the custom target alone, `cargo check --test it -v` (`results.txt` line `av20-test-it`), and counts one `rustc --crate-name it --edition=2021 it/main.rs … --test` invocation, finishing with exit 0. **P20Q (k20)**: compiles, with the same manifest and `#[test] fn t() { assert_eq!(crate::util::helper(), 1); }` in `it/main.rs`, and no glob.
```rust
// Cargo.toml extra:  [[test]] name="it" path="it/main.rs"
// src/lib.rs
mod util;
pub fn lib_go() -> i32 { crate::util::helper() }
// src/util.rs
pub(crate) fn helper() -> i32 { 1 }
// it/main.rs
#[path = "../src/util.rs"]
mod util;
use util::*;
#[test]
fn t() { assert_eq!(helper(), 1); }
```
**P21**: compiles. Manifest: `[[bench]] name = "b" harness = false`. `--benches -v` shows `--crate-name b … benches/b.rs`.
```rust
// src/lib.rs
mod util;
pub fn lib_go() -> i32 { crate::util::helper() }
// src/util.rs
pub(crate) fn helper() -> i32 { 1 }
// benches/b.rs
#[path = "../src/util.rs"]
mod util;
use util::*;
fn main() { let _ = helper() + crate::util::helper(); }
```
**P22**: compiles (`rustc --edition 2021 --emit=metadata scripts/gen/main.rs`).
```rust
// scripts/gen/main.rs
mod helpers;
use helpers::*;
fn main() { let _ = crate::helpers::emit() + emit(); }
// scripts/gen/helpers.rs
pub(crate) fn emit() -> i32 { 1 }
```
**P27**: compiles.
```rust
// src/lib.rs
mod a;
pub(crate) use a::b::helper;
pub mod user;
// src/a/mod.rs
pub mod b;
// src/a/b.rs
pub(crate) fn helper() -> i32 { 1 }
// src/user.rs
pub fn go() -> i32 { crate::helper() }
```
**PINL**: compiles. **PINLN**: E0603 "function `x` is private" at `lib.rs`.
```rust
// PINL src/lib.rs
pub mod f;
// PINL src/f.rs
pub mod inner {
    pub(super) fn x() -> i32 { 1 }
    pub(self) fn y() -> i32 { 2 }
    pub fn z() -> i32 { y() }
}
pub fn go() -> i32 { inner::x() + inner::z() }
// PINLN src/lib.rs
pub mod f;
pub fn up() -> i32 { crate::f::inner::x() }
// PINLN src/f.rs
pub mod inner { pub(super) fn x() -> i32 { 1 } }
pub fn go() -> i32 { inner::x() }
```
**PXC**: compiles. **PXCN**: four E0603 errors: `helper` is private at `src/main.rs`, `tests/t.rs` and `examples/e.rs`, plus "module `hidden` is private" at `src/main.rs`. Manifest for both: `[lib] path = "core/lib.rs"`.
```rust
// core/lib.rs
pub mod a;
pub mod b;
mod hidden;
// core/a.rs
pub(crate) fn helper() -> i32 { 1 }
pub fn open() -> i32 { 1 }
// core/b.rs
pub fn go() -> i32 { crate::a::helper() }
// core/hidden.rs
pub fn behind() -> i32 { 1 }
// PXC  src/main.rs, examples/e.rs: fn main() { println!("{}", pxc::a::open()); }
// PXC  tests/t.rs: #[test] fn t() { assert_eq!(pxc::a::open(), 1); }
// PXCN src/main.rs: fn main() { println!("{}", pxcn::a::helper() + pxcn::hidden::behind()); }
// PXCN tests/t.rs:  #[test] fn t() { assert_eq!(pxcn::a::helper(), 1); }
// PXCN examples/e.rs: fn main() { println!("{}", pxcn::a::helper()); }
```
**PXCB**: E0433 "cannot find module or crate `pxcb`" at `build.rs`.
```rust
// src/lib.rs
pub fn open() -> i32 { 1 }
// build.rs
fn main() { pxcb::open(); }
```
**PBINS**: compiles. **PBINSN**: E0425 at `src/bin/two.rs` (`crate::only_one`) and at `tests/b.rs` (`crate::only_a`).
```rust
// PBINS src/bin/one.rs
pub(crate) fn only_one() -> i32 { 1 }
fn main() { println!("{}", crate::only_one()); }
// PBINS src/bin/dir/main.rs:  mod part; fn main() { println!("{}", crate::part::p()); }
// PBINS src/bin/dir/part.rs:  pub(crate) fn p() -> i32 { 1 }
// PBINS tests/a.rs:  pub(crate) fn only_a() -> i32 { 1 }  #[test] fn t() { assert_eq!(crate::only_a(), 1); }
// PBINS tests/d/main.rs:  mod part; #[test] fn t() { assert_eq!(crate::part::p(), 1); }
// PBINS tests/d/part.rs:  pub(crate) fn p() -> i32 { 1 }
// PBINSN src/bin/two.rs:  fn main() { println!("{}", crate::only_one()); }
// PBINSN tests/b.rs:      #[test] fn t() { assert_eq!(crate::only_a(), 1); }
// (PBINSN also holds src/lib.rs, src/bin/one.rs and tests/a.rs as in PBINS.)
```
**PLIBMOD**: the library compiles; the test crate gives E0425 "cannot find function `inner` in the crate root" at `tests/../src/lib.rs:2`. Covers R1.3 and R1.6.
```rust
// src/lib.rs
pub(crate) fn inner() -> i32 { 1 }
pub fn f() -> i32 { crate::inner() }
// tests/t.rs
#[path = "../src/lib.rs"]
mod l;
#[test]
fn t() { assert_eq!(l::inner() + l::f() + plibmod::f(), 3); }
```
**PSTRAY**: compiles. Covers R1.4.
```text
// src/lib.rs:    pub fn f() {}
// src/stray.rs:  this is not rust at all {{{
```
**PGLOBN**: E0425 "cannot find function `helper` in this scope" at `far.rs`. `open()` resolves. Covers R3.7.
```rust
// src/lib.rs:  pub mod a; pub mod far;        src/a.rs: pub mod b;
// src/a/b.rs:  pub(super) fn helper() -> i32 { 1 }  pub fn open() -> i32 { 2 }
// src/far.rs:  use crate::a::b::*;  pub fn go() -> i32 { open() + helper() }
```
**PPATH**: compiles. Each `which()` exists only in the file that rustc must load, and the decoy files define only `not_this`. Covers R2.4.
```rust
// src/lib.rs
pub mod a;
pub mod b;
// src/a.rs                        (leaf file)
#[path = "x.rs"]
pub mod m;                          // loads src/x.rs
pub mod inl {
    #[path = "y.rs"]
    pub mod m;                      // loads src/a/inl/y.rs
    pub mod z;                      // loads src/a/inl/z.rs
}
pub fn go() -> i32 { m::which() + inl::m::which() + inl::z::which() }
// src/x.rs:        pub fn which() -> i32 { 1 }
// src/a/x.rs:      pub fn not_this() {}
// src/a/inl/y.rs:  pub fn which() -> i32 { 3 }
// src/inl/y.rs:    pub fn not_this() {}
// src/a/inl/z.rs:  pub fn which() -> i32 { 4 }
// src/b/mod.rs:    pub mod inl { #[path = "y.rs"] pub mod m; }  pub fn go() -> i32 { inl::m::which() }
// src/b/inl/y.rs:  pub fn which() -> i32 { 5 }
```
**PIP** (single-file libs):
```rust
// nonancestor.rs: E0742 "visibilities can only be restricted to ancestor modules"
pub mod a { pub(in crate::b) fn f() {} }
pub mod b {}
// child.rs: E0742
pub mod a { pub mod x {} pub(in self::x) fn f() {} }
// nokeyword.rs: error "relative paths are not supported in visibilities in 2018 edition or later"
pub mod a { pub(in a) fn f() {} }
// rootsuper.rs: E0433 "too many leading `super` keywords"
pub(super) fn f() {}
// inself.rs: compiles
pub mod a { pub(in self) fn f() {} }
// space.rs: compiles
pub mod a { pub (crate) fn f() -> i32 { 1 } }
pub fn g() -> i32 { a::f() }
```
**PTRAIT**: compiles. Covers R3.9.
```rust
pub mod a {
    pub struct S;
    pub trait T { fn m(&self) -> i32; }
    impl T for S { fn m(&self) -> i32 { 1 } }
}
pub fn g() -> i32 { use a::T; a::S.m() }
```
**PDEPS**: compiles. **PDEPSN**: the plain library gives E0433 for both `d` and `bd`; the "lib test" unit gives E0433 for `bd` only. Packages `d` (`pub fn dfn() -> i32 { 1 }`) and `bd` (`pub fn bdfn() -> i32 { 1 }`) are path crates.
```rust
// top/Cargo.toml extra:  [dev-dependencies] d = { path = "../d" }   [build-dependencies] bd = { path = "../bd" }
// top/build.rs:        fn main() { let _ = bd::bdfn(); }
// top/src/lib.rs:      pub fn top_fn() -> i32 { 1 }
// top/tests/t.rs:      #[test] fn t() { assert_eq!(d::dfn() + top::top_fn(), 2); }
// top/examples/e.rs:   fn main() { let _ = d::dfn(); }
// topn/src/lib.rs (same manifest tables):  pub fn top_fn() -> i32 { d::dfn() + bd::bdfn() }
```

## Appendix B. `results.txt` (probe runner output, verbatim)

Probe ids are lowercase here: `avNN` is ANN, and `pxxx` is PXXX. PDEPS and PDEPSN appear as `pdeps-top` and `pdeps-topn`. `av20-test-it` is a second, targeted run of A20, so the 51 result lines cover 50 probes.

```text
rustc 1.99.0 (b940084d7 2026-09-28)
cargo 1.99.0 (5f94df478 2026-08-27)
av01 exit=0 errors=0 codes=[] first=[]
av04 exit=0 errors=0 codes=[] first=[]
av06 exit=0 errors=0 codes=[] first=[]
av07 exit=0 errors=0 codes=[] first=[]
av07g exit=0 errors=0 codes=[] first=[]
av08 exit=0 errors=0 codes=[] first=[]
av09 exit=0 errors=0 codes=[] first=[]
av10 exit=0 errors=0 codes=[] first=[]
av11 exit=0 errors=0 codes=[] first=[]
av14g exit=0 errors=0 codes=[] first=[]
av20 exit=0 errors=0 codes=[] first=[]
p01 exit=0 errors=0 codes=[] first=[]
p01n exit=101 errors=4 codes=[ 2 error[E0603];] first=[error[E0603]: function `helper` is private]
p04p exit=0 errors=0 codes=[] first=[]
p04pn exit=101 errors=3 codes=[ 1 error[E0603];] first=[error[E0603]: function `helper` is private]
p04t exit=101 errors=3 codes=[ 1 error[E0308];] first=[error[E0308]: mismatched types]
p05 exit=0 errors=0 codes=[] first=[]
p09n exit=101 errors=3 codes=[ 1 error[E0603];] first=[error[E0603]: function `helper` is private]
p11n exit=101 errors=3 codes=[ 1 error[E0603];] first=[error[E0603]: function `helper` is private]
p12 exit=0 errors=0 codes=[] first=[]
p12n exit=101 errors=3 codes=[ 1 error[E0603];] first=[error[E0603]: function `helper` is private]
p13 exit=0 errors=0 codes=[] first=[]
p14 exit=0 errors=0 codes=[] first=[]
p16 exit=0 errors=0 codes=[] first=[]
p18 exit=0 errors=0 codes=[] first=[]
p20q exit=0 errors=0 codes=[] first=[]
p21 exit=0 errors=0 codes=[] first=[]
p27 exit=0 errors=0 codes=[] first=[]
pinl exit=0 errors=0 codes=[] first=[]
pinln exit=101 errors=3 codes=[ 1 error[E0603];] first=[error[E0603]: function `x` is private]
pxc exit=0 errors=0 codes=[] first=[]
pxcn exit=101 errors=8 codes=[ 4 error[E0603];] first=[error[E0603]: function `helper` is private]
pxcb exit=101 errors=2 codes=[ 1 error[E0433];] first=[error[E0433]: cannot find module or crate `pxcb` in this scope]
ppath exit=0 errors=0 codes=[] first=[]
pstray exit=0 errors=0 codes=[] first=[]
pglobn exit=101 errors=3 codes=[ 1 error[E0425];] first=[error[E0425]: cannot find function `helper` in this scope]
plibmod exit=101 errors=2 codes=[ 1 error[E0425];] first=[error[E0425]: cannot find function `inner` in the crate root]
pbins exit=0 errors=0 codes=[] first=[]
pbinsn exit=101 errors=5 codes=[ 2 error[E0425];] first=[error[E0425]: cannot find function `only_a` in the crate root]
av20-test-it exit=0 errors=0 codes=[] first=[]
av20-test-it rustc-invocations-of-it/main.rs=1
pdeps-top exit=0 errors=0 codes=[] first=[]
pdeps-topn exit=101 errors=5 codes=[ 3 error[E0433];] first=[error[E0433]: cannot find module or crate `bd` in this scope]
ptrait exit=0 errors=0 codes=[] first=[]
p17 exit=0 errors=0 codes=[] first=[]
p22 exit=0 errors=0 codes=[] first=[]
pip-nonancestor exit=1 errors=2 codes=[ 1 error[E0742];] first=[error[E0742]: visibilities can only be restricted to ancestor modules]
pip-nokeyword exit=1 errors=2 codes=[] first=[error: relative paths are not supported in visibilities in 2018 edition or later]
pip-rootsuper exit=1 errors=2 codes=[ 1 error[E0433];] first=[error[E0433]: too many leading `super` keywords within `crate`]
pip-child exit=1 errors=2 codes=[ 1 error[E0742];] first=[error[E0742]: visibilities can only be restricted to ancestor modules]
pip-space exit=0 errors=0 codes=[] first=[]
pip-inself exit=0 errors=0 codes=[] first=[]
```

## Appendix C. Probes for §13 (committed, reproducible)

Directory: `docs/devmap/design/probes/rust-type-paths/` (`use-scope/`, `cfg/`, `inherent/`, `inline/`, `run.sh`, `results.txt`). Unlike A01–P27 above, the sources are committed files, not only quoted blocks.
- **Reproduce:** from the repository root, `sh docs/devmap/design/probes/rust-type-paths/run.sh <scratch-dir>`. It needs only `rustc` (no cargo, no DevMap build). `results.txt` is its verbatim output, including each exact command line (`rustc --edition 2021 -A warnings [flags] -o <scratch>/<id> <source>`). It was produced on rustc 1.99.0 (b940084d7 2026-09-28).
- A probe that compiles is also run, and `run=[…]` is its stdout. A probe that does not compile reports the error count, codes and first error line.
- Shared sources: `use-scope/a.rs` and `b.rs` (`Store::tag()` is `1` and `2`), `cfg/a.rs` and `b.rs` (the same), `inherent/a.rs` (inherent `Typ::new` = `1`) and `inherent/b.rs` (`trait Tr { fn new }`, impl returns `2`).

| Probe | Source | Extra flags | Verdict (from `results.txt`) | Rule |
|---|---|---|---|---|
| us1 | `use-scope/us1.rs` | | `exit=0 run=[one=1 two=2 top=1]` | R-use-scope a, c |
| us1n | `use-scope/us1n.rs` | | `exit=1`, E0308 `mismatched types` | R-use-scope a |
| us2 | `use-scope/us2.rs` | | `exit=1`, E0433 `cannot find type `Store` in this scope` | R-use-scope b |
| us3 | `use-scope/us3.rs` | | `exit=1`, E0433 (one error, at the file-level `g`) | R-use-scope a |
| us4 | `use-scope/us4.rs` | | `exit=0 run=[f=2 g=1]` | R-use-scope a |
| us5 | `use-scope/us5.rs` | | `exit=1`, E0252 `the name `Store` is defined multiple times` | R-use-scope c |
| us6 | `use-scope/us6.rs` | | `exit=0 run=[viaglob=1 override=2]` | R-use-scope b, d |
| us7 | `use-scope/us7.rs` | | `exit=0 run=[f=2 g=1]` | R-use-scope e: a fn-body glob that names the type shadows the module's named `use` |
| us8 | `use-scope/us8.rs` | | `exit=0 run=[f=(1, 2)]` | R-use-scope e: a nested block's glob covers only that block |
| us9 | `use-scope/us9.rs` | | `exit=0 run=[f=1]` | R-use-scope e: a block glob that does not name the type hides nothing |
| us10 | `use-scope/us10.rs` | | `exit=0 run=[f=2]` | R-use-scope e: a block glob outranks the module's glob |
| cf1-a | `cfg/cf1.rs` | `--cfg arm_a` | `exit=0 run=[1]` | R-cfg |
| cf1-b | `cfg/cf1.rs` | `--cfg arm_b` | `exit=0 run=[2]` | R-cfg |
| cf1-none | `cfg/cf1.rs` | | `exit=1`, E0433 | R-cfg |
| cf1-both | `cfg/cf1.rs` | `--cfg arm_a --cfg arm_b` | `exit=1`, E0252 | R-cfg |
| cf2-off | `cfg/cf2.rs` | | `exit=0 run=[1]` | R-cfg 5 |
| cf2-on | `cfg/cf2.rs` | `--cfg arm_b` | `exit=1`, E0252 | R-cfg 5 |
| cf3-off | `cfg/cf3.rs` | | `exit=0 run=[1]` | R-cfg 6 |
| cf3-on | `cfg/cf3.rs` | `--cfg arm_b` | `exit=0 run=[2]` | R-cfg 6 |
| cf4-a | `cfg/cf4.rs` | `--cfg arm_a` | `exit=0 run=[1]` | R-cfg |
| cf4-b | `cfg/cf4.rs` | `--cfg arm_b` | `exit=0 run=[2]` | R-cfg |
| cf4-both | `cfg/cf4.rs` | `--cfg arm_a --cfg arm_b` | `exit=1`, E0428 `the name `imp` is defined multiple times` | R-cfg |
| cf5-host | `cfg/cf5.rs` | | `exit=0 run=[1]` (host has `unix`, not `windows`) | R-cfg |
| ih1 | `inherent/ih1.rs` | | `exit=0 run=[1]` | R-inherent a |
| ih2 | `inherent/ih2.rs` | | `exit=0 run=[1]` | R-inherent a |
| ih3 | `inherent/ih3.rs` | | `exit=0 run=[2]` | R-inherent d |
| ih4 | `inherent/ih4.rs` | | `exit=1`, E0790 | R-inherent d |
| ih5 | `inherent/ih5.rs` | | `exit=0 run=[2]` | R-inherent c |
| ih5n | `inherent/ih5n.rs` | | `exit=1`, E0599 `no associated function or constant named `f` found for struct `Typ` in the current scope` | R-inherent c |
| ih6 | `inherent/ih6.rs` | | `exit=0 run=[one=1 two=2]` | R-inherent c |
| ih6n | `inherent/ih6n.rs` | | `exit=1`, E0034 `multiple applicable items in scope` | R-inherent c |
| ih7 | `inherent/ih7.rs` | | `exit=1 errors=2`, E0592 `duplicate definitions with name `f`` and E0034 | R-inherent b |
| ih8 | `inherent/ih8.rs` | | `exit=0 run=[1 2]` | R-inherent b |
| ih9-a / ih9-b | `inherent/ih9.rs` | `--cfg arm_a` / `--cfg arm_b` | `exit=0 run=[1]` / `exit=0 run=[2]` | R-inherent b, R-cfg |
| ih9-both | `inherent/ih9.rs` | `--cfg arm_a --cfg arm_b` | `exit=1 errors=2`, E0592 and E0034 | R-inherent b |
| il1 | `inline/il1.rs` | | `exit=0 run=[true]` | R-inline |
| il2 | `inline/il2.rs` | | `exit=1`, E0433 `cannot find type `Error` in this scope` | R-inline |
| il3 | `inline/il3.rs` | | `exit=0 run=[1]` | R-inline, R-use-scope d |
| il4 | `inline/il4.rs` | | `exit=0 run=[3]` | R-inline, R-use-scope d |

Counts: 36 `rustc` invocations (`grep -c "^\$ rustc" results.txt`) over 27 distinct root sources; 22 compile and run, 14 are rejected on purpose.
