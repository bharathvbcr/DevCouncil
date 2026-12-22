use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_resolve::model::UnresolvedClass;
use devmap_resolve::Resolver;

fn resolve_corpus(files: &[(&str, &str)]) -> devmap_resolve::model::ResolutionResult {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolve_all")
}

fn has_call_edge(
    result: &devmap_resolve::model::ResolutionResult,
    source_file: &str,
    target_suffix: &str,
) -> bool {
    result.edges.iter().any(|e| {
        e.edge_kind == EdgeKind::Calls
            && e.source_file == source_file
            && e.target_symbol.ends_with(target_suffix)
    })
}

#[test]
fn unannotated_ts_fluent_builder_and_factory_return_propagates() {
    let result = resolve_corpus(&[
        (
            "schema.ts",
            r#"
export class StringSchema {
    min(n: number) {
        return this;
    }
    regex(pattern: string) {
        return this;
    }
}

export function makeString() {
    return new StringSchema();
}
"#,
        ),
        (
            "app.ts",
            r#"
import { makeString } from "./schema";

export function validate() {
    const s = makeString().min(3);
    return s.regex("abc");
}
"#,
        ),
    ]);

    assert!(
        has_call_edge(&result, "app.ts", "StringSchema.min"),
        "expected unannotated makeString() -> StringSchema.min edge; edges: {:?}",
        result.edges
    );
    assert!(
        has_call_edge(&result, "app.ts", "StringSchema.regex"),
        "expected unannotated min() returning `this` -> StringSchema.regex edge; edges: {:?}",
        result.edges
    );
}

#[test]
fn unannotated_python_fluent_builder_return_self_propagates() {
    let result = resolve_corpus(&[
        (
            "builder.py",
            r#"
class QueryBuilder:
    def filter_by(self, key):
        return self

    def execute(self):
        return 1

def new_query():
    return QueryBuilder()
"#,
        ),
        (
            "run.py",
            r#"
from builder import new_query

def run():
    q = new_query().filter_by("active")
    return q.execute()
"#,
        ),
    ]);

    assert!(
        has_call_edge(&result, "run.py", "QueryBuilder.execute"),
        "expected unannotated Python builder `return self` to propagate to execute(); edges: {:?}",
        result.edges
    );
}

#[test]
fn unannotated_kotlin_builder_and_cross_file_field_chain_propagates() {
    let result = resolve_corpus(&[
        (
            "com/example/CodeBlock.kt",
            r#"
package com.example

class CodeBlockBuilder {
    fun addComment(text: String) = this
    fun buildBlock(): Int = 1
}

class CodeBlock {
    val defaultBuilder: CodeBlockBuilder = CodeBlockBuilder()

    companion object {
        fun builder() = CodeBlockBuilder()
    }
}
"#,
        ),
        (
            "com/example/Use.kt",
            r#"
package com.example

fun render(block: CodeBlock) {
    val b = CodeBlock.builder().addComment("hi")
    b.buildBlock()
    block.defaultBuilder.addComment("from-field")
}
"#,
        ),
    ]);

    assert!(
        has_call_edge(&result, "com/example/Use.kt", "CodeBlockBuilder.buildBlock"),
        "expected Kotlin unannotated builder chain to resolve buildBlock(); edges: {:?}",
        result.edges
    );
    assert!(
        has_call_edge(&result, "com/example/Use.kt", "CodeBlockBuilder.addComment"),
        "expected Kotlin cross-file field chain block.defaultBuilder.addComment(); edges: {:?}",
        result.edges
    );
}

#[test]
fn swift_dollar_zero_closure_and_extension_method_receiver_resolves() {
    let result = resolve_corpus(&[
        (
            "Sources/Command.swift",
            r#"
public struct CommandSpec {
    public func argumentsForHelp() -> String {
        return ""
    }
}

public struct HelpContext {
    public let commandStack: [CommandSpec]
}
"#,
        ),
        (
            "Sources/HelpExt.swift",
            r#"
extension HelpContext {
    public func renderHelp() -> [String] {
        return commandStack.map { $0.argumentsForHelp() }
    }
}
"#,
        ),
    ]);

    assert!(
        has_call_edge(
            &result,
            "Sources/HelpExt.swift",
            "CommandSpec.argumentsForHelp"
        ),
        "expected Swift $0 closure over cross-file extension property commandStack to resolve argumentsForHelp(); edges: {:?}",
        result.edges
    );
}

#[test]
fn cross_file_python_self_property_chain_resolves() {
    let result = resolve_corpus(&[
        (
            "param.py",
            r#"
class Param:
    def get_error_hint(self):
        return "hint"
"#,
        ),
        (
            "context.py",
            r#"
from param import Param

class Context:
    param: Param

    def format_message(self):
        return self.param.get_error_hint()
"#,
        ),
    ]);

    assert!(
        has_call_edge(&result, "context.py", "Param.get_error_hint"),
        "expected self.param.get_error_hint() across files to resolve; edges: {:?}",
        result.edges
    );
}

#[test]
fn java_chained_method_and_builder_calls_resolve_across_files() {
    let result = resolve_corpus(&[
        (
            "src/Value.java",
            r#"
package demo;

public class JsonElement {
    public JsonElement deepCopy() {
        return this;
    }
}

public class MapEntry {
    public JsonElement getValue() {
        return new JsonElement();
    }
}
"#,
        ),
        (
            "src/Use.java",
            r#"
package demo;

public class Use {
    public JsonElement cloneEntry(MapEntry entry) {
        return entry.getValue().deepCopy();
    }
}
"#,
        ),
    ]);

    assert!(
        has_call_edge(&result, "src/Use.java", "JsonElement.deepCopy"),
        "expected Java entry.getValue().deepCopy() to resolve; edges: {:?}",
        result.edges
    );
}

#[test]
fn guardrails_never_externalize_unverified_rust_std_chains_or_bare_jsts_callees() {
    let rust_res = resolve_corpus(&[(
        "src/lib.rs",
        r#"
pub struct Target;
impl Target {
    pub fn custom_op(&self) {}
}

pub fn call_unverified_std() {
    let _ = std::env::var("X").custom_op();
    let _ = core::option::Option::<i32>::None.custom_op();
    let _ = alloc::vec::Vec::<u8>::new().custom_op();
}
"#,
    )]);

    for site in &rust_res.unresolved {
        if site.callee_name == "custom_op" {
            assert!(
                !matches!(
                    site.class,
                    UnresolvedClass::External { .. } | UnresolvedClass::Builtin
                ),
                "unverified Rust std:: chain must never be blanket-externalized or builtin: {:?}",
                site
            );
        }
    }

    let ts_res = resolve_corpus(&[(
        "src/app.ts",
        r#"
export class Store {
    push(v: string) {}
}

export function run(mystery: any) {
    mystery.push("x");
}
"#,
    )]);

    let mystery_site = ts_res
        .unresolved
        .iter()
        .find(|s| s.callee_name == "push" && s.receiver.as_deref() == Some("mystery"))
        .expect("expected unresolved site for mystery.push");
    assert_eq!(
        mystery_site.class,
        UnresolvedClass::UninferredReceiver,
        "bare JS/TS callee name must never be classified as External or Builtin"
    );
}
