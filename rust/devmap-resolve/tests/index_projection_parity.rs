//! `Extraction::into_index_projection` drops what no index pass reads.
//!
//! The list of what stays is a claim about every pass under
//! `Resolver::index_extractions`, and a pass that starts reading something the
//! projection sheds would lose facts without an error. So the claim is checked:
//! a resolver indexed from projections must serialize to the bytes of one
//! indexed from whole extractions. Every index table is in those bytes; only
//! the project manifests, which no extraction feeds, are left out of them.

use std::path::Path;

use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, ReferenceKind};
use devmap_resolve::Resolver;

fn index_bytes(extractions: &[Extraction]) -> Vec<u8> {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver.to_snapshot_bytes().expect("a complete index")
}

fn use_sites(extractions: &[Extraction]) -> usize {
    extractions
        .iter()
        .map(|ext| ext.references.len() + ext.calls.len() + ext.local_bindings.len())
        .sum()
}

/// Returns how many use sites the projection kept, of how many.
fn assert_projection_indexes_the_same(extractions: Vec<Extraction>) -> (usize, usize) {
    let projected: Vec<Extraction> = extractions
        .iter()
        .cloned()
        .map(Extraction::into_index_projection)
        .collect();
    assert!(
        index_bytes(&extractions) == index_bytes(&projected),
        "the index built from projections differs from the one built from whole extractions"
    );
    let kept = (use_sites(&projected), use_sites(&extractions));
    // The build narrows the projection once more after indexing; what liveness
    // reads must have come through.
    for (whole, projected) in extractions.into_iter().zip(projected) {
        let file = whole.file_path.clone();
        assert_eq!(
            serde_json::to_string(&whole.into_liveness_projection()).unwrap(),
            serde_json::to_string(&projected.into_liveness_projection()).unwrap(),
            "{file}: liveness reads something the projection sheds"
        );
    }
    kept
}

/// One file per language, each use site in it a shape some index pass reads.
fn shapes() -> Vec<Extraction> {
    [
        (
            "src/lib.rs",
            r#"
pub mod engine;
use engine::Engine;
pub trait Runs { fn run(&self); }
pub struct Host { engine: Engine, slot: std::sync::Mutex<Engine> }
impl Runs for Host { fn run(&self) { self.engine.go(); } }
pub static SHARED: std::sync::LazyLock<Engine> = std::sync::LazyLock::new(Engine::new);
impl Host {
    pub fn build(text: &str) -> u32 {
        let engine = Engine::new();
        let made = engine::make(text);
        let again = made.next().fresh();
        let count: usize = text.len();
        for part in text.split(',') { helper(part.len() + count); }
        engine.go();
        again.go()
    }
    fn held(&self) { let engine = &self.engine; engine.go(); self.slot.lock().unwrap().go(); }
}
fn helper(n: usize) -> usize { n.max(1) }
"#,
        ),
        (
            "src/engine.rs",
            r#"
pub struct Engine;
impl Engine {
    pub fn new() -> Self { Engine }
    pub fn go(&self) -> u32 { 1 }
    pub fn next(&self) -> Engine { Engine }
    pub fn fresh(&self) -> Engine { Engine::new() }
}
pub fn make(_text: &str) -> Engine { Engine::new() }
"#,
        ),
        (
            "go/registry.go",
            r#"package reg

import "sync"

type Base struct{ mu sync.Mutex }
type Registry struct{ Base; items map[string]*Item }
type Item struct{ name string }

var shared = NewRegistry()
var Default = &Registry{}

func NewRegistry() *Registry { return &Registry{items: map[string]*Item{}} }
func (r *Registry) Add(item *Item) { r.items[item.name] = item }
func use(name string) {
	local := NewRegistry()
	item := &Item{name: name}
	local.Add(item)
	shared.Add(item)
	hook := use
	_ = hook
}
"#,
        ),
        (
            "go/other.go",
            "package reg\n\nfunc again() { shared.Add(&Item{}); Default.Add(nil) }\n",
        ),
        (
            "web/store.ts",
            r#"
import { api } from './api';
export class Store { items: Item[] = []; add(item: Item) { this.items.push(item); } }
export class Item { constructor(public name: string) {} label(): string { return this.name; } }
export const store = new Store();
export const made = api.createStore(1);
export const get = () => store;
export const members = { get, made };
export class Panel extends Store implements Closable {
    private api = api.createStore(2);
    private inner: Store;
    constructor() { super(); this.inner = makeStore(3); }
    open() { const s = api.createStore(4); s.add(new Item('a')); this.inner.add(new Item('b')); }
}
interface Closable { close?(): void }
function makeStore(n: number): Store { const s = new Store(); for (const i of s.items) i.label(); return s; }
"#,
        ),
        (
            "web/api.ts",
            "import { Store } from './store';\nexport const api = { createStore(n: number): Store { return new Store(); } };\n",
        ),
        (
            "web/view.tsx",
            r#"
import { store, Panel } from './store';
export function View(props: { panel: Panel }) {
    const panel = new Panel();
    const label = props.panel.items.map((i) => i.label());
    return <div onClick={() => panel.open()}><Row store={store} label={label} /></div>;
}
export const Row = (p: { store: unknown; label: string[] }) => <span>{p.label}</span>;
"#,
        ),
        (
            "web/legacy.js",
            r#"
const helpers = { one() { return two(); }, two };
function two() { return 2; }
let counter = helpers.one();
class Box { constructor() { this.value = makeBox(); this.n = helpers.two(); } read() { return this.value.read(); } }
function makeBox() { return new Box(); }
module.exports = { helpers, Box, counter };
"#,
        ),
        (
            "py/app.py",
            r#"
from py.base import Base, make
__all__ = ['App']
shared = make()
class App(Base):
    def __init__(self):
        self.engine = make()
    def run(self):
        engine = make()
        engine.go()
        self.engine.go()
"#,
        ),
        (
            "py/base.py",
            "class Base:\n    def go(self): pass\n\ndef make():\n    return Base()\n",
        ),
        // One JVM file only: the snapshot writes those files in hash-map order,
        // so two of them would differ from run to run.
        (
            "jvm/App.kt",
            "package app\nclass Repo { fun load(): Repo = Repo() }\nfun make(): Repo = Repo()\nclass App { val repo = make()\n fun run() { val r = make(); r.load(); repo.load() } }\n",
        ),
        (
            "ios/App.swift",
            "class Engine { static let shared = Engine()\n func go() {} }\nclass App { private let engine = Engine.shared\n func run() { let e = engine; e.go() } }\n",
        ),
    ]
    .iter()
    .map(|(path, source)| extract_file(path, source))
    .collect()
}

#[test]
fn a_resolver_indexed_from_projections_is_the_one_indexed_from_whole_files() {
    let extractions = shapes();
    for ext in &extractions {
        assert!(!ext.references.is_empty(), "{} read nothing", ext.file_path);
    }
    let (kept, all) = assert_projection_indexes_the_same(extractions);
    assert!(
        kept * 3 < all * 2,
        "the projection keeps {kept} of {all} use sites, so it sheds next to nothing"
    );
}

/// The same over this repository's own sources in the three languages shed.
#[test]
fn the_projection_of_this_repositorys_sources_indexes_the_same() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut extractions = Vec::new();
    for (dir, extension) in [
        ("rust/devmap-wire-budget/src", "rs"),
        ("rust/dc-grep/src", "rs"),
        ("backend/go_orchestrator/policy", "go"),
        ("rust/devmap-query/assets/code-map/src", "ts"),
    ] {
        let mut files: Vec<_> = std::fs::read_dir(root.join(dir))
            .unwrap_or_else(|error| panic!("{dir}: {error}"))
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|found| found == extension))
            .collect();
        files.sort();
        assert!(!files.is_empty(), "{dir} holds no .{extension} file");
        for file in files {
            let name = format!("{dir}/{}", file.file_name().unwrap().to_str().unwrap());
            let source = std::fs::read_to_string(&file).unwrap();
            extractions.push(extract_file(&name, &source));
        }
    }
    assert!(extractions
        .iter()
        .any(|ext| ext.references.iter().any(|r| r.kind == ReferenceKind::Call)));
    let (kept, all) = assert_projection_indexes_the_same(extractions);
    assert!(kept * 2 < all, "the projection keeps {kept} of {all}");
}
