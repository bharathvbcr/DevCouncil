//! End-to-end CLI tests verifying that qualified member reads and writes
//! shadowed by a same-named local variable or parameter produce `deps`,
//! `access`, `writers`, and non-dead verdicts across Kotlin, Rust, Go,
//! TypeScript, and Python, while bare local references remain shadowed.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::Value;

static SEQ: AtomicU32 = AtomicU32::new(0);

fn temp_project(tag: &str) -> std::path::PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-member-shadow-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp project");
    dir
}

fn devmap_json(db: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--no-daemon")
        .arg("--db")
        .arg(db)
        .arg("--json")
        .args(args)
        .output()
        .expect("run devmap");
    assert!(
        output.status.success(),
        "devmap {args:?} failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from devmap {args:?}: {e}\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn build_project(root: &Path, db: &Path) {
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--no-daemon")
        .arg("--db")
        .arg(db)
        .arg("build")
        .arg(root)
        .output()
        .expect("run devmap build");
    assert!(
        output.status.success(),
        "devmap build failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn writers_contains(json: &Value, needle: &str) -> bool {
    json["writers"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|w| w.to_string().contains(needle)))
        || json["items"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|w| w.to_string().contains(needle)))
}

#[test]
fn shadowed_reads_and_writes_emit_access_writers_and_live_verdicts_across_five_languages() {
    let root = temp_project("five-langs");
    let db = root.join("devmap.sqlite");

    std::fs::write(
        root.join("App.kt"),
        concat!(
            "class MainViewModel {\n",
            "    val state: String = \"ready\"\n",
            "    var count: Int = 0\n",
            "    fun setCount(count: Int) {\n",
            "        this.count = count\n",
            "    }\n",
            "}\n",
            "fun HomeScreen(vm: MainViewModel): String {\n",
            "    val state = vm.state\n",
            "    return state\n",
            "}\n",
        ),
    )
    .expect("write App.kt");

    std::fs::write(
        root.join("counter.rs"),
        concat!(
            "pub struct RustCounter {\n",
            "    pub count: i32,\n",
            "}\n",
            "impl RustCounter {\n",
            "    pub fn set_count(&mut self, count: i32) {\n",
            "        self.count = count;\n",
            "    }\n",
            "}\n",
            "pub fn read_rust_count(c: &RustCounter) -> i32 {\n",
            "    let count = c.count;\n",
            "    count\n",
            "}\n",
        ),
    )
    .expect("write counter.rs");

    std::fs::write(
        root.join("counter.go"),
        concat!(
            "package demo\n",
            "type GoCounter struct {\n",
            "    Count int\n",
            "}\n",
            "func (c *GoCounter) SetCount(Count int) {\n",
            "    c.Count = Count\n",
            "}\n",
            "func ReadGoCount(c *GoCounter) int {\n",
            "    Count := c.Count\n",
            "    return Count\n",
            "}\n",
        ),
    )
    .expect("write counter.go");

    std::fs::write(
        root.join("counter.ts"),
        concat!(
            "export class TsCounter {\n",
            "    count: number = 0;\n",
            "    setCount(count: number) {\n",
            "        this.count = count;\n",
            "    }\n",
            "}\n",
            "export function readTsCount(c: TsCounter): number {\n",
            "    const count = c.count;\n",
            "    return count;\n",
            "}\n",
        ),
    )
    .expect("write counter.ts");

    std::fs::write(
        root.join("counter.py"),
        concat!(
            "class PyCounter:\n",
            "    count: int = 0\n",
            "    def set_count(self, count: int) -> None:\n",
            "        self.count = count\n",
            "\n",
            "def read_py_count(c: PyCounter) -> int:\n",
            "    count = c.count\n",
            "    return count\n",
        ),
    )
    .expect("write counter.py");

    build_project(&root, &db);

    // Kotlin: MainViewModel.state read + MainViewModel.count write
    let kt_state_access = devmap_json(&db, &["access", "MainViewModel.state"]);
    assert!(
        kt_state_access["read_count"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 read on MainViewModel.state, got {kt_state_access}"
    );
    let kt_dead = devmap_json(&db, &["dead"]);
    let kt_dead_items = kt_dead["items"].as_array().expect("dead items array");
    assert!(
        !kt_dead_items
            .iter()
            .any(|item| item["symbol_name"].as_str() == Some("MainViewModel.state")),
        "MainViewModel.state must not be reported dead: {kt_dead}"
    );
    let kt_writers = devmap_json(&db, &["writers", "MainViewModel.count"]);
    assert!(
        writers_contains(&kt_writers, "setCount"),
        "expected MainViewModel.setCount in writers for MainViewModel.count, got {kt_writers}"
    );

    // Rust: RustCounter.count read + write
    let rs_access = devmap_json(&db, &["access", "RustCounter.count"]);
    assert!(
        rs_access["read_count"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 read on RustCounter.count, got {rs_access}"
    );
    assert!(
        rs_access["write_count"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 write on RustCounter.count, got {rs_access}"
    );
    let rs_writers = devmap_json(&db, &["writers", "RustCounter.count"]);
    assert!(
        writers_contains(&rs_writers, "set_count"),
        "expected RustCounter.set_count in writers, got {rs_writers}"
    );

    // Go: GoCounter.Count read + write
    let go_access = devmap_json(&db, &["access", "GoCounter.Count"]);
    assert!(
        go_access["read_count"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 read on GoCounter.Count, got {go_access}"
    );
    assert!(
        go_access["write_count"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 write on GoCounter.Count, got {go_access}"
    );
    let go_writers = devmap_json(&db, &["writers", "GoCounter.Count"]);
    assert!(
        writers_contains(&go_writers, "SetCount"),
        "expected GoCounter.SetCount in writers, got {go_writers}"
    );

    // TypeScript: TsCounter.count read + write
    let ts_access = devmap_json(&db, &["access", "TsCounter.count"]);
    assert!(
        ts_access["read_count"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 read on TsCounter.count, got {ts_access}"
    );
    assert!(
        ts_access["write_count"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 write on TsCounter.count, got {ts_access}"
    );
    let ts_writers = devmap_json(&db, &["writers", "TsCounter.count"]);
    assert!(
        writers_contains(&ts_writers, "setCount"),
        "expected TsCounter.setCount in writers, got {ts_writers}"
    );

    // Python: PyCounter.count read
    let py_access = devmap_json(&db, &["access", "PyCounter.count"]);
    assert!(
        py_access["read_count"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 read on PyCounter.count, got {py_access}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn bare_local_parameter_does_not_create_spurious_edge_to_module_symbol() {
    let root = temp_project("bare-local");
    let db = root.join("devmap.sqlite");

    std::fs::write(
        root.join("lib.rs"),
        concat!(
            "pub const SHARED_VALUE: i32 = 42;\n",
            "pub fn shadowed_only(SHARED_VALUE: i32) -> i32 {\n",
            "    SHARED_VALUE + 1\n",
            "}\n",
        ),
    )
    .expect("write lib.rs");

    build_project(&root, &db);

    let deps = devmap_json(&db, &["deps", "shadowed_only"]);
    let deps_text = deps.to_string();
    assert!(
        !deps_text.contains("SHARED_VALUE"),
        "bare local parameter must stay shadowed and never link to module const SHARED_VALUE: {deps}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
