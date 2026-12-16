//! End-to-end CLI verification that shadowed member reads and writes resolve
//! across indexed languages without leaving fields falsely reported as dead or
//! missing from `writers`/`access`.

use std::path::Path;
use std::process::Command;

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn run_devmap(root: &Path, args: &[&str]) -> String {
    let out = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .expect("devmap command");
    assert!(
        out.status.success(),
        "devmap {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn scratch(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("devmap-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn shadowed_member_writes_and_reads_resolve_in_cli_across_languages() {
    let root = scratch("receiver-aware-shadowing-cli");

    std::fs::write(
        root.join("App.kt"),
        concat!(
            "class KtVm {\n",
            "    var state: Int = 0\n",
            "}\n",
            "fun render(vm: KtVm, state: Int): Int {\n",
            "    vm.state = state\n",
            "    return vm.state\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        root.join("counter.rs"),
        concat!(
            "pub struct RsCounter {\n",
            "    pub count: i32,\n",
            "}\n",
            "impl RsCounter {\n",
            "    pub fn update(&mut self, count: i32) -> i32 {\n",
            "        self.count = count;\n",
            "        self.count\n",
            "    }\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        root.join("counter.go"),
        concat!(
            "package main\n",
            "type GoCounter struct {\n",
            "    count int\n",
            "}\n",
            "func (c *GoCounter) Update(count int) int {\n",
            "    c.count = count\n",
            "    return c.count\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        root.join("counter.ts"),
        concat!(
            "export class TsCounter {\n",
            "    count: number = 0;\n",
            "    update(count: number): number {\n",
            "        this.count = count;\n",
            "        return this.count;\n",
            "    }\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        root.join("counter.py"),
        concat!(
            "class PyCounter:\n",
            "    count: int = 0\n",
            "    def update(self, count: int) -> int:\n",
            "        self.count = count\n",
            "        return self.count\n",
        ),
    )
    .unwrap();

    run_devmap(&root, &["build"]);

    let check_field_access = |target: &str, expected_source: &str| {
        let writers_out = run_devmap(&root, &["writers", target, "--json"]);
        assert!(
            writers_out.contains(expected_source),
            "devmap writers {target} should include {expected_source}; got:\n{writers_out}"
        );
        let access_out = run_devmap(&root, &["access", target, "--json"]);
        assert!(
            access_out.contains(expected_source),
            "devmap access {target} should include {expected_source}; got:\n{access_out}"
        );
    };

    check_field_access("App.kt::KtVm.state", "render");
    check_field_access("counter.rs::RsCounter.count", "RsCounter.update");
    check_field_access("counter.go::GoCounter.count", "GoCounter.Update");
    check_field_access("counter.ts::TsCounter.count", "TsCounter.update");
    check_field_access("counter.py::PyCounter.count", "PyCounter.update");

    let _ = std::fs::remove_dir_all(&root);
}
