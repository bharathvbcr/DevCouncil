//! Every walk the resolver makes over a type graph or a chain of names ends on
//! a cycle, and a repository can write one in every language: a protocol that
//! refines itself, two classes that extend each other, a `Deref` that points
//! back, an embedded struct that embeds its embedder, a type that is its own
//! alias, a barrel that re-exports itself.
//!
//! Each case runs extraction and resolution on a thread with a small stack, so
//! a walk that recurses or loops without a bound kills this test process
//! instead of passing on a roomy main-thread stack, and asserts the resolver
//! returned rather than guessed.

use devmap_extract::extract_file;
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn resolve_on_a_small_stack(files: Vec<(&'static str, String)>) -> ResolutionResult {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let extractions: Vec<_> = files
                .iter()
                .map(|(path, source)| extract_file(path, source))
                .collect();
            let mut resolver = Resolver::new();
            resolver.index_extractions(&extractions);
            resolver.resolve_all(&extractions).unwrap()
        })
        .expect("spawn")
        .join()
        .expect("resolution must terminate without overflowing the stack")
}

/// Whether a call to `callee` was bound: the proof that giving up on a cycle did
/// not give up on the file around it.
fn binds(result: &ResolutionResult, callee: &str) -> bool {
    result
        .edges
        .iter()
        .any(|edge| edge.target_symbol.ends_with(callee) && edge.resolution.is_some())
}

fn terminates(path: &'static str, source: &str) -> ResolutionResult {
    resolve_on_a_small_stack(vec![(path, source.to_string())])
}

fn binds_nothing_to(result: &ResolutionResult, callee: &str) {
    let hits: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| edge.target_symbol.ends_with(callee) && edge.resolution.is_some())
        .filter(|edge| {
            matches!(
                edge.resolution.as_deref().map(|r| r.kind()),
                Some(devmap_resolve::model::ResolutionKind::ReceiverType)
            )
        })
        .collect();
    assert!(
        hits.is_empty(),
        "a cycle must not invent a target: {hits:?}"
    );
}

#[test]
fn a_swift_protocol_that_refines_itself_through_an_extension_terminates() {
    let result = terminates(
        "Sources/App/P.swift",
        "protocol P: P { func run() }\n\
         extension P: P { func extra() {} }\n\
         protocol Q: R { func q() }\nprotocol R: Q { func r() }\n\
         struct S: Q { func q() {} }\n\
         func use(p: P, s: S, q: Q) { p.run(); p.missing(); s.r(); q.nothing() }\n",
    );
    binds_nothing_to(&result, "missing");
}

#[test]
fn a_swift_typealias_loop_and_self_conformance_terminate() {
    terminates(
        "Sources/App/T.swift",
        "typealias A = B\ntypealias B = A\n\
         protocol Box { associatedtype Item: Box\n func open() -> Item }\n\
         struct S: Box { typealias Item = S\n func open() -> S { self } }\n\
         func use(a: A, s: S) { a.go(); s.open().open().open().go() }\n",
    );
}

#[test]
fn a_python_class_cycle_terminates() {
    let result = terminates(
        "m.py",
        "class A(B):\n    def f(self): pass\nclass B(A):\n    def g(self): pass\n\
         class C(C):\n    pass\n\
         def use(a: A, c: C):\n    a.nothing()\n    c.nothing()\n    a.g()\n",
    );
    binds_nothing_to(&result, "nothing");
}

#[test]
fn a_kotlin_supertype_cycle_terminates() {
    let result = terminates(
        "m.kt",
        "interface A : B { fun f() }\ninterface B : A { fun g() }\n\
         class C : A { fun h() { nothing(); f() } }\n\
         fun use(c: C) { c.nothing() }\n",
    );
    binds_nothing_to(&result, "nothing");
}

#[test]
fn a_java_inheritance_cycle_terminates() {
    let result = terminates(
        "A.java",
        "class A extends B { void f() {} }\nclass B extends A { void g() {} }\n\
         class U { void use(A a) { a.nothing(); } }\n",
    );
    binds_nothing_to(&result, "nothing");
}

#[test]
fn a_rust_deref_cycle_terminates() {
    let result = terminates(
        "lib.rs",
        "use std::ops::Deref;\nstruct A; struct B;\n\
         impl Deref for A { type Target = B; fn deref(&self) -> &B { loop {} } }\n\
         impl Deref for B { type Target = A; fn deref(&self) -> &A { loop {} } }\n\
         impl Deref for A { type Target = A; fn deref(&self) -> &A { self } }\n\
         fn use_it(a: A) { a.nothing(); }\n",
    );
    binds_nothing_to(&result, "nothing");
}

#[test]
fn a_go_embedding_and_type_cycle_terminates() {
    let result = terminates(
        "a.go",
        "package p\ntype A struct{ B }\ntype B struct{ A }\n\
         type T []T\ntype U *U\ntype V = W\ntype W = V\n\
         type I interface{ J }\ntype J interface{ I }\n\
         func use(a A, t T, u U, v V, i I) {\n a.Nothing()\n t[0][0][0].Nothing()\n \
         (*u).Nothing()\n v.Nothing()\n i.Nothing()\n x := x\n x.Nothing()\n}\n",
    );
    binds_nothing_to(&result, "Nothing");
}

#[test]
fn a_typescript_reexport_cycle_and_self_barrel_terminate() {
    terminates(
        "a.ts",
        "export * from './a';\nexport { x } from './a';\nexport { y } from './b';\n",
    );
    resolve_on_a_small_stack(vec![
        (
            "a.ts",
            "export * from './b';\nexport { y } from './b';\n".into(),
        ),
        (
            "b.ts",
            "export * from './a';\nexport { y } from './a';\n".into(),
        ),
        ("c.ts", "import { y } from './a';\ny();\n".into()),
    ]);
}

/// The extractor's own walks, on a tree as deep as a hostile file can make it.
#[test]
fn a_kotlin_scope_function_nest_a_thousand_deep_terminates() {
    let depth = 1000;
    let mut source = String::from("fun f(x: Door) {\n");
    for _ in 0..depth {
        source.push_str("x.apply {\n");
    }
    source.push_str("open()\n");
    for _ in 0..depth {
        source.push_str("}\n");
    }
    source.push_str("}\n");
    terminates("m.kt", &source);
}

#[test]
fn a_swift_scope_nest_a_thousand_deep_terminates() {
    let depth = 1000;
    let mut source = String::from("func f(xs: [Door]) {\n");
    for i in 0..depth {
        source.push_str(&format!("for x{i} in xs {{\n"));
    }
    source.push_str("x0.open()\n");
    for _ in 0..depth {
        source.push_str("}\n");
    }
    source.push_str("}\n");
    terminates("a.swift", &source);
}

// A value whose type is asked of itself. Every one of these is code that
// compiles (or runs) and was found in a public repository, or is one step from
// it; each used to recurse until the stack ended, whatever its size.

#[test]
fn a_rust_local_rebound_to_a_clone_of_itself_terminates() {
    let result = terminates(
        "src/lib.rs",
        "struct Engine { inner: Box<Engine> }\n\
         impl Engine { fn tick(&self) {} fn next(&self) -> Option<Engine> { None } }\n\
         fn rebound(inner: &Engine) { let inner = inner.inner.clone(); inner.nothing();\n \
         { let inner = inner.inner.clone(); inner.nothing(); } }\n\
         fn unbound() { let y = y.clone(); y.nothing(); let z = z.a.b.clone(); z.nothing(); }\n\
         fn mutual() { let a = b.x.clone(); let b = a.x.clone(); a.nothing(); b.nothing(); }\n\
         fn tried() -> Option<()> { let v = v.next()?; v.nothing(); let w = w.a.next()?.b; w.nothing(); None }\n\
         fn looped() { for x in x { x.nothing(); } for a in b { for b in a { b.nothing(); } } }\n\
         fn plain(engine: Engine) { engine.tick(); }\n",
    );
    binds_nothing_to(&result, "nothing");
    assert!(binds(&result, "tick"));
}

#[test]
fn typescript_and_javascript_values_made_from_each_other_terminate() {
    let source = "class Engine { tick() {} }\n\
         const a = b.make();\nconst b = a.make();\nconst c = c.make();\nconst d = d();\n\
         const g = h().k();\nconst h = g().k();\n\
         var AP = AP.prototype;\nvar f = f.bind(f);\n\
         class K { x = this.y.a(); y = this.x.b(); a() { return this.b(); } b() { return this.a(); }\n \
         use() { this.x.nothing(); this.y.nothing(); this.a().b().nothing(); } }\n\
         function use() { a.nothing(); b.nothing(); c.nothing(); d.nothing(); g.nothing();\n \
         AP.x.nothing(); f.nothing(); const z = z.make(); z.nothing(); const { q } = q(); q.nothing(); }\n\
         function plain() { const engine = new Engine(); engine.tick(); }\n";
    for path in ["a.ts", "a.tsx", "a.js"] {
        let result = terminates(path, source);
        binds_nothing_to(&result, "nothing");
        assert!(binds(&result, "tick"), "{path}");
    }
    resolve_on_a_small_stack(vec![
        (
            "a.ts",
            "import { b } from './b';\nexport const a = b.make();\n\
             export const o = { p: b, q() { return o.q(); } };\na.go(); o.p.go(); o.q().go();\n"
                .into(),
        ),
        (
            "b.ts",
            "import { a, o } from './a';\nexport const b = a.make();\n\
             export const p = o.p;\nb.go(); p.go();\n"
                .into(),
        ),
    ]);
}

#[test]
fn python_values_made_from_each_other_terminate() {
    let result = terminates(
        "m.py",
        "class Engine:\n    def tick(self): pass\n\
         a = b.make()\nb = a.make()\nc = c.make()\nd = d()\ne = e().x()\n\
         class K:\n    x = x.make()\n    def f(self):\n        self.y = self.y.make()\n        \
         self.y.nothing()\n        z = z.make()\n        z.nothing()\n        \
         with z as z:\n            z.nothing()\n\
         def use():\n    a.nothing(); b.nothing(); c.nothing(); d.nothing(); e.nothing()\n\
         def plain():\n    engine = Engine()\n    engine.tick()\n",
    );
    binds_nothing_to(&result, "nothing");
    assert!(binds(&result, "tick"));
    resolve_on_a_small_stack(vec![
        ("p/__init__.py", String::new()),
        ("p/a.py", "from .b import b\na = b.make()\na.go()\n".into()),
        ("p/b.py", "from .a import a\nb = a.make()\nb.go()\n".into()),
    ]);
}

#[test]
fn go_package_variables_made_from_each_other_terminate() {
    let result = terminates(
        "a.go",
        "package p\ntype Engine struct{}\nfunc (e Engine) Tick() {}\n\
         var a = b\nvar b = a\nvar c = c\nvar d = d.X\nvar e = e.F()\nvar f = f[0]\n\
         var g = append(g, 1)\nvar engine = Engine{}\n\
         func use() { a.Nothing(); b.Nothing(); c.Nothing(); d.Nothing(); e.Nothing(); \
         f.Nothing(); g.Nothing(); engine.Tick() }\n",
    );
    binds_nothing_to(&result, "Nothing");
    assert!(binds(&result, "Tick"));
}

#[test]
fn go_defined_types_that_define_each_other_terminate() {
    let result = terminates(
        "a.go",
        "package p\ntype Engine struct{}\nfunc (e Engine) Tick() {}\n\
         type A B\ntype B A\ntype P *P\ntype Engines []Engine\ntype Fleet Engines\n\
         func use(a A, p P, fleet Fleet) { a[0].Nothing(); for _, v := range a { v.Nothing() }\n \
         p[0].Nothing(); for x := range p { x.Nothing() }\n fleet[0].Tick() }\n",
    );
    binds_nothing_to(&result, "Nothing");
    // A defined type of a defined type still reads through to the slice.
    assert!(binds(&result, "Tick"));
}

/// Each type is twice the one before, so a depth bound alone still builds 2^24
/// nodes for one receiver.
#[test]
fn a_go_type_that_doubles_at_every_level_is_not_built() {
    let mut source = String::from(
        "package p\ntype Engine struct{}\nfunc (e Engine) Tick() {}\n\
         type V = map[V]V\ntype F = func(F, F, F) (F, F, F)\ntype T0 = int\n\
         type Box[T any] struct{ Value T }\nfunc (b Box[T]) Pair() Box[map[T]T] { return nil }\n",
    );
    for i in 0..40 {
        source.push_str(&format!("type T{} = map[T{i}]T{i}\n", i + 1));
    }
    source.push_str(&format!(
        "func use(v V, f F, t T40, b Box[int], e Engine) {{ v.Nothing(); f.Nothing(); t.Nothing()\n \
         b{}.Nothing(); e.Tick() }}\n",
        ".Pair()".repeat(40)
    ));
    let started = std::time::Instant::now();
    let result = terminates("a.go", &source);
    binds_nothing_to(&result, "Nothing");
    assert!(binds(&result, "Tick"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "took {:?}",
        started.elapsed()
    );
}

/// No cycle at all: each value is made from the one before.
#[test]
fn a_long_chain_of_values_terminates() {
    const LINKS: usize = 100;
    let chain = |head: &str, link: &dyn Fn(usize) -> String, tail: &str| {
        let mut source = String::from(head);
        for i in 0..LINKS {
            source.push_str(&link(i));
        }
        source.push_str(tail);
        source
    };
    terminates(
        "a.ts",
        &chain(
            "class A { make(): A { return this } }\nconst a0 = new A();\n",
            &|i| format!("const a{} = a{i}.make();\n", i + 1),
            &format!("a{LINKS}.make();\n"),
        ),
    );
    terminates(
        "m.py",
        &chain(
            "class A:\n    def make(self) -> 'A': ...\na0 = A()\n",
            &|i| format!("a{} = a{i}.make()\n", i + 1),
            &format!("a{LINKS}.make()\n"),
        ),
    );
    terminates(
        "a.go",
        &chain(
            "package p\ntype A struct{}\nfunc (a A) Make() A { return a }\nvar a0 = A{}\n",
            // Parentheses and calls, so each link is also a deep expression.
            &|i| format!("var a{} = a{i}{}\n", i + 1, ".Make()".repeat(9)),
            &format!("func use() {{ a{LINKS}.Make() }}\n"),
        ),
    );
    terminates(
        "src/lib.rs",
        &chain(
            "struct A;\nimpl A { fn make(&self) -> A { A } }\nfn f(a0: A) {\n",
            &|i| format!("let a{} = a{i}.b.c.d.e.f.g.h.clone();\n", i + 1),
            &format!("a{LINKS}.make(); }}\n"),
        ),
    );
}

/// Every value has several ways to be typed, and each leads to the others. A
/// guard that only refuses the open question tries every order of the rest.
#[test]
fn values_that_all_depend_on_each_other_do_not_take_exponential_time() {
    let n = 60;
    let at = |i: usize| i % n;
    let mut ts = String::new();
    let mut py = String::new();
    let mut rs = String::from("fn f() {\n");
    let mut go = String::from("package p\n");
    for i in 0..n {
        let (a, b, c) = (at(i + 1), at(i + 7), at(i + 13));
        ts.push_str(&format!(
            "const a{i} = a{a}.a{b}.f(a{b}.g()).h(a{c});\na{i}.a{c}.go();\n"
        ));
        py.push_str(&format!("a{i} = a{a}.f().a{b}.g(a{c})\na{i}.a{b}.go()\n"));
        rs.push_str(&format!(
            "let a{i} = a{a}.a{b}.a{c}.clone();\na{i}.a{c}.go();\n"
        ));
        go.push_str(&format!(
            "var a{i} = a{a}.f(a{b}).a{c}\nfunc u{i}() {{ a{i}.a{c}.go() }}\n"
        ));
    }
    rs.push_str("}\n");
    let started = std::time::Instant::now();
    terminates("a.ts", &ts);
    terminates("m.py", &py);
    terminates("src/lib.rs", &rs);
    terminates("a.go", &go);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "took {:?}",
        started.elapsed()
    );
}

/// `class A extends B.C` beside `class B extends A.C`: neither walk of one
/// type's supertypes sees the other's.
fn java_types_inheriting_from_each_others_members() -> Vec<(&'static str, String)> {
    vec![
        (
            "p/A.java",
            "package p; class A extends B.C { class D extends E {} Foo f; \
             void u() { foo(); new C(); new Z(); D.go(); new Plain().tick(); } }\n"
                .into(),
        ),
        (
            "p/B.java",
            "package p; class B extends A.C { Foo f; void u() { bar(); new C(); Z.go(); } }\n"
                .into(),
        ),
        (
            "p/E.java",
            "package p; class E extends A.D { class Q extends Q.Q {} Bar b; \
             void u() { new Q(); Zed.go(); } }\n"
                .into(),
        ),
        (
            "p/Plain.java",
            "package p; class Plain { void tick() {} }\n".into(),
        ),
    ]
}

#[test]
fn a_java_supertype_found_through_its_own_subtype_terminates() {
    let result = resolve_on_a_small_stack(java_types_inheriting_from_each_others_members());
    assert!(binds(&result, "tick"));
}

/// `A0 extends A1.C`, `A1 extends A2.C` and so on, with the one `C` at the end:
/// no cycle, and each supertype's name is found by walking the next.
#[test]
fn a_java_chain_of_inherited_supertypes_terminates() {
    const LINKS: usize = 400;
    let mut source = String::from("package p;\n");
    for i in 0..LINKS {
        source.push_str(&format!(
            "class A{i} extends A{}.C {{ void u{i}() {{ new C(); }} }}\n",
            i + 1
        ));
    }
    source.push_str(&format!("class A{LINKS} {{ static class C {{}} }}\n"));
    terminates("p/A.java", &source);
}

/// The verdicts are memoised across threads, so a lookup cut short must read
/// the same whichever file asked first.
#[test]
fn a_cut_java_lookup_does_not_depend_on_who_asked_first() {
    let mut files = java_types_inheriting_from_each_others_members();
    let mut chain = String::from("package p;\n");
    for i in 0..400 {
        chain.push_str(&format!(
            "class L{i} extends L{}.C {{ void u{i}() {{ new C(); }} }}\n",
            i + 1
        ));
    }
    chain.push_str("class L400 { static class C {} }\n");
    files.push(("p/L.java", chain));
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let edges = |order: &[usize], threads: usize| {
        let ordered: Vec<_> = order.iter().map(|&i| extractions[i].clone()).collect();
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("pool")
            .install(|| {
                let mut resolver = Resolver::new();
                resolver.index_extractions(&ordered);
                let result = resolver.resolve_all(&ordered).unwrap();
                let mut edges: Vec<String> = result
                    .edges
                    .iter()
                    .map(|edge| format!("{edge:?}"))
                    .collect();
                edges.sort();
                edges
            })
    };
    let first = edges(&[0, 1, 2, 3, 4], 1);
    for order in [[4, 3, 2, 1, 0], [1, 0, 4, 2, 3], [2, 4, 1, 3, 0]] {
        assert_eq!(first, edges(&order, 1), "{order:?}");
        assert_eq!(first, edges(&order, 4), "{order:?} on four threads");
    }
}

/// One chain in two files, each class finding `C` through the next. `N extends
/// C` names it without its owner, which is the lookup whose answer is stored.
/// The file with the chain's end stores whole answers when it is asked first;
/// the other file must still give up where the depth limit says, not take a
/// stored answer it had no room to compute.
#[test]
fn a_stored_java_answer_is_not_read_from_past_the_depth_limit() {
    const LINKS: usize = 400;
    let link = |i: usize| {
        format!(
            "class L{i} extends L{}.N {{ static class N extends C {{}} void u{i}() {{ new C(); }} }}\n",
            i + 1
        )
    };
    // The callers whose `C` is bound to the one class of that name.
    let bound = |files: Vec<devmap_extract::model::Extraction>| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("pool")
            .install(|| {
                let mut resolver = Resolver::new();
                resolver.index_extractions(&files);
                let edges = resolver.resolve_all(&files).unwrap().edges;
                (0..LINKS)
                    .filter(|i| {
                        let caller = format!("::L{i}.u{i}");
                        edges.iter().any(|edge| {
                            edge.source_symbol.ends_with(&caller)
                                && edge.target_symbol.ends_with("::L400.C")
                                && edge.resolution.is_some()
                        })
                    })
                    .collect::<Vec<_>>()
            })
    };
    for end in [10, 20, 40, 80] {
        let near: String = (0..LINKS - end).map(link).collect();
        let far: String = (LINKS - end..LINKS).map(link).collect();
        let near = extract_file("p/Near.java", &format!("package p;\n{near}"));
        // `C` extends its owner, so a class that extends `C` has a `C` too.
        let far = extract_file(
            "p/Far.java",
            &format!(
                "package p;\n{far}class L{LINKS} {{ static class C extends L{LINKS} {{}} static class N extends C {{}} }}\n"
            ),
        );
        let near_first = bound(vec![near.clone(), far.clone()]);
        let far_first = bound(vec![far, near]);
        assert_eq!(near_first, far_first, "{end} links in the second file");
        assert!(near_first.contains(&(LINKS - 1)), "{near_first:?}");
        assert!(!near_first.contains(&0), "{near_first:?}");
    }
}
