use super::*;

#[test]
fn repeated_ancestor_questions_do_not_reconstruct_the_root_walk() {
    let source: String = (0..500)
        .map(|i| format!("fn f{i}(a: i32) -> i32 {{ external(a) + {i} }}\n"))
        .collect();
    NATIVE_PARENT_READS.with(|count| count.set(0));
    let extraction = extract_treesitter("wide.rs", "rust", &source);
    assert_eq!(extraction.parse_outcome, ParseOutcome::Clean);
    assert_eq!(
        extraction
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::Function)
            .count(),
        500
    );
    assert_eq!(
        extraction
            .calls
            .iter()
            .filter(|c| c.callee_name == "external")
            .count(),
        500
    );
    let reads = NATIVE_PARENT_READS.with(Cell::get);
    // This bounds actual expensive native work, independently of CPU speed
    // and debug/release profiles. Every ancestor is in this small tree.
    assert!(
        reads < 500,
        "reconstructed {reads} root walks for 500 functions"
    );
}

/// The climb [`enclosing_callable_qualified`] made for every node before it
/// remembered its answer per ancestor.
fn enclosing_callable_by_climbing(
    node: Node,
    source: &str,
    file_symbol_name: &str,
) -> Option<String> {
    let mut scope_node = node;
    let mut ancestor = bounded_parent(node);
    let mut names = Vec::new();
    let mut base = None;
    while let Some(parent) = ancestor {
        if parent.kind() == "function_definition"
            && scope_node.kind() == "call"
            && parent.child_by_field_name("name").is_some()
            && field_contains(parent, "parameters", scope_node)
        {
            ancestor = bounded_parent(parent);
            continue;
        }
        if is_c_family_callable(parent) {
            if let Some(declaration) = c_family_declaration(parent, source) {
                base = Some(declaration.qualified(file_symbol_name));
                break;
            }
        }
        if let Some(name) = callable_binding_name(parent, source) {
            let owner = (parent.kind() == "method_declaration")
                .then(|| go_receiver(parent, source).map(|(_, type_name)| type_name))
                .flatten()
                .or_else(|| enclosing_type_name(parent, source));
            if let Some(type_name) = owner {
                base = Some(format!("{file_symbol_name}::{type_name}.{name}"));
                break;
            }
            if let Some(object) = js_object_member_owner(parent) {
                if let Some(object_name) = get_child_text(object, "name", source) {
                    base = Some(format!("{file_symbol_name}::{object_name}.{name}"));
                    break;
                }
            }
            names.push(name);
            scope_node = parent;
        }
        ancestor = bounded_parent(parent);
    }
    let mut qualified = match base {
        Some(base) => base,
        None => format!("{file_symbol_name}::{}", names.pop()?),
    };
    for name in names.iter().rev() {
        qualified.push('.');
        qualified.push_str(name);
    }
    Some(qualified)
}

/// Every node of every source, asked cold, asked again from the memo, asked in
/// the opposite order, and asked with no index at all.
#[test]
fn the_remembered_callable_is_the_one_a_fresh_climb_names() {
    let sources = [
        (
            "python",
            "def outer(a=default(1), *, b=(lambda: inner_default())()):\n    def nested(c=outer_call(x=deep())):\n        return body(c)\n    class K:\n        def m(self, d=dflt()):\n            return [self.g(y) for y in d]\n    return nested(a)\ntop(outer(z()))\nclass C:\n    x = make(1)\n    @deco(arg())\n    def n(self): self.n(call())\n",
        ),
        (
            "typescript",
            "const o = { a: () => run(1), b() { return go(() => deep()); } };\nexport class A { f = () => g(); m(x = d()) { const h = () => i(); return function k() { j(); }; } }\nconst cb = useCallback(() => { save(); }, []);\nfunction top() { function inner() { z(); } [1].map((q) => w(q)); }\nexport default { r: () => s() };\nmodule.exports.t = function u() { v(); };\n",
        ),
        (
            "go",
            "package p\nfunc (r *R) M() { f(func() { g() }) }\nfunc top() { h := func() { i() }; h() }\nvar x = j()\n",
        ),
        (
            "rust",
            "impl T for S { fn m(&self) { fn n() { f(); } g(|| h()); } }\nmod q { fn r() { s!(t()); } }\ntrait U { fn v() { w() } }\nconst X: u8 = y();\n",
        ),
        (
            "cpp",
            "namespace n { struct S { void a() { b(); } }; void S2::c() { auto l = [] { d(); }; } }\nint main() { e(f()); }\n",
        ),
        (
            "objc",
            "@implementation K\n- (void)go:(int)x { [self stop:y()]; }\n+ (void)cls { z(); }\n@end\nstatic int w(void) { return v(); }\n",
        ),
        ("java", "class A { int b() { return c(() -> d()); } A() { e(); } }\n"),
        ("r", "f <- function(x = g()) { h(x); function(y) i(y) }\n"),
    ];
    for (lang, source) in sources {
        let (_, grammar) = grammar_for(lang).expect("the grammar is linked");
        let mut parser = Parser::new();
        parser.set_language(&grammar).unwrap();
        let tree = parser.parse(source, None).unwrap();
        let mut nodes = Vec::new();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            nodes.push(node);
            stack.extend(node.children(&mut node.walk()));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let want: Vec<_> = nodes
            .iter()
            .map(|node| enclosing_callable_by_climbing(*node, source, "f.x"))
            .collect();
        assert!(want.iter().any(Option::is_some), "{lang}");
        let ask = |node: &Node| enclosing_callable_qualified(*node, source, "f.x");
        assert_eq!(nodes.iter().map(ask).collect::<Vec<_>>(), want, "{lang}");
        for reversed in [false, true] {
            crate::parent_index::with_index(&tree, deadline, || {
                for _ in 0..2 {
                    let mut got: Vec<_> = if reversed {
                        nodes.iter().rev().map(ask).collect()
                    } else {
                        nodes.iter().map(ask).collect()
                    };
                    if reversed {
                        got.reverse();
                    }
                    assert_eq!(got, want, "{lang} reversed={reversed}");
                }
                // Another file name is another answer, not the remembered one.
                for node in &nodes {
                    assert_eq!(
                        enclosing_callable_qualified(*node, source, ""),
                        enclosing_callable_by_climbing(*node, source, ""),
                        "{lang}"
                    );
                }
            });
        }
    }
}
