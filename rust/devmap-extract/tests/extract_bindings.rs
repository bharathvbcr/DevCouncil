//! Extract-bindings hardening (schema v48+; identity includes attribution semantics).
//!
//! Declared types and simple initializers ride on `LocalBinding`; Go field
//! types become Type references with `assigned_to`; Python `isinstance` /
//! `except` keep Type/Name references; `self.field` stays a Name with
//! `receiver_expr` (no separate FieldAccess); Svelte runes are call sites.

use devmap_extract::extract_file;
use devmap_extract::model::{LocalBinding, ReferenceKind};

#[test]
fn extraction_schema_version_tracks_binding_and_ruleguard() {
    assert_eq!(
        devmap_extract::cache::EXTRACTION_SCHEMA_VERSION,
        "156",
        "v154 is v153 and main's v149 together (Rust macro field reads, struct-pattern field references, format-string captures, repr(C) and serde field markers, cfg(test) module annotations, let-else bindings and C object-like macro bodies); v153 is main's v148 (Swift container and function types no longer type a parameter, `[_]` arrays, Python `self.field: T` receiver slots, framework route roots and config plugins) together with the recovered-ports line's v148 to v151 (Rust union items, access modes of destructuring and loop targets); v151 withdraws the declared type of a C# local declared with two types in sibling blocks and withholds HttpClientCallSite.url like a literal; v146 extracts Rust tuple-struct positional fields (\"0\", \"1\", ...) from ordered_field_declaration_list on struct_item nodes (skipping enum_variant tuple fields); v145 classifies JS/TS $constructor(...) / *.$constructor(...) factory bindings as callable Function declarations; v144 populates Extraction::dynamic_dispatch in pyfacts.rs for Python getattr(receiver, name)(...) sites; v143 adds Extraction::structural_shapes (factory return shapes, local initializers, structural type aliases, JSX context providers) and destructured call local initializers; v142 populates LocalBinding.element_of for Rust loops and iterator closures over struct fields/chains and extends Rust iterator extraction to Rayon par_iter/par_iter_mut/into_par_iter (pull request #672, stamped 138 on its branch); v141 records TypeScript object type alias property_signature members as Field symbols, FieldType entries and JS_ELEMENT_SLOT element bindings (pull request #667); v140 extracts Svelte 5 rune generic type arguments ($state<T>, $state.raw<T>, $derived<T>), unwraps transparent Svelte 5 rune initializers ($state, $state.raw, $derived, untrack), extracts general property types from typed $props() destructuring, and populates LocalBinding.element_of for Svelte {{#each}} item bindings; v139 routes standalone HTML <script> blocks through embedded JS/TS/TSX extraction and synthesizes static local <script src> imports; v138 skips bare in-scope Rust generic type parameters in Type references and param_type_bindings and stops adding Rust type parameters to value scope_locals; v137 extends Rust binder typing to primitives, slices/arrays, direct vec!/format!/string literals, and preserves std/core/alloc prefixes on associated-call hints (pull request #609, stamped 136 on its branch); v136 guards name_is_shadowed_by_local on receiver_expr.is_none() so qualified member reads and writes are not dropped when a local shares the member name (pull request #604), makes local shadowing receiver-aware, adds member-access receiver extraction for Java field_access, C/C++ field_expression (argument/field), and C# member_access_expression, and tracks Python typed_parameter bindings in scope_locals (pull request #607), and extends JS/TS/Svelte extraction with JS_ELEMENT_SLOT collection element types and LocalBinding.element_of for for..of loops, array/set callbacks, and indexed reads (pull request #608); v135 extends JS/TS extraction to bind array_type, container generics, predefined_type primitives, class field annotations/initializers, and literal initializers ([], '', /.../) (pull request #587, stamped 134 on its branch); v134 adds Extraction::svelte_store_payloads for Svelte store payload types (pull request #586, unstamped on its branch); v133 adds GoFacts::member_sites for non-call Go selector_expression sites; v132 stops Rust pattern constructors (`Some(x)`, `Ok(v)`, tuple-struct and struct patterns) on a binding wrapper's `type` field being recorded as local bindings (pull request #575, unstamped on its branch); v131 records intermediate lowercase Rust scoped-path module segments as `TypeQualifier` with no `assigned_to` (pull request #572, stamped 127 on its branch); v130 normalizes Rust postfix `?` try-expression call receivers to the inner expression plus a `?` marker (pull request #571, unstamped on its branch); v129 adds AST-level `ExtractedSymbol::is_test_scoped` tagging for test files, Rust #[cfg(test)] items and test-harness entry points (stamped 124 on its branch); v128 makes bare assignment targets language-aware for explicit-declaration languages and Python global/nonlocal scopes and fixes Swift target writes and Go/C-family compound assignment AccessMode classification (stamped 124 on its branch); v127 filters test paths, comments, strings, and Rust #[cfg(test)]/#[test] items from route extraction and adds deterministic hyper route extraction (stamped 124 on its branch); v126 extracts Java 8+ `method_reference` expressions and `super.m()` / `Interface.super.m()` calls (unbumped on its branch); v125 extends `ReceiverChain` with typed `steps` (`Root`, `Field`, `MethodCall`, `Constructor`) across Java, C#, Kotlin, Dart, PHP, and Ruby (stamped 119 on its branch); v124 adds optional C++ template facts (`cpp_template_fn_facts`, `cpp_call_type_args`) and C++ RAII/brace constructor extraction (stamped 119 on its branch); v123 extends manifest-based `ModulePrivateScope` wiring annotations to Python (`pyproject.toml` application manifests), C/C++ (`CMakeLists.txt` executables) and C# (`.csproj` Exe/WinExe), recognizing `CMakeLists.txt` and `*.csproj` as config manifests (stamped 119 on its branch); v122 adds durable cross-language seam facts (`process_invocations`, `go_binary_hints`, `embedded_assets`, `http_client_calls`; stamped 119 on its branch); v121 adds dedicated Rust/Go/TS/Python `Field` symbols, retains private module-level `Variable` bindings and tags structural field metadata for liveness exemptions (stamped 110 on its branch); v120 isolates declaration bodies for `body_signature`, switches to structure-preserving AST hashing with shingle MinHash sketches and extracts sub-function `clone_blocks` (stamped 110 on its branch); v119 enables tree-sitter call extraction for Terraform (`hcl` function calls and static `module` sources), Protobuf (`rpc` message references) and PowerShell (commands and method invocations), linking `tree-sitter-proto` and `tree-sitter-powershell` (stamped 110 on its branch); v118 adds PHP namespace facts for the corpus-wide namespace index (`Extraction::php_uses`, `Extraction::php_namespace_scopes`, `ExtractedSymbol::php_namespace`, `dirname(__DIR__)` requires as `../` specifiers, callable-scoped promoted-parameter Type refs; unbumped on its branch); v117 repairs PHP extraction alongside Composer manifest discovery (`__DIR__` and `dirname(__FILE__)` requires as `./`-relative specifiers, grouped `use` prefixes and aliases, PHP simple and promoted constructor parameter field types with namespaced `qualified_name` types; unbumped on its branch); v116 adds optional structured receiver chain metadata (`ExtractedCall::receiver_chain`) distinguishing value field chains from type/namespace qualifiers in Java and C# and records Ruby `@field = Type.new` instance-variable constructor assignments (stamped 110 on its branch); v115 adds the C# project-scoped compilation model (`.csproj` discovery, `csharp_project_root`, C# field/property/parameter/local/foreach/declaration_pattern bindings, `langdecl/csharp.rs` enclosing symbol routing, and C# `method_declaration` written return types; stamped 110 on its branch); v114 adds structured Swift typealiases, Swift property-read assignment bindings and closure element_of links, Kotlin general lambda spans, Kotlin callee type-parameter/lambda-parameter/Class<T>/expression-body facts; v113 populates Extraction::py_facts (pyfacts::collect) with local alias rebinding, attribute-read assigned_to links, pytest fixtures with parametrize overrides, and tuple-unpack/return shapes; v112 preserves full Rust path qualifiers on `impl path::Trait for Type` heritage references (`receiver_expr`) and emits consistent full-path `TypeQualifier` records across Rust parameter, field, return, and local type positions, bumping `RUST_MACRO_FACTS_VERSION` to 3; v111 excludes Python import_statement and import_from_statement identifiers from collect_non_symbol_locals while keeping Python delete_statement, match case_pattern, and import+global rebindings as locals; v110 adds dedicated Makefile and .github/workflows/*.y(a)ml declaration scanners (`buildfiles.rs`) so unchanged workflow YAML cached at v109 is re-extracted; v109 is tree-sitter-rust 0.24.2 (from 0.23.3, ABI 14 -> 15): `&raw` borrowing a variable named `raw` and Rust 2024 `unsafe extern {{ .. }}` blocks parse natively, so their same-width repairs are gone; v108 adds the ojas/tessl audit fixes: Metal entry points after a semicolon-less line, Rust `Arc`/`Rc`/`Box` field types as their operand, `Weak<T>` upgrade facts and binder hints, the holding wrapper of a field, parameter or local (`held_by`), and `x.clone()` binder hints; v107 adds the Rust lane (stamped 103 on its branch): Rust `method_impls` and `cfg_attr_spans` split from `cfg_spans` in `RustScopeFacts`; v106 adds the C-family lane (stamped 103 on its branch): conditional C->C++ `.h` re-parse, `.C` C++ routing, `typedef`/`using` Struct symbols, `tu_private_statics`, C-family type-vs-callable and `#if` copy ID disambiguation, C++ namespace IDs, ObjC `-`/`+` & category IDs, and `.mm` C++ member recovery; v105 is the TypeScript scope changes; v104 is both lanes' v103 payloads together, under a number neither stamped: the L-Go lane's v103 is its extraction changes: a same-width repair for Go 1.26 `new(expr)` (tree-sitter-go 0.23 put the whole declaration in an ERROR region), a package-qualified Go embedding carrying its package as `receiver_expr`, a function-local `var t pkg.T` recorded as a `Type` reference with a `TypeQualifier` sibling, a route registered with `http.HandlerFunc(fn)` naming `fn`, and `ExtractedRoute::handler_inline` for a function-literal handler (with a handler named `funcX` no longer read as a literal), and the PathPolicy lane's v103 introduces PathPolicy, rule-set stamp, and consolidated is_test_path; v102 fixes Svelte 5 template parsing (`{{@attach}}`, `{{...props}}`, `{{#each (... as T[]) as x}}`), adds error-localized same-width repairs for TS/Rust/Shell grammar gaps, strips whitespace after Rust string line continuations, extracts factory-returned object methods and `export default {{ ... }}` methods with call attribution, and records module-level factory return shapes (`\"<factory>()\"`) including unmodified local factory spreads; v101 extracts a C function inside an ObjC `@implementation` as a free function, not a method of the class; v100 keeps a Python file's readable module-level `sys.path` entries and adds a file-wide veto row when a module-level insert's directory cannot be read; v99 closes the extract-v98 bundle: a v98 row may predate the side-table lanes and the Svelte, Vue, Kotlin, Java, Swift, SQL, Rust and Lean extractor changes made after the scaffold; v98 adds the `jvm_decls`, `package_scopes`, `local_extents`, `decl_gaps`, `recovered_decl_ranges` and `dynamic_dispatch` side tables (empty until each extractor lane fills one); v97 records a Swift member property (stored, computed, static, lazy, wrapped, protocol requirement) as a `Field` symbol and stops a Swift argument label or leading-dot member being a name reference; v96 adds `js_objects` (how a JS/TS module-scope const object is built and written); v95 stamps a Python `self.name = callee(..)` call reference with `assigned_to = \"self.name\"`; v94 marks a Python `from m import *` with the alias `*` and a JS/TS module-scope binding in `scope_locals` under the file's name; v93 integrates main's Swift receiver-typing payload (v90 on main: same-file `typealias`, parenthesised cast, tuple parameter member, own-method return and SwiftData fetch receivers, with scope-aware abstentions) on top of v92; v92 integrates the Rust, TypeScript/Go and Swift lanes (Swift type aliases are extractor output); v90 (ts/go lane) records a TypeScript interface method_signature as a Method symbol and a Go embedding as a Heritage reference; v90 (rust lane) records `macro_rules!` macros as Macro symbols their same-file invocations reference, blanket-impl type parameters, `?` From candidates and calls through a same-file const fn pointer; v89 types a Rust `dyn Trait` / `impl Trait` binding by its one named trait and records a literal Python `importlib.import_module` as a scoped module handle; v88 is the dead-policy lane's payload (function-local Rust impl keys, Kotlin callable-reference receivers on name references, Rust `fn main` outside `src/`, Rust restricted-visibility and SwiftPM executable-target scopes, indexed project.pbxproj, a qualified JS/TS base as one Heritage reference per segment); v87 records a Kotlin parameter, typed local and constructor property as a typed binding, a Kotlin/Java file's package header, Kotlin scope-function lambdas, callable references and written return types, Android manifests as config, and Ruby attributes and mixins as methods and heritage; v86 records Swift protocol requirements as symbols and scope-aware Swift locals; v85 records the implicit `__enter__` call of a Python `with Class(..)`; v84 binds Swift and Kotlin parameters and closure parameters as local bindings; v83 records the TypeScript workspace-package map and the member-qualified ids of class-field and object-literal members, and an `export default` as an export named `default`; v82 records a Go file's declarations, local scopes and call receivers as structured facts (`go_facts`), the input of the resolver's Go type evaluator; v81 records inline Rust modules, `Deref` targets, implicit operator/drop/from candidates, `generate_handler!` lists and `macro_rules!` expansions, and drops macro member names as references; v80 records which partial-parse error regions hold no name; v79 is both lanes' v78 payloads together, under a number neither stamped: the read-tools lane's v78 withholds a secret file's literal values, docstrings and string-made references; the dead-policy lane's v78 adds the dead-policy extractor fixes (cgo/linkname and Tauri entry points, TS ambient exemptions, destructuring defaults as uses, Swift custom-operator calls and standard-operator exemptions, Swift `Type.member` receivers); v77 adds macro-stamped C-family functions and EntryName references on top of v76; v76 is v73, v74 and the literal half of v75 together, because extraction-recall and metal-kernels both stamped 75 on different payloads; v75 records string literals and the uses of a Rust module-level const; v74 binds the names a CommonJS `require` declares; v73 references the type a Rust struct literal constructs (`Name {{ .. }}`, `Self {{ .. }}`); v72 adds the MCP-parity lane's v67 (route middleware and Go routes); v71 adds the resolver-precision lane's v67 (Rust function headers, Rust locals typed from their own binders, a Go `var w T`); v70 merges v68 and v69 under a number neither lane stamped; v69 records each callable's written return type and binds a single-name Go var/const spec's initializer; v68 stops a JSX tag, a C# member access, an annotation, an attribute or a preprocessor test from binding a local, and binds wrapped callbacks (`useCallback(() => …)`, `memo`, `forwardRef`) as functions; v66 emits every Python module-scope binding, multi-name Go specs, destructured TS/JS names and type aliases, reads import names off the tree, and stops a module binding shadowing its module-level reads; v65 references the scope of `T::m` and records the calls inside a function-like macro body; v64 stops filing a C++ template callee or template type use as a local binding and annotates a Python function decorated with a parameter of its enclosing callable; v63 records in-function Python `sys.path` inserts as scoped vetoes; v62 records Python `sys.path` entries; v61 reads Python path constants and parameterised path loaders; v60 records a Go file's unexported field and interface-method names, the veto for the unexported-selector rung; v59 records a Python module loaded by file path as a `path_load` import; v58 records a shell `source` as a glob import and a `build.rs`'s `cargo:rerun-if-changed=` paths as dynamic references, and stops emitting a Go struct-literal field key as a name reference, on top of v57's object-literal method exemption, v56's Rust `pub use` exports, v55's inline-module `super` receiver, v54's declared-field types, v53's receiver-prefix reduction and v52's duplicate-callee drop, while retaining v48 bindings, v49 ruleguard wiring, v50 attribution fixes and v51 captured-receiver classifications"
    );
}

#[test]
fn rust_typed_let_local_binding_carries_declared_type() {
    let extraction = extract_file(
        "lib.rs",
        r#"
pub struct Engine;
impl Engine {
    pub fn tick(&self) {}
    pub fn new() -> Self { Self }
}
pub fn typed_let() {
    let x: Engine = Engine::new();
    x.tick();
}
"#,
    );
    let binding = extraction
        .local_bindings
        .iter()
        .find(|b| b.name == "x")
        .unwrap_or_else(|| {
            panic!(
                "expected LocalBinding for x: {:?}",
                extraction.local_bindings
            )
        });
    assert_eq!(
        binding.declared_type.as_deref(),
        Some("Engine"),
        "typed let must carry declared_type: {binding:?}"
    );
    assert_eq!(
        binding.initializer.as_deref(),
        Some("Engine::new"),
        "Engine::new() is a simple initializer shape: {binding:?}"
    );
}

#[test]
fn go_field_declaration_emits_type_reference_with_assigned_to() {
    let extraction = extract_file(
        "priority.go",
        r#"
package verify
type Priority int
func (p Priority) valid() bool { return p >= 0 }
type Worker struct {
	Priority Priority
}
func (w Worker) Check() bool {
	return w.Priority.valid()
}
"#,
    );
    let field_type = extraction.references.iter().find(|r| {
        r.kind == ReferenceKind::Type
            && r.name == "Priority"
            && r.assigned_to.as_deref() == Some("Priority")
    });
    assert!(
        field_type.is_some(),
        "Go struct field must emit Type with assigned_to=field name: {:?}",
        extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Type)
            .map(|r| (&r.name, &r.assigned_to, &r.enclosing_symbol))
            .collect::<Vec<_>>()
    );
    // Use of `w` (receiver) should carry declared_type Worker when present.
    if let Some(w) = extraction.local_bindings.iter().find(|b| b.name == "w") {
        assert_eq!(
            w.declared_type.as_deref(),
            Some("Worker"),
            "method receiver binding should carry declared_type: {w:?}"
        );
    }
}

#[test]
fn python_isinstance_and_except_reference_the_type_name() {
    let extraction = extract_file(
        "hidden_test.py",
        r#"
from patch import PatchError, ProtocolError

def check(value):
    if isinstance(value, ProtocolError):
        return False
    try:
        raise PatchError("boom")
    except PatchError:
        return True
"#,
    );
    let names: Vec<&str> = extraction
        .references
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert!(
        names.contains(&"ProtocolError"),
        "isinstance second arg must be a reference: {names:?}"
    );
    assert!(
        names.contains(&"PatchError"),
        "except type must be a reference: {names:?}"
    );
    let isinstance_type = extraction.references.iter().find(|r| {
        r.name == "ProtocolError" && matches!(r.kind, ReferenceKind::Type | ReferenceKind::Name)
    });
    assert!(
        isinstance_type.is_some(),
        "ProtocolError must be Type or Name: {:?}",
        extraction
            .references
            .iter()
            .filter(|r| r.name == "ProtocolError")
            .map(|r| r.kind)
            .collect::<Vec<_>>()
    );
}

#[test]
fn self_field_read_is_name_with_receiver_not_dropped() {
    let extraction = extract_file(
        "holder.rs",
        r#"
pub struct Engine;
impl Engine { pub fn tick(&self) {} }
pub struct Holder { engine: Engine }
impl Holder {
    pub fn go(&self) {
        let _ = &self.engine;
        self.engine.tick();
    }
}
"#,
    );
    let field_read = extraction.references.iter().find(|r| {
        r.name == "engine"
            && r.kind == ReferenceKind::Name
            && r.receiver_expr.as_deref() == Some("self")
    });
    assert!(
        field_read.is_some(),
        "self.engine must remain Name+receiver_expr (FieldAccess not required): {:?}",
        extraction
            .references
            .iter()
            .filter(|r| r.name == "engine")
            .map(|r| (&r.kind, &r.receiver_expr))
            .collect::<Vec<_>>()
    );
    assert!(
        !extraction
            .references
            .iter()
            .any(|r| matches!(format!("{:?}", r.kind).as_str(), "FieldAccess")),
        "FieldAccess is not part of the schema; Name+receiver_expr covers self.field"
    );
}

#[test]
fn svelte_runes_are_extracted_as_calls() {
    let extraction = extract_file(
        "Counter.svelte",
        r#"
<script>
  let count = $state(0);
  let doubled = $derived(count * 2);
  function bump() {
    count += 1;
  }
  $effect(() => {
    console.log(count);
  });
</script>
<button onclick={bump}>{doubled}</button>
"#,
    );
    let callees: Vec<&str> = extraction
        .calls
        .iter()
        .map(|c| c.callee_name.as_str())
        .collect();
    for rune in ["$state", "$derived", "$effect"] {
        assert!(
            callees.contains(&rune)
                || extraction.references.iter().any(|r| r.name == rune
                    && matches!(
                        r.kind,
                        ReferenceKind::Call | ReferenceKind::Name | ReferenceKind::Constructor
                    )),
            "{rune} must appear as a Call/Name reference for HostGlobal classification: \
             calls={callees:?} refs={:?}",
            extraction
                .references
                .iter()
                .map(|r| (&r.name, r.kind))
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn typescript_typed_param_and_factory_initializer() {
    let extraction = extract_file(
        "f.ts",
        r#"
class Client { go() {} }
function factory() { return new Client(); }
function use() {
  const x = factory();
  x.go();
}
function typed(p: Client) {
  p.go();
}
"#,
    );
    let x = extraction
        .local_bindings
        .iter()
        .find(|b| b.name == "x")
        .unwrap_or_else(|| panic!("binding for x: {:?}", extraction.local_bindings));
    assert_eq!(
        x.initializer.as_deref(),
        Some("factory"),
        "const x = factory() should record factory as initializer: {x:?}"
    );
    let p = extraction
        .local_bindings
        .iter()
        .find(|b| b.name == "p")
        .unwrap_or_else(|| panic!("binding for p: {:?}", extraction.local_bindings));
    assert_eq!(
        p.declared_type.as_deref(),
        Some("Client"),
        "typed param should carry declared_type: {p:?}"
    );
}

/// Compile-time shape check so Ord/Eq stay coherent with the new optional fields.
#[test]
fn local_binding_optional_fields_serialize_when_set() {
    let binding = LocalBinding {
        start_byte: 10,
        name: "x".into(),
        scope: Some("f.rs::typed_let".into()),
        declared_type: Some("Engine".into()),
        initializer: Some("Engine::new".into()),
        held_by: Some("Arc".into()),
        element_of: None,
        lambda_param_of: None,
        dom_type: None,
        holds: None,
    };
    let json = serde_json::to_value(&binding).expect("serialize");
    assert_eq!(json["declared_type"], "Engine");
    assert_eq!(json["initializer"], "Engine::new");
    assert_eq!(json["held_by"], "Arc");
    let sparse = LocalBinding {
        start_byte: 1,
        name: "y".into(),
        scope: None,
        declared_type: None,
        initializer: None,
        held_by: None,
        element_of: None,
        lambda_param_of: None,
        dom_type: None,
        holds: None,
    };
    let sparse_json = serde_json::to_value(&sparse).expect("serialize");
    assert!(sparse_json.get("declared_type").is_none());
    assert!(sparse_json.get("initializer").is_none());
    assert!(sparse_json.get("held_by").is_none());
    // A payload written before the field existed still reads.
    let old: LocalBinding = serde_json::from_str(r#"{"start_byte":1,"name":"y","scope":null}"#)
        .expect("a binding without held_by deserializes");
    assert_eq!(old.held_by, None);
}

#[test]
fn rust_trait_object_and_opaque_parameters_are_typed_by_their_one_trait() {
    let extraction = extract_file(
        "lib.rs",
        r#"
pub trait Render { fn render(&self) -> u8; }
pub fn by_ref(a: &dyn Render) -> u8 { a.render() }
pub fn boxed(b: Box<dyn Render>) -> u8 { b.render() }
pub fn opaque(c: impl Render) -> u8 { c.render() }
pub fn send(d: &(dyn Render + Send)) -> u8 { d.render() }
pub fn two(e: impl Render + Clone) -> u8 { e.render() }
"#,
    );
    let typed = |param: &str| -> Vec<String> {
        extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Type && r.assigned_to.as_deref() == Some(param))
            .map(|r| r.name.clone())
            .collect()
    };
    assert_eq!(typed("a"), ["Render"], "&dyn Render");
    assert_eq!(typed("b"), ["Render"], "Box<dyn Render>");
    assert_eq!(typed("c"), ["Render"], "impl Render");
    // A bound list is not one trait: neither `+ Send` nor `+ Clone` is read
    // as naming its first member.
    assert!(typed("d").is_empty(), "{:?}", typed("d"));
    assert!(typed("e").is_empty(), "{:?}", typed("e"));
}

/// A closure parameter is bound whether or not it is written `mut`: in
/// tree-sitter-rust `mut s` is a `mut_pattern` whose first named child is the
/// `mutable_specifier`, not the identifier, so a binder test that reads only
/// the first named child never sees the name. The control (`|s|`) proves the
/// fixture reaches the closure-parameter hint at all.
#[test]
fn rust_mut_closure_parameter_is_bound_like_a_plain_one() {
    let source = r#"
pub struct Engine;
impl Engine { pub fn tick(&self) {} }
pub fn apply(f: impl Fn(Engine)) {}
pub fn caller() {
    apply(|s| s.tick());
    apply(|mut s| s.tick());
}
"#;
    let extraction = extract_file("lib.rs", source);
    let hint_at = |needle: &str| -> Option<String> {
        let closure = source.find(needle).expect("fixture spells the closure");
        let mut bindings: Vec<&LocalBinding> = extraction
            .local_bindings
            .iter()
            .filter(|b| b.name == "s" && b.start_byte > closure)
            .collect();
        bindings.sort_by_key(|b| b.start_byte);
        bindings.first().and_then(|b| b.initializer.clone())
    };
    assert_eq!(
        hint_at("|s|").as_deref(),
        Some("|apply|0|0"),
        "control: {:?}",
        extraction.local_bindings
    );
    assert_eq!(
        hint_at("|mut s|").as_deref(),
        Some("|apply|0|0"),
        "`mut s` must bind like `s`: {:?}",
        extraction.local_bindings
    );
}

/// A Swift `if let task = task(from: i)` binds `task` after its initializer, so
/// the call inside the initializer names the method, not the new local; the
/// uses after it are the local's. `guard let session = s, session > 0` binds
/// `session` for the condition after the comma.
#[test]
fn a_swift_binding_is_not_a_local_in_its_own_initializer() {
    let source = "final class D {\n    func task(from i: Int) -> Int? { i }\n    func go(_ i: Int) {\n        if let task = task(from: i) { _ = task }\n    }\n    func check(_ s: Int?) {\n        guard let session = s, session > 0 else { return }\n    }\n}\n";
    let extraction = extract_file("a.swift", source);
    let at = |name: &str, start: usize| {
        extraction
            .local_bindings
            .iter()
            .any(|b| b.name == name && b.start_byte == start)
    };
    let call = source
        .find("task(from: i) {")
        .expect("the initializer's call");
    let later_use = source.find("_ = task").expect("the use") + "_ = ".len();
    assert!(
        !at("task", call),
        "the call in the initializer names the method: {:?}",
        extraction.local_bindings
    );
    assert!(
        at("task", later_use),
        "a use after the binding is the local: {:?}",
        extraction.local_bindings
    );
    let test = source
        .find("session > 0")
        .expect("the condition after the binding");
    assert!(
        at("session", test),
        "a plain test after a binding sees the new local: {:?}",
        extraction.local_bindings
    );
}

/// The local-binding rows a Swift file states for `name`, by start byte.
fn swift_rows(source: &str, name: &str) -> Vec<usize> {
    extract_file("a.swift", source)
        .local_bindings
        .iter()
        .filter(|binding| binding.name == name)
        .map(|binding| binding.start_byte)
        .collect()
}

/// A name a tuple pattern binds is no `LocalBinding`. Main emitted none, so the
/// resolver keeps its own reading of the name: `b.text` below is typed by the
/// one member `text` that `Bookmark` declares. A row would turn the name into an
/// untyped local and drop that edge.
#[test]
fn a_swift_for_loop_tuple_binds_no_local_binding() {
    let source = "struct Bookmark { var text: String }\n\
         final class V {\n    func f(_ bookmarks: [Bookmark]) {\n\
         \x20       for (i, b) in bookmarks.enumerated() { _ = b.text; _ = i }\n    }\n}\n";
    for name in ["i", "b"] {
        assert_eq!(swift_rows(source, name), Vec::<usize>::new(), "`{name}`");
    }
    // A loop variable that is one plain name is still a local.
    let plain = "struct Bookmark { var text: String }\n\
         final class V {\n    func f(_ bookmarks: [Bookmark]) {\n\
         \x20       for b in bookmarks { _ = b.text }\n    }\n}\n";
    assert!(!swift_rows(plain, "b").is_empty());
}

/// `let (owner, item) = (owner, item)` reads the properties `owner` and `item`
/// on its right. The pattern binds no local, so both reads stay what they were.
#[test]
fn a_swift_tuple_destructure_binds_no_local_binding_and_its_initializer_reads_the_members() {
    let source = "final class A11y {\n    var owner: Int = 0\n    var item: Int = 0\n\
         \x20   func f() {\n        let (owner, item) = (owner, item)\n        _ = owner + item\n    }\n}\n";
    for name in ["owner", "item"] {
        assert_eq!(swift_rows(source, name), Vec::<usize>::new(), "`{name}`");
    }
    let nested = "struct Svc { func run() {} }\n\
         func pair() -> (Int, (Svc, Svc)) { (1, (Svc(), Svc())) }\n\
         final class H {\n    var c: Svc = Svc()\n\
         \x20   func go() {\n        let (a, (b, c)) = pair()\n        c.run()\n    }\n}\n";
    for name in ["a", "b", "c"] {
        assert_eq!(swift_rows(nested, name), Vec::<usize>::new(), "`{name}`");
    }
}

/// A tuple payload of a `case let` or `if case` binds no local either.
#[test]
fn a_swift_tuple_case_pattern_binds_no_local_binding() {
    let source = "enum Notice { case post(String, String, Int) }\n\
         final class R {\n    var body: String = \"\"\n\
         \x20   func f(_ n: Notice?, _ pair: (Int, Int)) {\n\
         \x20       switch n { case let .post(title, body, id)?: _ = (title, body, id)\n        default: break }\n\
         \x20       if case let (x, y) = pair { _ = (x, y) }\n\
         \x20       guard case let (p, q) = pair else { return }\n        _ = (p, q)\n    }\n}\n";
    for name in ["title", "body", "id", "x", "y", "p", "q"] {
        assert_eq!(swift_rows(source, name), Vec::<usize>::new(), "`{name}`");
    }
}

/// `let (a, b) = a.pair()` reads the `a` bound before it. The tuple's `a` is no
/// local, so the parameter is `a` both in the initializer and after the pattern.
#[test]
fn a_swift_tuple_destructure_leaves_the_parameter_it_names_as_it_was() {
    let source = "struct P { func pair() -> (Int, Int) { (1, 2) } }\n\
         final class D {\n    func go(_ a: P) {\n        let (a, b) = a.pair()\n        a.pair()\n    }\n}\n";
    let extraction = extract_file("a.swift", source);
    let rows: Vec<_> = extraction
        .local_bindings
        .iter()
        .filter(|binding| binding.name == "a")
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows
        .iter()
        .all(|binding| binding.declared_type.as_deref() == Some("P")));
}

/// `self.engine = Engine()` assigns a field, not a local, and the extractor
/// says so with the `self.` spelling no local can have. Only a call that is the
/// whole right-hand side is stamped: a wrapped, nested or conditional value is
/// not what the call returns.
#[test]
fn a_python_self_field_initializer_is_stamped_with_the_field_spelling() {
    let source = "class H:\n    def __init__(self):\n        self.a = Engine()\n        self.b = mod.make()\n        self.c = [Engine()]\n        self.d = wrap(Engine())\n        self.e = Engine() if x else None\n        local = Engine()\n        other.f = Engine()\n";
    let extraction = extract_file("h.py", source);
    let stamped = |line: &str| -> Vec<(String, Option<String>)> {
        let start = source.find(line).expect("line");
        let end = start + line.len();
        extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Call)
            .filter(|r| r.span.start_byte >= start && r.span.end_byte <= end)
            .map(|r| (r.name.clone(), r.assigned_to.clone()))
            .collect()
    };
    assert_eq!(
        stamped("self.a = Engine()"),
        vec![("Engine".to_string(), Some("self.a".to_string()))]
    );
    assert_eq!(
        stamped("self.b = mod.make()"),
        vec![("make".to_string(), Some("self.b".to_string()))]
    );
    // The outer call is the value; the argument is not.
    assert_eq!(
        stamped("self.d = wrap(Engine())"),
        vec![
            ("wrap".to_string(), Some("self.d".to_string())),
            ("Engine".to_string(), None)
        ]
    );
    for wrapped in ["self.c = [Engine()]", "self.e = Engine() if x else None"] {
        assert!(
            stamped(wrapped)
                .iter()
                .all(|(_, assigned)| assigned.as_deref().is_none_or(|a| !a.starts_with("self."))),
            "{wrapped}: {:?}",
            stamped(wrapped)
        );
    }
    assert_eq!(
        stamped("local = Engine()"),
        vec![("Engine".to_string(), Some("local".to_string()))]
    );
    assert!(
        stamped("other.f = Engine()")
            .iter()
            .all(|(_, assigned)| assigned.is_none()),
        "only `self` names a field of the enclosing class"
    );
}

/// What the callee names and which function writes it decide whether a
/// `self.x = ...()` types a field: a call of a call, a lambda, a subscript or a
/// static method's `self` parameter is not an instance's constructor call, and
/// a closure inside a method still writes the method's `self`.
#[test]
fn a_python_self_field_stamp_needs_a_named_callee_and_an_instance_method() {
    let source = "class H:\n    def a(self):\n        self.a = A()()\n    def b(self):\n        self.b = (lambda: A())()\n    def c(self):\n        self.c = fns[0]()\n    @staticmethod\n    def d(self):\n        self.d = A()\n    @classmethod\n    def e(self):\n        self.e = A()\n    def f(self):\n        def later():\n            self.f = A()\n    def g(self):\n        def later(self):\n            self.g = A()\n    def h(self):\n        self.h = pkg.mod.make()\n";
    let extraction = extract_file("h.py", source);
    let stamp = |line: &str| -> Vec<Option<String>> {
        let start = source.find(line).expect("line");
        let end = start + line.len();
        extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Call)
            .filter(|r| r.span.start_byte >= start && r.span.end_byte <= end)
            .map(|r| r.assigned_to.clone())
            .collect()
    };
    let typed = |line: &str| {
        stamp(line)
            .iter()
            .any(|assigned| assigned.as_deref().is_some_and(|a| a.starts_with("self.")))
    };
    assert!(!typed("self.a = A()()"), "call of a call");
    assert!(!typed("self.b = (lambda: A())()"), "lambda");
    assert!(!typed("self.c = fns[0]()"), "subscript callee");
    assert!(
        !typed("self.d = A()"),
        "static method's `self` is a parameter"
    );
    assert!(
        !typed("self.e = A()"),
        "classmethod's first parameter is the class"
    );
    assert!(typed("self.f = A()"), "a closure writes the method's self");
    assert!(
        !typed("self.g = A()"),
        "a nested function with its own `self`"
    );
    assert!(typed("self.h = pkg.mod.make()"), "a dotted callee");
}

/// A class header's keyword arguments configure the statement and are not
/// bases; a subscripted base is the base named by its value.
#[test]
fn a_python_class_header_names_only_its_positional_bases() {
    let source = "class C(Base, metaclass=Meta, flag=Other):\n    pass\n\nclass D(Gen[int], pkg.Mixin):\n    pass\n";
    let extraction = extract_file("c.py", source);
    let bases = |class: &str| -> Vec<String> {
        extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Heritage)
            .filter(|r| {
                r.enclosing_symbol
                    .as_deref()
                    .is_some_and(|s| s.ends_with(&format!("::{class}")))
            })
            .map(|r| r.name.clone())
            .collect()
    };
    assert_eq!(bases("C"), ["Base"]);
    // A dotted base is one reference per segment over one span: the member
    // first (the name the resolver reads the base's own name from), then the
    // qualifier from the root down.
    assert_eq!(bases("D"), ["Gen", "Mixin", "pkg"]);
    let deep = extract_file("e.py", "class E(a.b.C):\n    pass\n");
    let segments: Vec<String> = deep
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Heritage)
        .map(|r| r.name.clone())
        .collect();
    assert_eq!(segments, ["C", "a", "b"]);
}

/// No linked grammar emits an `async_function_definition` node: Python spells
/// `async def` as a `function_definition` with an anonymous `async` token, and
/// the other grammars' async forms are modifiers on their own function nodes.
/// This pins that an `async def` extracts exactly like a plain `def` at every
/// position (top level, method, nested, decorated), symbols and calls alike.
#[test]
fn a_python_async_def_extracts_like_a_def_at_every_position() {
    let shape = |source: &str| {
        let extraction = extract_file("a.py", source);
        let symbols: Vec<(String, String, Option<String>)> = extraction
            .symbols
            .iter()
            .map(|s| {
                (
                    s.qualified_name.clone(),
                    format!("{:?}", s.kind),
                    s.parent_symbol.clone(),
                )
            })
            .collect();
        let calls: Vec<(Option<String>, String)> = extraction
            .calls
            .iter()
            .map(|c| (c.caller_symbol.clone(), c.callee_name.clone()))
            .collect();
        (symbols, calls)
    };
    let template = [
        "import functools",
        "@functools.cache",
        "KW top():",
        "    helper()",
        "class Svc:",
        "    KW method(self):",
        "        self.step()",
        "    @staticmethod",
        "    KW decorated():",
        "        build()",
        "KW outer():",
        "    KW inner():",
        "        leaf()",
        "    inner()",
        "",
    ]
    .join("\n");
    let sync = template.replace("KW", "def");
    let asynchronous = template.replace("KW", "async def");
    let (sync_symbols, sync_calls) = shape(&sync);
    let (async_symbols, async_calls) = shape(&asynchronous);

    let names: Vec<&str> = async_symbols.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "a.py",
            "a.py::top",
            "a.py::Svc",
            "a.py::Svc.method",
            "a.py::Svc.decorated",
            "a.py::outer",
            "a.py::outer.inner",
        ]
    );
    for callee in ["helper", "step", "build", "leaf", "inner"] {
        assert!(
            async_calls.iter().any(|c| c.1 == callee && c.0.is_some()),
            "{callee} lost its caller: {async_calls:?}"
        );
    }
    assert_eq!(sync_symbols, async_symbols, "async def must extract as def");
    assert_eq!(
        sync_calls, async_calls,
        "async def calls must attribute as def"
    );
}
