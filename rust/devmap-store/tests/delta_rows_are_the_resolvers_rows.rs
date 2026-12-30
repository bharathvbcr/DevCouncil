//! The delta state hands an incremental build the resolved edges and unresolved
//! rows of every file it does not resolve again. They stand beside freshly
//! resolved rows in one sorted, deduplicated corpus that is analysed as if it
//! came from one cold build, so they have to be the rows the resolver made:
//! same fields, same order. A row that only names the same two symbols is a
//! different row to the comparators, the change detection and the analysis.
//!
//! `edge_facts` and `ledger_rows` hold less than these rows do, so reading a
//! file's rows from there instead fails here.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_resolve::resolver::SeamIndexState;
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::{
    encode_resolver_snapshot_zst, encode_seam_state_zst, serialize_delta_limits_json,
    serialize_delta_usage_json, DeltaGenerationPersist, GenerationWriteOpts, Store,
};

const CORPUS: &[(&str, &str)] = &[
    (
        "py/app.py",
        "import os\nfrom flask import Flask\nfrom py.util import helper\n\napp = Flask(__name__)\n\n@app.route(\"/x\")\ndef view():\n    print(helper())\n    os.getcwd()\n    return ambiguous()\n\nclass Base:\n    def run(self):\n        return self.size\n\nclass Child(Base):\n    def go(self, item):\n        self.count = self.run()\n        item.spin()\n        return missing_name()\n",
    ),
    ("py/util.py", "from .gone import thing\n\ndef helper():\n    return thing()\n"),
    ("py/one.py", "def ambiguous():\n    return 1\n"),
    ("py/two.py", "def ambiguous():\n    return 2\n"),
    (
        "web/a.ts",
        "import { useState } from 'react';\nimport { save } from './b';\nexport interface Shape { area(): number }\nexport class Sq implements Shape { area() { return save(1); } }\nexport function draw(s: Shape, cb: () => void) { cb(); setTimeout(cb, 1); useState(0); s.area(); s.nothing(); return nowhere(); }\n",
    ),
    ("web/b.ts", "export function save(n: number) { return n; }\n"),
    (
        "web/server.js",
        "const express = require('express');\nconst app = express();\nfunction list(req, res) { res.json([]); }\napp.get('/items', list);\napp.post('/items', absent);\n",
    ),
    (
        "go/a.go",
        "package shop\n\nimport \"testing\"\n\ntype Store struct{ n int }\n\nfunc (s *Store) Size() int { return s.n }\n\nfunc TestA(t *testing.T) {\n\ts := &Store{}\n\ts.n = len(\"a\")\n\t_ = s.Size()\n\ts.Lost()\n\tt.Fatal(\"x\")\n\t_ = t.Name\n\tother()\n}\n",
    ),
    ("go/b.go", "package shop\n\nfunc other() {}\n"),
    (
        "java/A.java",
        "package shop;\nimport java.util.List;\nimport org.acme.Outside;\npublic class A extends Outside {\n  private B b;\n  Outside held;\n  Unknown odd;\n  int go(List<B> all) { b.size(); all.size(); return helper(all); }\n  int helper(List<B> all) { return 1; }\n}\n",
    ),
    ("java/B.java", "package shop;\npublic class B { int size() { return 1; } }\n"),
    (
        "cs/A.cs",
        "using System;\nusing Outside.Lib;\nnamespace Shop { public class A : Missing { B b; public int Go() { Console.WriteLine(1); return b.Size() + b.Nope(); } } }\n",
    ),
    ("cs/B.cs", "namespace Shop { public class B { public int Size() { return 1; } } }\n"),
    (
        "rs/lib.rs",
        "use std::fmt::Display;\nmod inner;\npub trait Speak { fn hi(&self) -> u8; }\npub struct Dog { age: u8 }\nimpl Speak for Dog { fn hi(&self) -> u8 { self.age } }\npub fn all(d: &Dog, x: impl Display) { d.hi(); inner::deep(); x.unknown(); gone(); println!(\"{x}\"); }\n",
    ),
    ("rs/inner.rs", "pub fn deep() -> u8 { 1 }\n"),
    (
        "php/a.php",
        "<?php\nnamespace Shop;\nuse Vendor\\Outside;\nclass A extends Outside { function go(B $b) { strlen('a'); $b->size(); return absent(); } }\n",
    ),
    ("php/b.php", "<?php\nnamespace Shop;\nclass B { function size() { return 1; } }\n"),
    ("rb/a.rb", "require_relative 'b'\nclass A < Base\n  def go\n    helper\n    puts missing(1)\n  end\nend\n"),
    ("rb/b.rb", "class Base\n  def helper\n    1\n  end\nend\n"),
    ("c/a.c", "#include \"a.h\"\nint twice(int x) { return add(x, x) + lost(x); }\n"),
    ("c/a.h", "int add(int a, int b);\n"),
    ("kt/A.kt", "package shop\nclass A(val b: B) { fun go(): Int { println(1); return b.size() + gone() } }\n"),
    ("kt/B.kt", "package shop\nclass B { fun size(): Int = 1 }\n"),
    ("swift/A.swift", "protocol P { func run() }\nclass A: P { var n = 0\n func run() { n = n + 1; print(n); gone() } }\n"),
];

#[test]
fn rows_read_back_from_the_delta_state_are_the_rows_that_were_resolved() {
    let dir = std::env::temp_dir().join(format!("devmap-delta-rows-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(dir.join("devmap.sqlite")).unwrap();

    let files: Vec<_> = CORPUS
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&files);
    let resolution = resolver.resolve_all(&files).unwrap();
    let analysis = analyze(&files, &resolution);

    // The corpus has to reach what a row can carry, or equal rows say little.
    let debug = |value: &dyn std::fmt::Debug| format!("{value:?}");
    let edge_tiers: BTreeSet<String> = resolution
        .edges
        .iter()
        .filter_map(|e| e.resolution.as_ref().map(|r| debug(&r.kind())))
        .collect();
    let row_kinds: BTreeSet<String> = resolution
        .unresolved
        .iter()
        .map(|u| debug(&u.kind))
        .collect();
    let classes: BTreeSet<&str> = resolution
        .unresolved
        .iter()
        .map(|u| u.class.label())
        .collect();
    assert!(edge_tiers.len() >= 6, "{edge_tiers:?}");
    assert!(row_kinds.len() >= 4, "{row_kinds:?}");
    assert!(classes.len() >= 7, "{classes:?}");
    assert!(resolution.edges.iter().any(|e| e.details.is_some()));

    let seam = SeamIndexState::from_extractions(&files);
    let deps: BTreeMap<String, Vec<u64>> = files
        .iter()
        .map(|file| (file.file_path.clone(), vec![42]))
        .collect();
    store
        .save_generation_with_opts(
            &files,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                delta_state: Some(DeltaGenerationPersist {
                    resolver_snapshot_blob: Some(encode_resolver_snapshot_zst(&resolver).unwrap()),
                    resolver_patch: None,
                    seam_state_blob: encode_seam_state_zst(&seam).unwrap(),
                    limits_json: serialize_delta_limits_json(&ResolutionLimits::default()).unwrap(),
                    usage_json: serialize_delta_usage_json(Default::default()).unwrap(),
                    affected_file_deps: deps,
                    full_replace_file_state: true,
                }),
                ..Default::default()
            },
        )
        .unwrap();

    let edges: Vec<_> = resolution
        .edges
        .iter()
        .filter(|e| e.edge_kind != EdgeKind::WiredTo)
        .collect();
    let mut wrong: BTreeMap<String, usize> = BTreeMap::new();
    let mut example: BTreeMap<String, String> = BTreeMap::new();
    let mut compare = |field: &str, made: String, read: String| {
        if made != read {
            *wrong.entry(field.to_string()).or_default() += 1;
            example
                .entry(field.to_string())
                .or_insert_with(|| format!("made {made}, read {read}"));
        }
    };

    let all: BTreeSet<String> = files.iter().map(|file| file.file_path.clone()).collect();
    let (whole, _) = store.load_delta_resolution_edges().unwrap();
    let (scoped, _) = store.load_delta_resolution_edges_for_paths(&all).unwrap();
    let (interned, _) = store
        .load_delta_resolution_edges_interned(&HashSet::new())
        .unwrap();
    assert_eq!(interned.edges.len(), edges.len());
    assert_eq!(interned.unresolved.len(), resolution.unresolved.len());
    for read in [&whole, &scoped] {
        assert_eq!(read.edges.len(), edges.len());
        assert_eq!(read.unresolved.len(), resolution.unresolved.len());
        for (made, read) in edges.iter().zip(&read.edges) {
            compare(
                "edge ends and order",
                debug(&(
                    &made.source_file,
                    &made.source_symbol,
                    &made.target_file,
                    &made.target_symbol,
                    made.edge_kind,
                )),
                debug(&(
                    &read.source_file,
                    &read.source_symbol,
                    &read.target_file,
                    &read.target_symbol,
                    read.edge_kind,
                )),
            );
            compare(
                "edge confidence",
                debug(&made.confidence),
                debug(&read.confidence),
            );
            compare(
                "edge resolution",
                debug(&made.resolution),
                debug(&read.resolution),
            );
            compare("edge details", debug(&made.details), debug(&read.details));
            compare(
                "edge access mode",
                debug(&made.access_mode),
                debug(&read.access_mode),
            );
        }
        for (made, read) in resolution.unresolved.iter().zip(&read.unresolved) {
            compare(
                "row and order",
                debug(&(
                    &made.source_file,
                    &made.source_symbol,
                    &made.callee_name,
                    &made.receiver,
                )),
                debug(&(
                    &read.source_file,
                    &read.source_symbol,
                    &read.callee_name,
                    &read.receiver,
                )),
            );
            compare("row kind", debug(&made.kind), debug(&read.kind));
            compare("row class", debug(&made.class), debug(&read.class));
            compare(
                "row resolution",
                debug(&made.resolution),
                debug(&read.resolution),
            );
        }
    }
    assert!(
        wrong.is_empty(),
        "fields that did not survive: {wrong:#?}\n{example:#?}"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
