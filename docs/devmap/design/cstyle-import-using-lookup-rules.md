# Java and C++ bare-name lookup rules for the DevMap resolver (design note, ft-fdc07640 / ft-b9d21ab4)

Status (2026-11-29, **revision 4**): **Track B design note, parked pending un-park gates (§10) and owner sign-off.**
Baseline updated to `main` `155f2e82` (Track A targets `EXTRACTION_SCHEMA_VERSION = 103`,
`RESOLUTION_REUSE_EPOCH = 6`). What has already landed on `main` / Track A since revision 3:
- `LangFamily` split into `CStyle` (`c`/`cpp`/`objc`/`cuda`), `Java`, and `CSharp` (`d2c36e11`).
- Plain-C bare-call method gate and Objective-C `@implementation` free-function extraction (`9d828fb4`: `a5e66527`, `fcf1b9a0`).
- Java bare-member provability guard (`b9e26ee7`, `implicit_receiver.rs::jvm_bare_member_is_provable`).
- Track A (`ft-915ee323`): `.h` C→C++ conditional re-parse, `.C`→`cpp`, `typedef`/`using` aliases, C/C++ TU-private `static` visibility, C/C++/ObjC ID collision disambiguation (including C++ namespace path extraction), and stacked/query CStyle split follow-ups.

What remains parked for **Track B** (no Track B resolver/extractor code lands in this revision):
- **Java route verdict (`ft-fdc07640`)**: revision-3 implementation (`771cfdda`) and adversarial suite (`b604f138`, 42 tests) are preserved at `refs/backup/2026-11-11/keep/ft-fdc07640-cstyle-java-route` (merge-base `080ef6e4`). Section 10 records every finding from `b604f138` (3 BLOCKs, 5 FIXes, 1 lane NIT, 3 pre-existing NITs, 30 pins), the normative rules required to close them, the full lost-true-edge breakdown, and the un-park checklist.
- **C++ `using` (`ft-b9d21ab4`)**: M2 (`using` side table) + M3 (namespace path side table, aligned with Track A Sub-card 6's C++ namespace extraction) remain in scope for Track B (§2, §3, §4, §6, §11). Nothing in the C++ `using` design is implemented on `main`.
- **C# `using` (`ft-b9d21ab4` C# slice — implemented)**: `langimports/csharp.rs` extracts `using Namespace;`, `using Alias = Target;`, `using static Type;`, `global using ...;`, and `namespace` / file-scoped `namespace` scopes into `Extraction` (`csharp_usings`, `csharp_namespace_scopes`, `csharp_using_extracted`), removing `"csharp"` from `ImportBlind`. `devmap-resolve/src/resolver/csharp_using.rs` enforces the C# lookup rules and ledger invariants in §11.3 strictly for `LangFamily::CSharp`.

Historical status (2026-10-30, revision 3): the Java slice of step 2 was implemented on `lane/cstyle-import-using`
(rebased onto main `080ef6e4`) after the lane was cut to Java by owner ruling ("finish, attack, then merge").
The design was accepted by Fable on 2026-10-29 as binding with three amendments, and the five open questions
ruled (section 6). Section 9 records what the revision-3 Java slice built, the review findings it fixed and
what it measured. Original base: main `dbd0193a`. Prerequisite (Fable ruling, 2026-10-29) for ever resuming
the parked same-file collapse. Revision 2 added the rulings (6), the corpus finding and pins (8), the
citation correction (5.8) and what `Unmodelled` protects (3).

**Why this is a new file and not an extension of `jvm-scope-import-model.md`.** That note is a
Kotlin/Java/Scala `resolve_name` design, paused at its commit 2 under a Fable ruling, and C++ does not
belong in it. Its §3.3 ranks 3 (enclosing and inherited), 4 (explicit imports) and 6 (star imports)
are the Java-realm ranks this note re-derives from the compiler; a pointer paragraph in that note
sends readers here. Where the two disagree the probes here win, and §6 lists the one place they do.

**Labels.** [V] verified this session, by a command whose output is committed or quoted, or by reading
the cited line. [I] inferred from code read, not run. [U] unverified, not a binding rule.

**Evidence.**
- Compiler probes, committed under `docs/devmap/design/probes/cstyle-import-using/`.
  - `java/run.sh` regenerates `java/OBSERVED.txt`: javac 21.0.13.0.3, `javap -c -p`. Case source is
    `java/cases/<id>/…/Use.java`. `java/world/p` is "in the repo", `java/world/lib` and `lib2` are
    "outside the scanned root".
  - `cpp/run.sh` regenerates `cpp/OBSERVED.txt`: Apple clang 21.0.0 (clang-2100.3.34.2),
    `-std=c++17 -fsyntax-only -Xclang -ast-dump -Xclang -ast-dump-filter=app`. `cpp/ext` is outside the
    root and reached only through `-I ext`; `cpp/repo` is the repository.
  - Probe ids below (J1, C3b, …) are the case file names.
- DevMap baseline, `baseline/run.sh` -> `baseline/OBSERVED.txt`. It runs the **installed** `devmap 0.2.5`
  (extract schema 98, build `782b9f168833-dirty`) on two tiny scratch corpora. **That binary is not
  `dbd0193a`.** Behaviour of `dbd0193a` itself is [I] from code reading (the cited resolver lines
  were read on this branch). Lane rules forbid building DevMap here.
- Code citations are paths under `rust/` on this branch. `devmap impact` could not list the callers of
  `bare_name_has_other_evidence` (gap `cstyle-bare-name-callers` recorded: both callers are
  `self.`-receiver calls it leaves unbound), so callers come from `rg` and are labelled as such.
  `gitpulse_insights` was not called: docs-only lane, no shared files.

---

## 0. What main does today, and the three defects the baseline shows

Rung: `resolver/resolve_all.rs:1561-1606`. A bare callee (`receiver_expr` is `None`) that
`bare_name_has_other_evidence` (`resolver/candidates.rs:238-248`) does not veto gets the global
candidate set; exactly one declaration in the family becomes `UniqueGlobal` at 0.9, more than one
becomes `AmbiguousGlobal`. The veto reads `names_a_non_local_import(file, name)`
(`resolver/index.rs:1863-1870`): is the **called name** a key of `external_imports` or
`unindexed_local_imports`, or is `STAR_IMPORT` (`"*"`) one.

**One-line diagnosis of both repros [V code, I behaviour on dbd0193a].** Those maps are keyed by the
import's *local handle*, not by the name a call mentions. `unresolved_import(local, spec)`
(`index.rs:763-779`) is called with `import_local_name(lang, spec)` (`resolver/scope.rs:22-28`, a
`rsplit('.')`). So Java `import static org.apache.commons.lang3.StringUtils.capitalize;` files its
evidence under `StringUtils` (the member is dropped at extraction, §4), and C++ `#include "extlib.hpp"`
files it under `hpp`. A call to `capitalize` or `trimx` never finds it, and the S2 gate lets the rung
bind the in-repo namesake. A C++ `using` is extracted by nothing (§4).

Baseline, `baseline/OBSERVED.txt` ([V] for the output, on the installed build):

| Id | Source shape | DevMap edge | Compiler (probe) | Verdict |
|---|---|---|---|---|
| B1 | Java bare `m1(s)`, no import, in-repo `p.Text.m1` in another package | `Text.m1`, UniqueGlobal 0.9 | J0: compile error | wrong (and the code does not compile) |
| B2 | `import static lib.Ext.m2;` + in-repo `Text.m2` | `Text.m2`, UniqueGlobal 0.9 | J1: `invokestatic lib/Ext.single` | **wrong: the card's Java repro** |
| B3 | `import static lib.Ext.*;` | none | J3: `lib/Ext` | abstains, by the `"*"` accident (below) |
| B4 | `import static p.Text.m4;` | `Text.m4`, **UniqueGlobal** 0.9 | J2: `p/Text` | right, wrong rung (not ImportScoped) |
| B5 | own method `m5` + static import of `m5` | own `m5`, SameFile 1.0 | J6a | right |
| B6 | extends in-repo `Base`, bare `inherited(s)`, static import of `inherited` | `Base.inherited`, UniqueGlobal 0.9 | J7 (own/inherited wins) | right by luck: no Java supertype walk on this rung |
| B7 | `capitalize` imported (ext), `m7` imported by nothing | `Text.m7`, UniqueGlobal 0.9 | J0 shape: error | wrong (no route) |
| B8 | `import static p.Text.*;` (in-repo) | none | J4: `p/Text` | **lost true edge** [I: `p.Text.*` names no directory, so it files as an unindexed star] |
| B9 | `import lib.Repo;` (ext) + in-repo `p.Repo`, caller in package `q` | `Imports` and `Calls` to `p/Repo.java` at **1.0 ImportScoped** | J9g: `new lib/Repo` | **wrong, and at 1.0** |
| B10 | `import lib.*;` + `new Repo()` | none | J9c-like | abstains (star accident) |
| B11 | `new Repo()` in `q`, no import, in-repo `p.Repo` | `Repo`, UniqueGlobal 0.9 | J9f: cannot find symbol | wrong (no route) |
| B12 | `import p.Repo;` | `Repo`, ImportScoped 1.0 | J9a-like | right |
| b1 | C++ bare `trimx(v)`, only in-repo `mylib::trimx` included | `strs.hpp::trimx` 0.9 | C0: undeclared identifier | wrong (no ADL, no using) |
| b2 | `#include "extlib.hpp"`, `using ext::trimx;` | `strs.hpp::trimx` 0.9 | C1/C1b: `ext::trimx` via UsingShadow | **wrong: the card's C++ repro** |
| b3 | `using namespace ext;` | `strs.hpp::trimx` 0.9 | C3/C3b: `ext::trimx` | **wrong** |
| b4 | `using mylib::trimx;` | `strs.hpp::trimx` 0.9 | C2: `mylib::trimx` | right |
| b5 | arg of type `mylib::T`, bare `adl(t)` | `strs.hpp::adl` 0.9 | C9: `mylib::adl` by ADL | right (ADL) |
| b6 | `#include "gfun.hpp"`, bare `gtrim(v)` | `gfun.hpp::gtrim` 0.9 | C11 | right |
| b7 | no include, bare `gtrim(v)` | `gfun.hpp::gtrim` 0.9 | C11b: undeclared identifier | wrong (include closure ignored) |

Three defects, in order of how far they reach:

1. **The card's defect.** A single-name import that names something outside the root is invisible to
   the bare-name veto (B2, b2, b3).
2. **Java single-type import is wrong at 1.0, not 0.9 (B9).** `resolve_import_targets`
   (`resolver/imports.rs:187-201`) tries `resolve_import_path` first and `resolve_jvm_import` only
   when that returns nothing. `resolve_import_path`'s last rung (`resolver/import_path.rs:382-389`,
   `unique_basename`) turns `import lib.Repo` into the candidate `lib/Repo.java`, whose basename
   `Repo.java` names one indexed file anywhere. That is the F1/j9 shape of
   `jvm-scope-import-model.md` §1.4, shown here for Java. [V behaviour on the installed build; V by
   reading the rung.] The precise lookup (`resolve_jvm_import`, `imports.rs:338-355`, by
   `(package, simple name)`) is the correct owner and never runs.
3. **Java has no "unique global" route for a bare call at all.** J0 and J9f are compile errors: a bare
   method name comes only from the enclosing-type chain or a static import (JLS 15.12.1; probes
   J0, J1–J8). Same-package visibility exists for types, not methods. So B1, B7 and B11 are wrong
   regardless of any import. This widens the card; Fable ruled it in (section 6, Q1).

Two accidents the baseline exposes, both [I]: the `"*"` key (B3, B8, B10) means a *resolved* star import
and an *unresolved* one both veto every bare name, which is why a static on-demand import of an
in-repo class loses its true edge; and a Java `import static a.B.m` is filed as `import a.B`
(`langimports/mod.rs` `jvm_dotted_specifier`), so it is indistinguishable from a type import and
`B` is bound as if a type had been imported.

---

## 1. Java rules

Every rule is a lookup the compiler performs for a **bare** method call `N(…)` (no receiver) in file `F`.
"Resolver action" is what the rung must do **before** the global-namesake rung. Verdicts:
**Bind** an in-repo target the route names; **External** an `external` ledger row, no edge;
**Ambiguous** an `AmbiguousGlobal`/abstain row, no edge; **Never** the unrelated in-repo namesake.

| Rule | Statement | Probe (javac 21 / javap) | Resolver action | Modelable from today's facts? |
|---|---|---|---|---|
| J-R1 | **Enclosing-type chain first, by name.** If the innermost enclosing class, an outer class, or a supertype of either has *any* method named `N`, the call is to that class and static imports are not consulted. Arity and signature do not matter. | J6a: own `single(String)` -> `Method single` (current class, no `lib/Ext`). J6b: own `single(String,int)` + call `single(s)` -> **error**: "method single in class Use cannot be applied to given types". J7: inherited from in-repo `p.Base` -> no `lib/Ext`. J8: outer class's `single` from inner `In` -> `invokestatic q/Use.single`. | Same-file/enclosing rungs bind it (already do for the own class, B5). Inherited from an in-repo supertype: bind via the supertype walk. A supertype that is external or unresolved may supply `N`: **Ambiguous**, never the namesake elsewhere. | Own and outer class: yes (`parent_symbol`, same-file rungs). In-repo inherited: partly (`supertypes` by bare name, `index.rs:1321`). External supertype: no `Extends` target means "unknown", which must read as abstain. |
| J-R2 | **Single-static-import `import static a.B.N;`** names the *only* candidates for `N`: members named `N` of type `a.B` (and of `a.B`'s supertypes). | J1: `invokestatic lib/Ext.single` with an in-repo `Text.single` present. J2: `p/Text.single`. | `a.B` indexed (in-repo): **Bind** its `N` declarations (an overload set is one identity). `a.B` not indexed: **External** keyed by `N`. **Never** the global namesake. | Not today. The member is dropped at extraction (`langimports/mod.rs:335-342`); only `raw_import` has it. The class is found by `(package, name)`: `jvm_package_symbols` exists on main (`imports.rs:242-254`), `jvm_package` is `None` for the default package. |
| J-R3 | **Static-import-on-demand `import static a.B.*;`** makes every static member of `a.B` visible by simple name. | J3: `lib/Ext.single`. J4: `p/Text.single`. J5d: `lib.Ext.*` and `p.Ov.*` each declare `ov` with different arities; both calls compile, each picks its own class -> on-demand sources **merge as overloads**. J5c: both declare `single(String)` -> **error** "reference to single is ambiguous". | Each source is indexed or not. Exactly one source and it is in-repo and declares `N`: **Bind**. Any unindexed on-demand source in the file: **External**/**Ambiguous** for `N` (an overload may come from it, J5d). Two in-repo sources both declaring `N`: **Ambiguous** (DevMap has no arity). | Not today (same missing member/kind fact as J-R2; `a.B.*` is the specifier but nothing says it is static). |
| J-R4 | **Single beats on-demand for the same name.** Order of the two import lines is irrelevant. | J5a: `p.Text.*` + `lib.Ext.single` -> `lib/Ext`. J5b: `lib.Ext.*` + `p.Text.single` -> `p/Text`. | Apply J-R2 first; consult on-demand imports only when no single import names `N`. | Same as J-R2. |
| J-R5 | **No route, no edge.** A bare method call that is not J-R1..J-R4 does not compile. There is no same-package or same-repo route for methods. | J0: "cannot find symbol: method single(String)". | The global rung must never bind a Java bare *method* call. Chain facts incomplete (unresolved supertype, unindexed on-demand import) gives the same answer: no bind. | The negative claim needs only the absence of a route; the abstain direction is safe even with partial facts. |
| J-R6 | **A variable never shadows a method name at a call.** | J10: local `String single` + `import static lib.Ext.single` -> `invokestatic lib/Ext.single`. | Do not let a local named `N` classify a Java call as `LocalBinding`. | [I] `scope_declares_local` (`unresolved.rs`, used for every family when `receiver.is_none()`) would. Ledger label only; not an edge. Unverified on a build. |
| J-T1 | **Types: single-type import > same package > on-demand import > `java.lang`.** A single-type import beats a same-package class of the same name. Two on-demand packages that both have the name: error. | J9a: `import lib.Repo` in package `p` (which has `p.Repo`) -> `new lib/Repo`. J9b: `import lib.*` loses to same-package `p.Repo`. J9c: `lib.*` + `lib2.*` -> "reference to Repo is ambiguous". J9d: same-package `p.Integer` beats implicit `java.lang.Integer`. J9e: same package, no import -> `p/Repo`. J9f: another package, no import -> **error**. J9g: `import lib.Repo` in `q` -> `new lib/Repo`. | Single-type import: resolve by `(package, simple name)`, **never by stem**. Package `lib` not indexed: **External**; no `p/Repo` binding (B9). Same package: bind by `jvm_package_by_file`. No import and other package: no bind (B11). | Yes for the lookup tables (`jvm_package_by_file`, `jvm_package_symbols`, `index.rs:410-421`). What is wrong today is the stem rung preempting them (defect 2). |

### What javap can and cannot show

`javap` prints a call to the current class without its owner (`Method single:(…)` in J6a, J7), and javac
qualifies an inherited static by the *calling* class. So J6a and J7 prove only that the call did not go
to `lib/Ext`; that it went to the own or inherited declaration is shown by the program compiling with
`Use` declaring or extending it and by J6b. That is the strongest statement the tool supports.

### Not probed (do not rely on)

[U] nested static classes (`import static a.Outer.Inner.m`), static imports of fields and enum constants
(the extractor emits no field symbols, V7 of the JVM note), interface default and static methods,
generic methods with explicit type arguments, method references, `this(…)`/`super(…)` calls, local and
anonymous classes, and Lombok-style generated members. Each must either map to a rule above or abstain.

---

## 2. C++ rules

Facts for every rule: clang `-ast-dump` prints the `DeclRefExpr` function type but **not** its namespace,
so the probe headers tag the owner by return type: `ext::` returns `long`, `mylib::` returns `int`,
global in-repo returns `char`. `(UsingShadow 'f')` on the DeclRef marks a using-declaration.

| Rule | Statement | Probe | Resolver action | Modelable from today's facts? |
|---|---|---|---|---|
| C-R1 | **Using-declaration `using Q::N;`** introduces the declarations of `N` found in `Q` at that point into the scope that contains it (namespace, block or class). The in-repo namesake in a different namespace is not found. | C1: only `extlib.hpp` included -> `long (int)` `UsingShadow`. C1b: `strs.hpp` (in-repo `mylib::trimx`) also included -> still `long (int)`. C2: `using mylib::trimx;` -> `int (int)` `UsingShadow`. | `Q::N` names an indexed in-repo declaration: **Bind** it. `Q` outside the root: **External** keyed by `N`; **Never** the in-repo namesake of another namespace. | **No.** There is no extraction of `using` (§4), and the in-repo `trimx` is stored as `strs.hpp::trimx`: the namespace `mylib` is not in the symbol id, so `ext::trimx` and `mylib::trimx` cannot be told apart. |
| C-R2 | **Using-directive `using namespace Q;`** makes the names of `Q` visible *as if declared in the nearest enclosing namespace containing both the directive and `Q`*. It does not hide an outer declaration; it adds one. | C3, C3b: `long (int)` (no UsingShadow). C4: `using namespace ext; using namespace mylib;`, same `trimx(int)` in both -> **error** "call to 'trimx' is ambiguous". C4b: different arity in `mylib` -> `int (int, char)`, the sets merge. C6: `using namespace ext;` + in-repo **global** `trimx(int)` -> **error: ambiguous**. | `Q` outside the root: any `N` may come from it: **External**/**Ambiguous** for `N` in that scope. `Q` indexed: candidates are `N` declared in `Q`; plus a same-name candidate in the directive's enclosing namespace -> **Ambiguous** (C6). | No (same two missing facts). |
| C-R3 | **Unqualified lookup is by name, innermost scope first, and stops at the first scope that has the name.** Arity and types are irrelevant to hiding. Order: block (including a block-scope using), class members, enclosing namespaces, global. | C5: `n::f(double)` hides global `f(int)` for `f(1)` -> `int (double)`. C7: block `using ext::trimx;` binds `long (int)` in `app1`, while `app2` (no using) binds the global `char (int)`. C8: class member `trimx(int,int)` hides `using ext::trimx` -> **error** "too few arguments". | A using or a declaration in a nearer scope blocks the farther one. A block-scope using has the extent of its block. | Partially: scope spans of the using and of the call are needed (`local_extents`-like; none for C++). |
| C-R4 | **ADL.** For an unqualified call `f(args)` the associated namespaces of the *argument types* are searched too, even with no using and no qualification, and an ADL hit competes in overload resolution with a using'd function. Arguments of fundamental type add none. | C9: `adl(t)` with `t` of `mylib::T` and no using -> `int (T)` = `mylib::adl`. C9b: `using ext::adl;` plus the same call -> `int (T)`, **ADL wins on overload resolution**. C9c: same using, `int` argument -> `long (int)` UsingShadow. The same source line resolves to different declarations depending on argument type. | DevMap **cannot model ADL**: `ExtractedCall` has no argument expressions or types (`model.rs:989-994`). Policy in §3. | No, and it cannot be derived from the call fact as it stands. |
| C-R5 | **Without a using, a bare call needs the declaration visible in the translation unit's scope chain** (own namespace chain, global, ADL) **through the include closure**. | C0: named-namespace function, no using, no ADL -> **error**; clang's `DeclRefExpr 'int (int)'` that follows is *typo-correction recovery*, not a binding. C11: global function via include -> `char (int)`. C11b: not included -> **error**. | Unchanged by this card (§3): the rung still binds the no-evidence case, because ADL (b5, C9) and transitive includes make the compiler's negative unprovable from DevMap's facts. | Include edges are extracted (`langimports/cfamily.rs`) but the rung does not read them. |
| C-R6 | **A using-declaration or directive in an included header applies to the includer after the include.** | C10: `ext/usingext.hpp` carries `using ext::trimx;`; `app.cpp` includes only it -> `long (int)` UsingShadow. | Residual. File-local `using` extraction misses it; the include closure (bounded) would be needed. Until then it is a known unmodelled case: abstaining on `N` is impossible without seeing it, so it stays wrong when it happens. | No. |

### Not probed (do not rely on)

[U] `namespace x = ext;` aliases, inline namespaces, class-scope `using Base::f;`, C++20 `using enum`,
function templates and deduction, `extern "C"` linkage, macros that expand to using, and the
interaction of `using` with default arguments. The grammar nodes exist (`using_declaration`,
`namespace_alias_definition`, `alias_declaration`, `namespace_definition` in tree-sitter-cpp 0.23.4
`node-types.json`); that `using namespace X;` is also a `using_declaration` is [I] from that file, since
the keyword is an anonymous token.

---

## 3. What the resolver should do before the global-namesake rung

One decision per bare callee, made **before** `resolve_all.rs:1561`, replacing the name-only veto for
the C-style families. It is a verdict, in the shape of `resolve_name`'s `NameVerdict`
(`jvm-scope-import-model.md` §3.1), not a new subsystem:

| Verdict | Meaning | Edge | Ledger |
|---|---|---|---|
| `Bind(target)` | the route (own/outer/inherited, single static import, sole on-demand source, using-declaration of an indexed namespace) names an in-repo declaration | yes, `ImportScoped` for an import route, `SameFile`/existing for the chain | none |
| `External(qualified)` | the route names a declaration outside the scanned root | none | `UnresolvedClass::External { module: qualified }`: file `external_imports` under the **called name** `N` (the key fix) |
| `Ambiguous` | the route is real but cannot pick one (external supertype, unindexed on-demand source, two sources, ADL doubt) | none | `AmbiguousGlobal` with the in-repo candidates listed but not bound, or `Unresolved{reason}` where no candidate exists |
| `NoRoute` (Java only) | J-R5 | none | `Unresolved{reason: "no static import or enclosing type names it"}` |
| `Unmodelled` | C++ with no using evidence for `N` | today's global rung | unchanged |

**What `Unmodelled` protects (Fable amendment 3).** For a C++ bare call with no using evidence, today's
global rung stays *because* ADL and transitive includes can make a namesake a legitimate target that
DevMap cannot refute (C-R5; b5/C9 and b6 are the true edges at stake). `Unmodelled` is therefore a
decided rule, not a TODO: no later lane reads it as "not yet done" and removes the rung. The same word
also covers a C++ payload from before the M2 using-table existed (§6, Q3): an old payload is read as
`Unmodelled`, never as "no usings".

**Java.** Apply J-R1..J-R5 in that order. The extractor-facing change that makes it cheap is the member
name for `import static` (§4). The single-type stem-bind (defect 2) is fixed at the same seam: for Java
the stem rung does not run, and `resolve_jvm_import` is the only importer (`(package, name)`; an
unindexed package files `External` under the type's simple name).

**C++.**
- A `using` that names `N` from a namespace outside the root: `External`, never bind the namesake
  (b2). **ADL caveat:** the in-repo namesake could still be the true callee when an argument's type
  lives in its namespace (C9b). DevMap has no argument types, so it cannot tell C9b from b2. Policy:
  **abstain** (precision-first: a wrong edge is worse than an absence; this is the safe direction and
  loses only the C9b shape). The alternative, binding at lowered confidence, needs argument facts.
- A `using namespace Q;` with `Q` outside the root: abstain for every `N` that the directive's scope
  could have supplied *and* that has an in-repo namesake. Do not abstain for names with no in-repo
  namesake (nothing to protect).
- A using of an in-repo namespace binds the in-repo declaration (b4) once the namespace fact exists.
- **No using evidence for `N`: unchanged.** Java's NoRoute cannot be copied to C++: ADL (b5, C9)
  and transitive includes make a named-namespace or not-directly-included function a legitimate target
  of a bare call that DevMap cannot prove wrong (C-R5).

**An unindexed `#include` is not evidence about every bare name, and must not be made so.**
`#include <vector>` is unindexed in nearly every C++ file. Filing it under `STAR_IMPORT` (which is what
`names_a_non_local_import` reads as "any name may come from here") would turn the rung off for all C++
bare calls, including b6. The compiler-faithful discriminator is the namespace and the using facts, not
the include.

---

## 4. The seam: where the facts are, and are not

**Java extraction.**
- `langimports/java.rs` (26 lines) pushes one `ExtractedImport` per `import_declaration`, built from
  `jvm_dotted_specifier` (`langimports/mod.rs`, the function at the end of the file): for a static
  non-wildcard import the **last segment is dropped** (`a.B.m` -> `a.B`); a wildcard keeps `.*` and
  nothing says it is static. `imported_names` is empty and `alias` is `None` for every Java import.
  Only `raw_import` carries the member and the `static` keyword. [V: payload dump of the baseline
  corpus: `('org.apache.commons.lang3.StringUtils', [], None, 'import static …StringUtils.capitalize;')`.]
- `jvm_package`: the first `package` header, Kotlin and Java; `None` for the default package [V:
  `Use.java pkg= None` in the same dump].
- `jvmfacts.rs::collect` is the extract-v98 **scaffold**: it returns an empty `JvmFacts` for every
  language, so `jvm_decls`, `package_scopes`, `local_extents`, `decl_gaps` are empty for Java [V: `jvm_decls 0`
  in the payload dump; `jvmfacts.rs:56-58`]. `jvm-scope-import-model.md` calls them "landed"; the
  fields and the call site exist, the content does not, on this base.
- Calls: `langcalls/java.rs:35` `method_invocation`; a bare call has `receiver_expr = None` and
  `callee_name = N`. There is no argument information (`model.rs:989-994`, `ExtractedCall`).

**Java resolver.** `import_bindings`, `external_imports`, `unindexed_local_imports` are built in
`index.rs:~960-1230`; `jvm_package_by_file`/`jvm_package_symbols` at `index.rs:410-421`; `resolve_jvm_import`
`imports.rs:338-355`; the stem rung `import_path.rs:344-390` (Kotlin/Java gradle branches at 357-366). The
unmerged `lane/jvm-scope-model` adds `jvm_imports` (a token parse of `raw_import`) and `resolve_name`;
neither is on main. [V: `rg 'jvm_imports|import static' rust/devmap-resolve/src` finds nothing on this branch.]

**C++ extraction.**
- Includes: `langimports/cfamily.rs` (`preproc_include` only). `#include "extlib.hpp"` becomes an
  `ExtractedImport` with specifier `extlib.hpp` [V: payload dump of cpp4].
- **No `using` anywhere.** `rg 'using_declaration|namespace_alias|using_directive'` over
  `devmap-extract/src` finds nothing [V, `rg` default ignore rules; the tree is source only]. The cpp4
  payload has no import, symbol or reference for `using ext::trimx;`; the only trace is an unresolved
  name `ext` [V: `generation_unresolved`, `callee_name = ext`].
- **The namespace is dropped from the symbol.** `mylib::trimx` is stored as `strs.hpp::trimx` with
  `parent_symbol = strs.hpp` [V: payload dump]. Nothing in `devmap-extract/src` handles
  `namespace_definition`; `lang_helpers.rs:1420` maps C#'s `namespace_declaration` to `Module`, not C++'s
  node [V by `rg`].
- Calls: `treesitter/calls.rs:288` splits a qualified call `ns::f()` into callee `f` and receiver `ns`;
  a bare call has no receiver, as in Java.

**C++ resolver.** The same rung, `resolve_all.rs:1561-1606`. `names_a_non_local_import` is the only
import-aware veto and it cannot see a `using`.

**Missing facts (extractor-output changes, all under the open extract schema 98; none bumps
`EXTRACTION_SCHEMA_VERSION`). A reader that does not know a new field must ignore it: GitPulse vendors
`devmap-extract`, so each is an additive serde-default field, to be confirmed with `check:vendor-schema` in step 2.**

| # | Fact | Needed by | Smallest shape |
|---|---|---|---|
| M1 | Java static-import member and kind (`static`, `*`, member name) | J-R2, J-R3, J-R4 | Either `imported_names = [member]` for a static single import (existing field, reuses the resolver's per-name import path [I: not run]), or the planned V4 `ImportKind` (`extract-v98.md` row 4). A resolver-only fallback is to parse `raw_import`, as the paused JVM lane does; it is brittle (comments and newlines between tokens) |
| M2 | C++ using facts: kind (declaration, directive, alias), nominated qualified name, member name, and the span of the scope containing it | C-R1, C-R2, C-R3 | A new sorted, capped side table on `Extraction` in the shape of `jvm_decls`. See Q3 for why not `ExtractedImport` |
| M3 | C++ namespace path of every function/type symbol | C-R1, C-R2; the b4 versus b2 distinction | A side table keyed `(qualified_name, span.start_byte)` carrying the written namespace path (`mylib`, `a::b`, anonymous, inline) |
| M4 | Include-borne usings (C-R6) | C10 | none proposed; needs a bounded include-closure read. Left as a documented residual |
| M5 | Argument-type or argument-count facts on calls | C-R4 (ADL), Java overload merge | not proposed here. State the cost: it is a general extractor change, so ADL stays `Unmodelled` |

Resolver changes (step 2, for orientation, not designed here): `candidates.rs:238` /`resolve_all.rs:~1561`
(the verdict); `index.rs:763-779` (`unresolved_import` keyed by called name for member imports);
`import_path.rs:382-389` and `imports.rs:187-201` (Java stem-bind and importer order); the Java wildcard
`resolve_package_wildcard` (`imports.rs`, called at line ~188) which expands by directory, not by class.

---

## 5. Where the compiler contradicted the expected rule

None of J-R1..J-R5, J-T1, C-R1..C-R4 failed outright. These differed from what the card or the JVM note
implied, or from the obvious reading, and the rules above already account for them:

1. **C6: a using-directive does not lose to an in-repo global; it makes the call ambiguous.** The
   expected reading ("the global declaration wins") is wrong: both are visible in the global scope.
2. **C9b: an ADL hit beats a using-declaration through overload resolution**, so "a using names an
   outside declaration" does not prove the callee is the outside declaration. Abstaining is the safe
   direction and a recall loss, not an accuracy gain.
3. **J6b and C8: hiding ignores arity.** A same-named member with an incompatible signature blocks the
   import (error), it does not overload with it. DevMap has no arity, so "any member of that name"
   is the only expressible test, and it matches the compiler.
4. **J5d versus J5c / C4b versus C4: on-demand sources merge as overloads, but an identical signature
   is an error.** With no arity DevMap treats two in-repo sources, or one in-repo plus any unindexed
   source, as `Ambiguous`.
5. **`javap` cannot distinguish an own method from an inherited one** (J6a, J7): both print as
   `Method single`. Evidence for J-R1's inherited arm is "did not call `lib/Ext`" plus J6b.
6. **C0's `DeclRefExpr 'int (int)'` is error recovery.** clang continues after "use of undeclared
   identifier … did you mean 'mylib::trimx'" and prints a typo-corrected DeclRef. The error is the
   result, not the DeclRef. (The card's wording, "DeclRef is `ext::trimx` via UsingShadow", holds for C1;
   the dump does not print the namespace, hence the return-type tags.)
7. **The jvm note's §3.3 is right for Java types and for method ranks 3/4/6, but its Value-namespace
   step 5 ("same package, top-level functions across files") does not exist in Java.** J0 shows no
   same-package route for a method. That step is Kotlin's.
8. **The gate comment the card cites is not on main (corrected by Fable's amendment 2).** The card quotes
   `candidates.rs` ~116-121 ("an import this resolver does not model can make the one in-repo namesake
   the wrong answer"). That text was on the **parked kernel-scale branch**, not on main. On this branch
   `rg -uu 'does not model can make|can make the one'` finds nothing. Main's text is the
   `visibility_is_enforced` doc at `candidates.rs:93-97`, which names Swift, TS/JS and Rust. The class
   of defect is the one the quotation names; any later citation uses `candidates.rs:93-97`.

---

## 6. Rulings (Fable, 2026-10-29): the open questions of the first revision, resolved

Fable accepted this note as binding with three amendments (the corpus gap is a finding, §8; the
gate-comment citation, §5 item 8; what `Unmodelled` protects, §3) and ruled the five questions. Step 2
is not started: the board is at its concurrent-lane limit, and the coordinator releases Java step 2
when a slot frees. Nothing in this section is implemented.

**Q1, Java step 2 = the full J-R1..J-R5 route-or-no-edge verdict.**
- Delete the global rung for Java bare calls. Every Java bare *method* call gets one of `Bind`,
  `External`, `Ambiguous` or `NoRoute` (§3).
- **Adopt the paused `resolve_name` ranks 3, 4 and 6** from `lane/jvm-scope-model` under this card; do
  not re-derive them. The pause ruling (Fable, 2026-10-22, option B: the lane stops at its commit 2
  until extract-v98 supplies the declaration facts, and does not merge) stands for the Kotlin and Scala
  parts of that lane. Adopting the Java ranks here is a new, scoped decision under this card, and step 2
  must say in its brief which of that lane's commits it takes.
- Extractor "calls" that are not bare method calls (`this(…)`, generated members, and any shape step 2
  finds that J-R1..J-R4 do not describe) get `Unresolved{reason}` that **names the shape**, are counted,
  and are never silently dropped.
- The inherited-member walk binds only through **indexed** supertypes. An external or unresolved
  supertype anywhere in the chain gives `Ambiguous`, counted.
- `jvmfacts::collect` is a scaffold on this base (§4): `jvm_decls` is empty for Java. Step 2 fills what
  J-R1 needs from it, or states **precisely which J-R1 cases abstain without it**. It must never read the
  empty scaffold as "no members". [I, from the JVM note's commit-1 and V-fact tables: member ownership by
  span (own class, outer class) needs no extractor fact; the cases that the missing facts leave unanswered
  are the ones those tables name, namely static versus inner nesting (V9), `record` and anonymous-class
  members (V8), fields (V7) and declarations the Kotlin grammar drops after a parse error (V13). Step 2
  turns this into the exact list before writing code.]

**Q2, C++ step 2 = one slice that carries M2 (usings) and M3 (namespace path) together.** An M2-only
step is refused: it could not separate b2 from b4 and would lose b4's true edge. ADL stays
`Unmodelled`/abstain (M5, argument types, is not opened). Step 2 reports the abstention count.

**Q3, M2 is a sorted, capped side table on `Extraction` in the shape of `jvm_decls`; it is not
`ExtractedImport`.** A `using` is not an import, and reusing `ExtractedImport` would recreate B9 in C++
(a bogus `Imports` edge, or a stem-bind of a namespace name onto `ext.hpp`). The cap is stated in the
extractor and tested; the field is serde-default; **a pre-M2 payload fails closed**: it is read as
`Unmodelled`, not as "this file has no usings".

**Q4, this card takes the Java stem-bind (B9).** `resolve_jvm_import` (`imports.rs:338-355`) becomes
Java's only importer, by `(package, simple name)`, and the stem rung (`import_path.rs:382-389`) never
runs for Java. B9 becomes a fail-before test. The Kotlin and Scala stem rung stays with **ft-2c800986**
and is left untouched by this lane; the two cards cross-reference each other (this note and the pointer
paragraph in `jvm-scope-import-model.md`). Because the stem rung and `resolve_import_targets` are shared
JVM machinery, the change is written so that Kotlin and Scala behaviour cannot move.

**Q5, replacing the `"*"` accident with J-R3 is intended.** B8 gains its true edge, and B3 and B10
abstain by rule rather than by accident. "Nothing else changes" is proven by the Java corpus diff of §8;
the Kotlin files in the corpus must show **zero** movement (shared JVM machinery), or the change is
scoped to Java.

**Missing facts.** M1 (the Java static-import member and kind; **prefer filling the existing
`imported_names`**), M2 and M3 are allowed as additive serde-default fields under the open extract
schema 98, fail-closed on old payloads. They ride the single pending v98 consumer sweep. Schema 98 now
carries the fields of four lanes (lvf, ah, rtp-resume and this one). M4 (include-borne usings, C-R6) is a
documented residual. M5 (argument types) is **not** opened. *(Revision 4 update: schema 98 has closed;
`main` is at schema 102 and Track A moves to `EXTRACTION_SCHEMA_VERSION = 103` and
`RESOLUTION_REUSE_EPOCH = 6`. Track B changes — Java M1/`TypeQualifier`/type-parameter extraction and C++
M2/M3 — MUST bump `EXTRACTION_SCHEMA_VERSION` past 103 and `RESOLUTION_REUSE_EPOCH` past 6 in addition to
keeping additive serde-default fail-closed readers; see §10.2 and §11.3.)*

**Pre-stated stop conditions.**
- Two BLOCKs in the route-verdict family (a bare call bound through a route javac or clang rejects)
  park the slice.
- A lost true edge in the Java/C++ corpus diff parks it until fixed. No count waiver.

---

## 7. How to re-run

```
sh docs/devmap/design/probes/cstyle-import-using/java/run.sh      > …/java/OBSERVED.txt       # javac, javap
sh docs/devmap/design/probes/cstyle-import-using/cpp/run.sh       > …/cpp/OBSERVED.txt        # clang++
sh docs/devmap/design/probes/cstyle-import-using/baseline/run.sh  > …/baseline/OBSERVED.txt   # devmap + sqlite3
```

Each script writes only under `${TMPDIR:-/tmp}` and removes it. `java/run.sh` and `cpp/run.sh` need
only the compilers; `baseline/run.sh` needs `devmap` on `PATH` and reports its `--version` first.
Observed outputs were produced on 2026-10-29 with javac 21.0.13.0.3, Apple clang 21.0.0
(clang-2100.3.34.2) and `devmap 0.2.5 782b9f168833-dirty`.

## 8. The corpus for this lane, and the gap in the standard gate

**Finding (Fable amendment 1; not a [U]).** The standard lost-edge gate is the 13-repo corpus diff
(`LANE_RULES.md`: diff nodes, edges and coverage gaps; classify every lost edge; sample 20 added). It has
essentially no Java or C++ evidence:
- Java: **6 files**, all DevCouncil fixtures. [V for DevCouncil: `git ls-tree -r --name-only dbd0193a`
  gives 6 `.java`, 2 `.cpp`, 8 `.h` and no `.cc`/`.hpp`.]
- C++: **2 `.cpp` and 8 `.h`** in DevCouncil, **1 `.cpp`** in ojas, plus a few `.h`. [The ojas count and the
  "few `.h`" come from the coordinator's ruling; I did not recount the other twelve repos.]

A lane that fixes Java and C++ binding cannot be gated by it: a "no lost true edge" result there would
mean "nothing was measured". **This lane gates on the corpus below instead**, and the standard 13-repo
diff still runs, for its other languages (Kotlin movement must be zero, Q5).

### Pinned real corpora

Shallow clones (`git clone --depth 1`) made on 2026-10-29 into the session scratch directory, never into
the repository. Total on disk 22 MB, far under the 2 GB budget. File counts by `rg --files -uu -g '*.ext'`.

| Language | Repository | URL | Pin (HEAD sha, commit date) | Files | Why this one |
|---|---|---|---|---|---|
| Java | apache/commons-lang | `https://github.com/apache/commons-lang` | `5ebe419f3bffd4e451bcdf737dfe3d56871af821` (2026-10-28) | 630 `.java` (366 under `src/test`) | **Heavy `import static`, test-heavy:** 1196 `import static` lines in 302 files, all single-static, none on-demand (`rg '^import static'`). Exercises J-R2, J-R4 and the JUnit/hamcrest-style external static imports (B2) |
| Java | jhy/jsoup | `https://github.com/jhy/jsoup` | `0c508f17a52d294aa846f4cbca312b2e65e9f94f` (2026-10-23) | 216 `.java` (111 under `src/test`) | Library with nested and inherited types: 277 `import static` lines in 120 files, **67 static on-demand** (exercises J-R3, which commons-lang has none of), plus in-repo class hierarchies for J-R1 |
| C++ | fmtlib/fmt | `https://github.com/fmtlib/fmt` | `f87a75e15262614ce8aa0e6a0664df9d0823fb92` (2026-10-25) | 47 `.cc`, 26 `.h`, 0 `.cpp`/`.hpp` | Namespaces and usings: about 98 using-declaration lines, 23 `using namespace`, about 202 `namespace` openings (regex counts, rough). Not the Linux kernel. Small enough to classify every lost edge |

Pins are commit shas, so a re-run clones and checks out the sha; a tag or branch name is not a pin.
Both Java repos and fmt are third-party, read only, never modified; no file of them enters the repo.

### Second oracle: Orbit's fixture suites

`/Users/bharath/Code/upstream/orbit-knowledge-graph` at `3d379c25559768e3f167744db1de7aa087afa83b`
(origin `https://github.com/gitlabhq/orbit-knowledge-graph.git`; clean tree), under
`crates/integration-tests-codegraph/fixtures/{java,cpp}`:

| Suite | Files | Embedded source files (`- path:`) | Assertion cases (`- name:`) |
|---|---|---|---|
| `java/` | 17 YAML | 83 | 123 |
| `cpp/` | 7 YAML | 35 | 56 |

These are YAML specs (source embedded as text, Cypher assertions over a code graph), not checkouts; step 2
materialises each embedded file to a scratch directory and compares DevMap's edges with the asserted ones,
reading javac/javap and clang `-ast-dump` as arbiters where the two disagree. **They are a thin oracle for
exactly the shapes this lane changes:** the whole Java suite has one `import static`
(`java.util.Collections.emptyList`) and the C++ suite has **no** using-declaration or using-directive (its two
`using` lines are type aliases, `using uint32 = unsigned int;`). So they check general edge recall and
resolution; they do not stand in for the real corpora on static imports and usings, and a clean result there
is not evidence for J-R2/J-R3 or C-R1/C-R2.

### How the corpus is used

1. Release builds of base (`git archive dbd0193a`) and branch, `devmap --db <scratch> build --full` on
   `git archive` snapshots of each pinned checkout, `RAYON_NUM_THREADS=4`; both arms must report the same
   "failed to parse" count (else rerun). This is the `LANE_RULES.md` corpus-diff protocol.
2. Diff sorted nodes, edges and `generation_coverage_gaps`. **Every lost edge is classified by reading source,
   with javac/javap or clang `-ast-dump` as arbiter where the source is ambiguous** (the probes in this note
   show how: an `invokestatic` owner, a UsingShadow DeclRef). A lost true edge parks the slice (§6).
3. Sample at least 20 added edges per language and verify each in source and with the compiler.
4. Kotlin: the Kotlin files in the 13-repo diff must show zero movement (Q5).
5. The pinned corpora need the compiler to be runnable on them for arbitration only where cheap (commons-lang
   and jsoup need Maven dependencies to compile, so arbitration there is by source reading and `javap` on
   the pairs a probe can reduce, not by building the project); this limit is stated, not hidden.

---

## 9. Java slice: what was built, the review findings, and what it measured (revision 3, 2026-10-30)

**Scope after the cut.** Built: the Java route verdict (J-R1..J-R5, J-T1, Q1 and Q4). Not built, carried to a
separate card: C++ `using` and C# `using` (M2 side table, M3 namespace path, Q2), and the C++ rules of
section 2. Nothing in the resolver or extractor reads a C++ fact.

**What the verdict is.** A bare Java call reaches a method through the enclosing-type chain or a static
import, and a bare type name reaches a type through an import, the same package, an on-demand import or
`java.lang`. `Resolver::resolve_name` (the adopted JVM ranks) answers; the global-namesake rung is never
asked for a Java bare call or a Java type reference (`java_routes.rs`). Each answer is a binding or an
abstention whose reason names its shape and is counted in the unresolved ledger.

**Review findings and how each was settled** (each fix has a test that fails on the commit before it):
- **C2, qualified types lose their edge.** The extractor reduced `extends p.Base`, `p.Repo r;` and
  `new p.Repo()` to a bare name beside a `Type` leaf named `p`, so the verdict asked a bare-name question of
  the file's own package. Fix at the extractor, Java only: each package or outer-class segment of a
  `scoped_type_identifier` is recorded as a `TypeQualifier` reference (extract schema 98, additive; no new
  field). The resolver reads the written spelling from those (`jvm_tables::qualified_types`), never from byte
  adjacency (`Map<String,Repo>` and `implements A,B` have names one byte apart too). The spelling feeds
  `resolve_name`'s qualified rank, the inherited-member walk (`extends p.Base` now reaches `Base`'s methods),
  and the constructor route. A class used as a qualifier (`Outer` of `Outer.Inner`) is still a use and keeps
  its `References` edge; a package segment names no declaration and is not a failed attribution.
- **C3 and N5, the evidence tier of a bind.** Labels were the first static star of the file, or any on-demand
  import. `Resolver::java_route_of` now reads the rank that answered, in `resolve_ranks` order (enclosing chain,
  explicit import, same package, star import): `ReceiverType` for the chain, `ImportScoped` with the path of
  the import that supplied it, `SamePackage` for a same-package type.
- **N4.** A Java type or heritage reference the verdict declines carries the verdict's reason into the ledger
  row instead of the generic "no resolution rung matched".
- **Rank 7.** A bare `java.lang` spelling in a file that declares a type-parameter list is not claimed for the
  JDK: `claims_java_lang` is the one owner of that rule, and the reason says "possibly a type parameter".
- **J-T1.** The Java route never reaches the global rung, so the record/constructor collapse in
  `global_candidates` had no Java caller and is deleted with its table. Evidence: DevMap `impact` of
  `global_candidates` names one call site (`resolve_pass`, bare calls, after the Java route) with
  `walk_incomplete` (gap `cstyle-global-candidates-self-receiver` recorded), `rg -uu java_records` finds only
  the deleted lines, and the record fixtures pass without it. The extractor's `JAVA_RECORD_SIGNATURE` stays
  (it is output). main's `new_of_a_class_with_a_written_constructor_binds_once` is un-ignored. Two fixtures
  encoded the old answer: a record test imported `a.*` while declaring `package p`, and the plain-class test
  asserted no edge for a class and its constructor counted as two declarations.
- **Java nested classes.** The Kotlin `inner` doubt (V9) does not apply to Java: a nested class binds the
  methods of its outer classes whether it is `static` or not, in a program that compiles.
- **Nested-class heritage (found by the corpus diff).** The heritage reference names its declaring type by
  simple name (`f.java::Builder`) while a nested class symbol is `f.java::At.Builder`, and two nested classes
  can share a simple name, so every nested class lost its supertypes in the JVM tables. A Java heritage
  reference is now attributed to the innermost type of that name whose span holds its clause.
- **Local classes.** A class declared in a method and used by its bare name there binds to that class.

**M1, the static-import member in `imported_names` (decision: document, not a new encoding).** Fable's ruling
asked to prefer the existing field, and a new field would touch every `ExtractedImport` literal in the
workspace and every vendored copy. What it costs an older reader, from reading the pre-lane resolver
(`index.rs` named-import binder; **inferred from code, not run against an old binary**): an old reader sees
`imported_names = ["m"]` on `import static a.B.m` and enters the generic named-import binder for a Java file.
That binder resolves `module_specifier` (`a.B`) through `resolve_import_path` and, when it finds a file
declaring `m`, binds `m` to that file as `ImportScoped`; otherwise it files `m` under the file's
unresolved-import evidence for module `a.B`. It is the same meaning `from a.B import m` has, so the common
effect is a bind or an external classification that is right. The exposure is the stem rung (B9): where
`a.B` stem-binds to another file whose name matches, the old reader can bind `m` there. `["*"]` on
`import static a.B.*` is read as `STAR_IMPORT` of `a.B`, which is also the right meaning. An old reader
reading a new payload therefore cannot be misled about *which* member is imported; at worst it keeps
today's B9 stem-bind. A **new reader reading an old payload** fails closed: an `import static` with empty
`imported_names` abstains with the reason "an import static that carries no member (an extraction from
before extract-v98 M1)". The v98 sweep card carries both sentences.

**What this slice does not do.** `Foo<A,B>`-style names that no import or package states stay abstentions. A
bare method call whose class chain has an outside supertype (`implements Iterable<T>`) still abstains: the
outside type may declare an overload (Fable Q1). That rule costs true edges; section 9.1 counts them.

### 9.1 Measured (base = main `080ef6e4`, branch = the lane head; release builds, `RAYON_NUM_THREADS=4`)

Pins: commons-lang `5ebe419f`, jsoup `0c508f17` (section 8). Kotlin movement: the 13-repo set's two Kotlin
carriers, GitPulse (34 `.kt`) and the DevCouncil snapshot (41 `.kt`, 6 `.java`), show **0 lost, 0 added edges and
an identical ledger**; orbit-knowledge-graph (6 `.java`) loses 0 and gains 1. "Failed to parse" counts are
equal in both arms of every run (commons-lang 1/1, jsoup 0/0). Edge identity here is (source, target, kind),
so a relabelled edge is not counted.

| corpus | edges base | edges branch | lost | added | unexplained ledger rows base -> branch |
|---|---|---|---|---|---|
| commons-lang | 39583 | 41900 | 56 | 2373 | 7017 -> 2406 |
| jsoup | 27549 | 30258 | 107 | 2816 | 920 -> 226 |

**Ledger diff:** rows moved from explained to unexplained (by file, name and class): **0** in all five
corpora. New unexplained rows are sites where main had an *edge* and the verdict abstains (commons-lang 19,
jsoup 82, mostly `Class` in files that declare a type-parameter list, where `claims_java_lang` fails closed).

**The lost edges, classified by reading source (verified unless marked).**
- Main's edge was false (19 lost `Imports` edges: the import path is a nested class, not the stem-bound
  file, checked for every one; 14 commons-lang references to `function/FailableX` or `builder/Builder` where
  the file imports `Functions.FailableX` or `AppendableJoiner.Builder`, and the branch now binds those; 44
  jsoup references to explicitly imported external classes `org.w3c.dom.*`, `java.util.regex.*`,
  `java.util.stream.Collector`, `com.google.re2j.*`; 31 `Class`/`Character` that are `java.lang`; 5 enum
  constants named like JDK exceptions; 1 `Object.wait()`). Fixed on this slice by design (Q4, Q5).
- **True edges still lost, by cause.** commons-lang about 12, jsoup about 24 of roughly 70,000 Java edges.
  - Fable Q1: a bare call whose class chain has a supertype outside the index (`implements Iterable<T>`)
    abstains: commons-lang 5, jsoup 10 (`Element.appendChild` to `Node.reparentChild`). Attributed by the
    ledger reason ("supertype outside the index"); I read two of them in source, not all fifteen.
  - `Tag.SelfClose` in `HtmlParserTest` (jsoup 12): main bound `Tag` through the stem of
    `import static org.jsoup.parser.Token.Tag.MaxAttributes`, which happens to be the right class (same
    package). A bare `Name` that is a class used as a static receiver is not resolved for Java at all.
  - Qualified types the adjacency of `TypeQualifier` references cannot spell: `AAClass<String>.BBClass`
    (generic scope) and `Range.@Nullable Spans` (annotation between the dot and the name): commons-lang 4,
    jsoup 2. An exact spelling needs the extractor to carry it (not built).
  - An inherited member type reached through an anonymous subclass (`new EventListenerSupport<>(..) { ..
    new ProxyInvocationHandler(..) }`): commons-lang 2; a member of a local class (`Local.Inner$Name`): 1.
  - Unverified: jsoup `W3CDomTest` to `Node` (1; imports `org.w3c.dom.Node`, so probably main-false).
- The stop condition of section 6 ("a lost true edge parks the slice, no count waiver") is therefore **met**
  by these residuals; the owner decides whether Q1 and the exotic spellings are acceptable cost.

**Perf (instructions retired, `commons-lang` snapshot, interleaved min-of-5, one build per arm):** base
54,555,904,302, branch 55,380,981,686: +1.5 percent, inside the 5 percent ceiling; one build per arm cannot
resolve a gate under 1 percent (build-layout noise), so this is not a pass of the 2.5 percent target.

---

## 10. Adversarial round `b604f138`, normative fixes, and un-park criteria (Revision 4 — Java `ft-fdc07640`)

After revision 3 (`771cfdda`), an adversarial round (`b604f138`, `rust/devmap-resolve/tests/attack_cstyle_java.rs`,
preserved at `refs/backup/2026-11-11/keep/ft-fdc07640-cstyle-java-route`) tested 42 javac-grounded properties
(JLS 6.4.1 shadowing, 6.5 name reclassification, 7.5 imports, 15.12.1 method search) against `771cfdda` and
compared every failure with `main` (`080ef6e4`). Combined with the lost true edges of §9.1, both pre-stated
stop conditions of §6 fired (3 BLOCKs, exceeding the 2-BLOCK ceiling, and ~36 lost true edges across
`commons-lang` and `jsoup`). The Java slice stays **parked** until every item in §10.2–§10.4 is closed.

### 10.1 Full inventory of `attack_cstyle_java.rs` (`b604f138`, 42 tests) [V]

**30 passing pins on `771cfdda`** (must remain green on any rebased un-park branch):

| Category | Count | Exact test names |
|---|---|---|
| Shadowing & precedence | 3 | `shadow_single_type_import_beats_same_package_and_on_demand`, `shadow_same_package_beats_on_demand_with_an_unrelated_single_import`, `shadow_single_type_import_beats_java_lang` |
| Static imports & enclosing/outer chains | 7 | `static_outer_class_method_beats_a_static_import_from_a_nested_class`, `static_outer_inherited_method_beats_a_static_import_from_a_nested_class`, `nested_class_inherited_method_beats_the_outer_same_file_method`, `static_two_on_demand_sources_one_inherited_are_ambiguous`, `static_two_on_demand_sources_are_ambiguous_in_either_order`, `static_two_on_demand_sources_of_one_inherited_member_bind_it`, `static_import_beats_a_same_file_sibling_class_namesake` |
| Nested types | 4 | `nested_outer_inner_from_another_package_by_every_spelling`, `nested_inner_class_shadows_top_level_and_imported_namesakes`, `nested_interface_member_type_through_implementing_class_and_subclass`, `nested_sibling_nested_type_beats_same_package_namesake` |
| Qualifiers | 4 | `qualifier_fully_qualified_call_never_binds_a_namesake`, `qualifier_variable_named_like_a_package_is_not_the_package`, `qualifier_class_obscures_package_of_the_same_name`, `qualifier_generic_argument_of_the_same_simple_name_is_not_the_outer_spelling` |
| Constructors | 5 | `ctor_new_of_a_record_class_and_class_with_constructor_each_bind`, `ctor_anonymous_subclass_and_diamond_bind_the_class`, `ctor_method_reference_reaches_the_class`, `ctor_qualified_new_never_binds_the_same_package_namesake`, `ctor_this_and_super_invocations_bind_nothing_wrong` |
| Fresh payload & Kotlin non-regression | 4 | `fresh_payload_qualified_types_bind_as_written`, `old_payload_static_import_fails_closed_beside_a_fresh_file`, `kotlin_use_of_java_types_and_bare_calls_is_unchanged`, `kotlin_over_qualified_java_hierarchy_snapshot` |
| Ledger, budget & synthetic call guards | 3 | `ledger_every_abstaining_bare_call_shape_is_counted_with_its_reason`, `budget_a_capped_name_resolves_only_through_its_route`, `a_synthetic_bare_call_named_like_a_class_is_not_a_constructor` |

**12 ignored tests exposing defects on `771cfdda`** (3 BLOCKs, 5 FIXes, 1 lane-introduced NIT, 3 pre-existing unchanged NITs):

| Severity | Test name (`attack_cstyle_java.rs`) | Defect observed on `771cfdda` vs `main` (`080ef6e4`) |
|---|---|---|
| **BLOCK 1** | `old_payload_qualified_supertype_never_binds_the_same_package_namesake` (L808) | **Fail-open on pre-`TypeQualifier` payload**: an old cached payload (qualifier segments stored as plain `Type`, served unchanged when schema version did not bump) binds `extends p.Base` to same-package `q.Base` at `SamePackage 1.00`, and inherited calls follow `q.Base.inherited`. `main` bound nothing. |
| **BLOCK 2** | `old_payload_qualified_type_and_new_never_bind_the_same_package_namesake` (L825) | **Fail-open on pre-`TypeQualifier` payload**: the same cache-identity gap binds `a.Repo r;` and `new a.Repo()` to same-package `q.Repo` at `SamePackage 1.00`. `main` bound nothing. |
| **BLOCK 3** | `ledger_an_unbound_class_qualifier_keeps_its_row` (L931) | **Silent ledger drop**: an unbound class qualifier (`Map` of `Map.Entry<String, String>` under `import java.util.Map;`) produces neither an edge nor a ledger row because `resolve_all` drops every unbound `TypeQualifier`, not only package segments. `main` kept the row. |
| **FIX 1** | `shadow_external_supertype_member_type_beats_same_package_class` (L207) | **Confidence upgrade of wrong edge**: a member type inherited from an external supertype (`class Worker extends Thread { State s; }`) loses to a same-package `q.State`; `main` had the wrong edge at `0.90 UniqueGlobal`, `771cfdda` raises it to `1.00 SamePackage`. |
| **FIX 2** | `generics_class_type_parameter_shadows_same_package_class` (L225) | **Confidence upgrade of wrong edge**: a class type parameter (`class Box<Node> { Node item; }`) binds same-package `q.Node` at `1.00 SamePackage` (`main` had `0.90 UniqueGlobal`); `FILE_DECLARES_TYPE_PARAMETERS` only gated `java.lang`. |
| **FIX 3** | `generics_method_type_parameter_shadows_same_package_class` (L237) | **Confidence upgrade of wrong edge**: a method type parameter (`<Node> void f(Node n)`) binds same-package `q.Node` at `1.00 SamePackage` (`main` had `0.90 UniqueGlobal`). |
| **FIX 4** | `qualifier_constructor_argument_of_the_same_simple_name_is_not_the_outer_spelling` (L624) | **New wrong edge**: the constructor route reads the written spelling from the entire `object_creation_expression` span, so `new Box((a.Box) o)` and `new Box(new a.Box())` fabricate `Calls -> a.Box` (`ImportScoped 1.00`) and lose `q.Box`. `main` bound nothing. |
| **FIX 5** | `anon_subclass_calls_a_method_inherited_from_its_in_repo_superclass` (L787) | **New lost true edge**: a bare call inside an anonymous subclass (`new Base() { void run() { helper(); } }`) to a method inherited from its in-repo superclass abstains with `no route`. `main` bound it at `UniqueGlobal`. |
| **Lane NIT 1** | `ledger_java_lang_refusal_reason_is_true` (L1022) | **False refusal reason**: a `java.lang` spelling (`Process`) refused only because another package declares `a.Process` reports `"possibly a type parameter (this file declares a type-parameter list)"` even in a file with no type parameters. (`771cfdda` fixes `main`'s wrong `0.90` edge; only the ledger reason string is false.) |
| **Pre-existing NIT 1** | `shadow_inherited_member_type_beats_single_type_import` (L180) | Pre-existing unchanged: an earlier import rung binds a single-type import before rank 3 checks inherited member types (identical `ImportScoped 1.00` on `main`). |
| **Pre-existing NIT 2** | `generics_type_parameter_shadows_single_type_import` (L253) | Pre-existing unchanged: a type parameter sharing the name of an explicit single-type import binds the import at `ImportScoped 1.00` on `main` and `771cfdda` alike. |
| **Pre-existing NIT 3** | `ledger_one_written_qualified_type_is_one_row` (L946) | Pre-existing unchanged: the extractor emits a `Type` reference for both the generic span and the leaf of `Map.Entry<..>`, yielding 2 ledger rows on `main` and `771cfdda` alike. |

### 10.2 Normative design rules closing every BLOCK, FIX, and lane NIT

Every rule below is mandatory before un-parking `ft-fdc07640` (and `attack_cstyle_java.rs`'s 3 BLOCKs, 5 FIXes, and 1 lane NIT MUST be un-ignored and green):

1. **Fail-closed rule for payloads without `TypeQualifier` (closes BLOCK 1 & BLOCK 2):**
   - **Schema/cache isolation:** Landing Java `TypeQualifier` (`7d456917` rebased onto `main`) MUST bump `EXTRACTION_SCHEMA_VERSION` (past Track A's `103`) and `RESOLUTION_REUSE_EPOCH` (past Track A's `6`), so normal incremental stores re-extract Java files rather than serving pre-`TypeQualifier` payloads.
   - **Defense-in-depth fail-closed reader:** Even if an old/synthetic extraction reaches the resolver without `TypeQualifier` emission (e.g. direct unit-test `Extraction` or restored snapshot), the resolver MUST detect pre-`TypeQualifier` payloads: either via an additive serde-default payload capability marker (e.g. a flag bit on `Extraction` set whenever the Java `TypeQualifier` extractor ran) or, whenever a Java `Type`/`Heritage`/`Constructor` reference is immediately preceded by a plain `Type` leaf at `prev.span.end_byte + 1 == ref.span.start_byte` (byte-adjacent `p.Base` / `a.Repo`) in a payload lacking the capability bit, **abstain** with `"java: qualified type in pre-TypeQualifier extraction"` rather than falling through to `SamePackage 1.00`.

2. **Unbound class-qualifier ledger-row rule (closes BLOCK 3):**
   - `resolve_all` MUST NOT blanket-drop every unbound `ReferenceKind::TypeQualifier`.
   - Separate **package segments** from **class qualifiers**:
     - If a `TypeQualifier` segment is the *leading* segment of a qualified type and matches an explicit import (`import java.util.Map;`), a same-package class, an enclosing/nested class, or a `java.lang` type (i.e. JLS 6.5 classifies the leftmost segment as a *TypeName*, not a *PackageName*), and no in-repo edge was emitted, it MUST emit a ledger row (`External` for an external import / `java.lang`, or `Unresolved` with reason).
     - Only segments proven to be package-prefix components (`com`, `example`, `org.apache...`, where no type route claims the prefix) are suppressed as non-symbol package names.

3. **Ledger gate disappeared-row invariant (new corpus-diff gate rule):**
   - The corpus-diff protocol (§8, §9.1) previously checked only `explained -> unexplained` ledger regressions, which missed BLOCK 3 because `Map` vanished from *both* edges and the ledger.
   - Every Track B corpus diff MUST also assert **0 disappeared ledger rows**: no `(source_file, callee_name, kind, site)` that had a ledger row on `base` may have **neither** an edge **nor** a ledger row on `branch`, unless the disappearance is explicitly accounted for as a proven package-prefix segment (enumerated and audited).

4. **Type-parameter scope rule (closes FIX 2, FIX 3, and lane NIT 1):**
   - Replace the file-wide boolean `FILE_DECLARES_TYPE_PARAMETERS` sentinel with **scoped type-parameter names** extracted from Java `type_parameters` clauses on class, interface, record, enum, constructor, and method declarations (stored in a sorted, capped serde-default side table keyed by `(enclosing_symbol_or_span, param_name)`).
   - At any Java `Type` reference inside a scope where `name` is a declared type parameter (own method/constructor or enclosing type chain), `resolve_name` MUST shadow both same-package types and `java.lang` (and explicit single-type imports where JLS 6.4.1 applies, also addressing pre-existing NIT 2) and classify the site cleanly rather than binding `q.Node` at `SamePackage 1.00`.
   - Split the `java.lang` refusal reason so `ledger_java_lang_refusal_reason_is_true` reports the actual cause: `"java: in-scope type parameter shadows java.lang"` only when an in-scope type parameter matches `name`, versus `"java: java.lang name has an in-repo namesake in another package"` when `jvm_source_declares` refused it in a file with no matching type parameter.

5. **External-supertype member-type rule (closes FIX 1):**
   - When resolving a bare Java `Type` reference inside a class whose enclosing-type heritage chain reaches an external/unindexed supertype (e.g. `class Worker extends Thread`), an inherited member type (`Thread.State`) outranks same-package types (`q.State`) per JLS 6.5.5.2.
   - If no explicit import or enclosing/in-repo supertype declares `name`, and an external supertype is present on the enclosing chain, the resolver MUST **abstain** (`"java: external supertype may declare member type"`), never emit `SamePackage 1.00`.

6. **Constructor qualifier span rule (closes FIX 4):**
   - The constructor route in `java_routes.rs` / `jvm_tables::qualified_types` MUST collect `TypeQualifier` segments strictly inside the constructed type's own span (the `type` child of `object_creation_expression`, strictly before `(`), **never** over the entire `object_creation_expression` span containing argument expressions such as `(a.Box) o` or `new a.Box()`.

7. **Anonymous subclass heritage (closes FIX 5):**
   - Record the superclass/interface of an `object_creation_expression` carrying a `class_body` (anonymous subclass `new Base() { ... }`) as heritage for the anonymous scope so bare calls and member-type references inside its body walk `Base`'s in-repo members (closing FIX 5 and the 2 anonymous-subclass lost edges in `commons-lang`).

### 10.3 Complete lost-true-edge breakdown (§9.1) & un-park decision table

Revision 3 measured **~12 lost true edges in `commons-lang`** and **~24 in `jsoup`** out of ~70,000 Java edges
(while adding 2,373 + 2,816 edges and cutting unexplained ledger rows from 7,017→2,406 and 920→226).
Because §6's stop condition has no automatic count waiver, each bucket below is assigned either **fix before
un-park** or **explicit owner waiver required**:

| Bucket | `commons-lang` | `jsoup` | Cause | Un-park disposition |
|---|---:|---:|---|---|
| **Q1 external-supertype bare-call abstention** | 5 | 10 | Class implements/extends an external type (e.g. `implements Iterable<T>`): bare call `Element.appendChild` -> `Node.reparentChild` abstains because the external type may declare an overload. | **Owner ruling required**: either (a) accept precision-first abstention as an explicit owner waiver on Q1, OR (b) adopt `main`'s `jvm_bare_member_is_provable` (`b9e26ee7`, `implicit_receiver.rs:203-240`) so a unique in-repo inherited class member still binds when the external base is only an interface (still abstaining when an external *superclass* could shadow an interface default). |
| **Static-receiver bare class name (`Tag.SelfClose`)** | 0 | 12 | `HtmlParserTest` writes `Tag.SelfClose`; `main` bound `Tag` accidentally via stem-bind of `import static ...Token.Tag.MaxAttributes`, while `771cfdda` did not resolve bare Java class names used as static receivers. | **Fix before un-park**: route bare Java static-receiver `Name`/receiver identifiers through `resolve_name` in the Type namespace (same package + imports + enclosing types). |
| **Generic / annotated qualified types** | 4 | 2 | `AAClass<String>.BBClass` and `Range.@Nullable Spans`: byte adjacency between `TypeQualifier` leaves breaks across `<...>` and `@Annotation`. | **Fix before un-park** (or explicit owner waiver if deferred): record normalized qualifier chain from the AST `scoped_type_identifier` rather than reconstructing from byte adjacency (also cleanly eliminates the byte-adjacency fragility behind FIX 4). |
| **Anonymous subclass inherited member & local class member** | 3 (2 anon + 1 `Local.Inner$Name`) | 0 | `new EventListenerSupport<>(..) { .. new ProxyInvocationHandler(..) }` (2) and local class member (1). | **Fix before un-park**: anonymous subclass heritage (rule 7 above closes the 2 anon cases + FIX 5); local-class nested member (1 case: track local class body scope or document as accepted residual). |
| **Unverified single edge** | 0 | 1 | `W3CDomTest` -> `Node` (file imports `org.w3c.dom.Node`, likely `main`-false). | **Verify in source before un-park** (expected `main`-false, reducing jsoup true losses to 23). |

### 10.4 Un-park gate checklist for `ft-fdc07640`

Before `ft-fdc07640` may merge to `main`:
1. Rebase `refs/backup/2026-11-11/keep/ft-fdc07640-cstyle-java-route` (`771cfdda` + `b604f138`) onto post-Track-A `main` (reconciling `LangFamily::Java`, `jvm_bare_member_is_provable`, and schema `103` / epoch `6`).
2. Implement all 7 normative rules of §10.2; un-ignore and pass all 3 BLOCKs, 5 FIXes, and 1 lane NIT in `attack_cstyle_java.rs` (39/42 green, leaving at most the 3 pre-existing unchanged NITs explicitly documented).
3. Close or obtain signed owner waivers for every lost-true-edge bucket in §10.3.
4. Run a **fresh adversarial round** on the rebased branch closing with **0 BLOCKs**.
5. Re-run the pinned Java corpus diff (`commons-lang` `5ebe419f`, `jsoup` `0c508f17`) plus the 16-repo local diff: verify **0 Kotlin movement**, **0 explained→unexplained ledger regressions**, **0 disappeared ledger rows** (§10.2 rule 3), and **0 unwaived lost true edges**.
6. Bump `EXTRACTION_SCHEMA_VERSION` and `RESOLUTION_REUSE_EPOCH` with owner sign-off, updating `protocols/schema-versions/v1.json` and carrying downstream Waylode/GitPulse, Manvi, and Jarvis pins.

---

## 11. C++ `using` (`ft-b9d21ab4`, M2 + M3) readiness & C# `using` deferral (Revision 4)

### 11.1 C++ `using` design & alignment with Track A (`ft-b9d21ab4`)

Sections 2, 3, 4, and 6 remain the binding compiler-probed design for C++ bare-name lookup (Apple clang 21 probes `C0`–`C11b` under `docs/devmap/design/probes/cstyle-import-using/cpp/`). Revision 4 updates the implementation seam for post-Track-A `main`:

- **M2 — C++ `using` side table on `Extraction` (Fable Q2 & Q3):**
  - Sorted, capped, serde-default side table on `Extraction` (never `ExtractedImport`, avoiding bogus `Imports` edges and stem-binds).
  - Records, per `using_declaration` / `using_directive` (and `namespace_alias_definition` if modelled): kind (`Declaration` vs `Directive`), qualified target namespace/symbol (`ext::trimx`, `mylib::trimx`, `ext`), imported member name (for `Declaration`), and enclosing lexical scope byte span (`start_byte..end_byte`) so block-scope `using` (`C7`) and inner-scope hiding (`C5`, `C8`) are bounded to their enclosing block/namespace/class.
  - Because `devmap-store` serializes `Extraction::for_durable_store()` via `serde_json` (`file_payloads.extraction_json`, `extraction_cache.payload_json`, and stacked deltas), an additive `#[serde(default, skip_serializing_if = "Vec::is_empty")]` side table round-trips through the store with **zero SQLite schema migration**.
- **M3 — C++ namespace path side table (Fable Q2) — aligned with Track A Sub-card 6:**
  - Track A Sub-card 6 already walks enclosing `namespace_definition` nodes in `devmap-extract/src/treesitter/cfamily.rs` to disambiguate colliding C++ declarations (`namespace a { int init(); } namespace b { int init(); }`).
  - M3 MUST reuse that single namespace-walker as the canonical owner of every C++ symbol's written namespace path (`""` for global, `"mylib"`, `"a::b"`, anonymous/inline marker), keyed by `(qualified_name, span.start_byte)`, so M2 `using mylib::trimx` (`b4`/`C2`) binds `mylib`'s symbol while `using ext::trimx` (`b2`/`C1`/`C1b`) never binds `mylib::trimx`.
- **Fail-closed `Unmodelled` ledger accounting & exact reasons (Fable amendment 3 & Q3):**
  - A C++ extraction written before M2/M3 existed (missing the M2 capability/version marker) MUST be read as **`Unmodelled`** (never as "this file has zero usings"), falling back to today's global rung unchanged.
  - Every verdict in §3 emits explicit, countable ledger reasons when no edge is emitted:
    - `External(qualified)` (`using ext::trimx;`): `UnresolvedClass::External { module: "ext::trimx" }`, reason `"cpp: using-declaration names external namespace \"ext\""` (never binds an in-repo namesake in another namespace).
    - `Ambiguous` (`using namespace ext;` with an in-repo namesake, or two competing namespaces `C4`/`C6`): `AmbiguousGlobal` (listing in-repo candidates) or `Unresolved`, reason `"cpp: using-directive on unindexed namespace \"ext\" may supply it"` / `"cpp: ambiguous between using-directive and enclosing/global declaration"`.
    - `Unmodelled` (no `using` evidence for `N`, or pre-M2 payload): global rung runs unchanged to protect ADL (`b5`/`C9`) and transitive includes (`b6`/`C11`); `Unmodelled` is a binding rule, not a TODO.
    - Residuals documented as out-of-scope (never guessed): **M4** include-borne `using` in headers (`C10`), **M5** argument-type ADL (`C9b` abstains when an explicit external `using` names `N`).

### 11.2 C++ `using` validation & schema carry rules

- **Schema & epoch carry:** Landing M2 + M3 requires bumping `EXTRACTION_SCHEMA_VERSION` (past Track A's `103`) and `RESOLUTION_REUSE_EPOCH` (past Track A's `6`), updating `protocols/schema-versions/v1.json`, and executing the owner-gated downstream carry sweep (Waylode/GitPulse `vendor-crates.mjs` + `check:vendor-schema`, Manvi `scripts/module-pins.txt`, Jarvis `upstream.lock.json`).
- **Corpus gate:** Measure on pinned `fmtlib/fmt` (`f87a75e15262614ce8aa0e6a0664df9d0823fb92`, §8) plus local `mlx` (`f8aaf49`, 223 `.cpp` / 239 `.h`) and the 16-repo local diff: classify every lost edge against clang `-ast-dump`, verify 0 lost true edges (except explicitly counted `C9b` ADL-over-external-`using` abstentions), 0 disappeared ledger rows, and a fresh adversarial round with 0 BLOCKs.

### 11.3 C# `using` (`ft-b9d21ab4` C# slice — implemented)

- **Status: Implemented** in `devmap-extract` (`langimports/csharp.rs`, `model.rs`, `languages.rs`) and `devmap-resolve` (`resolver/csharp_using.rs`), strictly scoped to `LangFamily::CSharp` (zero impact on `CStyle`, `Java`, or `Kotlin`).
- **Extraction (`langimports/csharp.rs`, `Capability::Imports` enabled for `"csharp"`):**
  - Extracts all four `using_directive` forms into both `Extraction::imports` and the serde-default `Extraction::csharp_usings` side table:
    - `using Foo.Bar;` (`CSharpUsingKind::Namespace`)
    - `using Alias = Foo.Bar;` / `using Alias = Foo.Bar.Target;` (`CSharpUsingKind::Alias`, storing `alias` and normalizing `global::` / generic args)
    - `using static Foo.Bar.Util;` (`CSharpUsingKind::Static`)
    - `global using ...;` (`is_global: true`)
  - Collects both block `namespace_declaration` (including nested `namespace A { namespace B { ... } }` -> `"A.B"`) and C# 10 `file_scoped_namespace_declaration` (`namespace Foo.Bar;`) into `Extraction::csharp_namespace_scopes`, and stamps `Extraction::csharp_using_extracted = true` (capped cleanly if per-file limits are hit).
- **Resolver rules (`resolver/csharp_using.rs`):**
  1. **External `using static Ext.Util;`**: blocks `UniqueGlobal 0.9` binding to an unrelated in-repo namesake and records `UnresolvedClass::External { module: "Ext.Util" }` with an exact ledger reason naming the external static target.
  2. **In-repo `using static MyNs.Util;`**: resolves bare static calls to `MyNs.Util.<fn>` via `Resolution::ImportScoped` after `SameFile` / `ImplicitReceiver` (enclosing and inherited class members hide `using static`). Abstains as `Unresolved` (blocking `UniqueGlobal`) when two in-scope `using static` types both supply the member.
  3. **In-repo `using MyNs;` + enclosing namespace preference**: resolves bare types, heritage, constructors, and `Type.Member()` qualified calls in C# scope order (innermost enclosing namespace chain outward to global `""`, then active `using Ns;` directives), disambiguating same-named types across namespaces and abstaining on ambiguity.
  4. **`using Alias = MyNs.Target;`**: resolves `Alias.<member>()`, `new Alias()`, `Alias` type/heritage references, and namespace-alias prefixes (`using N = MyNs; new N.Target();` / `N.Target.M()`) via `Resolution::ImportScoped`. External alias targets record `UnresolvedClass::External` and block `UniqueGlobal 0.9`.
  5. **`global using` & pre-extraction payloads (`!ext.csharp_using_extracted`)**: fail closed cleanly to `Unmodelled` (`Resolution::Unresolved` with exact ledger reasons naming `global using` or pre-extraction payload) rather than fabricating `UniqueGlobal 0.9`.
