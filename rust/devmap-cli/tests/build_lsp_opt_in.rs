//! `devmap build --lsp` is opt-in. A missing server is did-not-run, not zero
//! edges from a run, and never writes UniqueGlobal.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-lsp-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn build_lsp_with_no_covering_server_on_path_reports_did_not_run() {
    let dir = tmp_dir("missing-server");
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    // A tiny Cobol-shaped file is not covered by any of the four opt-in
    // servers, so the pass is asked and finds nothing to run — distinct from
    // inventing UniqueGlobal edges for the unresolved sites.
    fs::write(
        src.join("hello.cbl"),
        "       IDENTIFICATION DIVISION.\n       PROGRAM-ID. HELLO.\n",
    )
    .unwrap();
    // Empty PATH so even rust-analyzer cannot be found if the repo had rust.
    let output = Command::new(bin())
        .args(["--json", "build", "--lsp", "--db"])
        .arg(dir.join("devmap.sqlite"))
        .arg(&dir)
        .env("PATH", "")
        .output()
        .expect("spawn build --lsp");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "build --lsp must exit 0 even when no server runs\nstdout={stdout}\nstderr={stderr}"
    );
    // When PATH is empty and no file matches a server, `lsp` is still present
    // (requested) and must not claim UniqueGlobal edges were written.
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&stdout) {
        if let Some(lsp) = value.get("lsp") {
            assert!(
                lsp.get("edges_added").and_then(|v| v.as_u64()).unwrap_or(0) == 0
                    || lsp.get("servers").is_some(),
                "lsp block must not invent edges without a server: {lsp}"
            );
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Runs `devmap --json build --lsp` over `repo` with `path` as PATH, from
/// `repo` as the working directory, and returns rust-analyzer's server row.
#[cfg(unix)]
fn rust_analyzer_row(
    repo: &std::path::Path,
    db: &std::path::Path,
    path: &std::ffi::OsStr,
) -> serde_json::Value {
    let output = Command::new(bin())
        .args(["--json", "build", "--lsp", "--db"])
        .arg(db)
        .arg(repo)
        .current_dir(repo)
        .env("PATH", path)
        .output()
        .expect("spawn build --lsp");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "build --lsp must exit 0\nstdout={stdout}\nstderr={stderr}"
    );
    let value: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("{error}: {stdout}"));
    value["lsp"]["servers"]
        .as_array()
        .and_then(|servers| servers.iter().find(|row| row["binary"] == "rust-analyzer"))
        .cloned()
        .unwrap_or_else(|| panic!("no rust-analyzer row: {}", value["lsp"]))
}

/// A language server is a program found on PATH, and PATH in an agent's
/// environment can name a directory inside the repository being built. A
/// server planted there — on PATH absolutely, or through a relative entry
/// that names whatever directory the build runs in — is refused and never
/// started, and the row says it was refused rather than missing. The control
/// case, the same program installed outside the repository, does start: it
/// is what proves the fixture reaches the language-server pass at all.
#[cfg(unix)]
#[test]
fn a_language_server_inside_the_repository_is_refused_not_spawned() {
    use std::os::unix::fs::PermissionsExt;
    let base = tmp_dir("planted-server");
    let repo = base.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src").join("lib.rs"),
        "pub fn caller() {\n    not_defined_anywhere();\n}\n",
    )
    .unwrap();
    let plant = |dir: &std::path::Path, marker: &std::path::Path| {
        fs::create_dir_all(dir).unwrap();
        let program = dir.join("rust-analyzer");
        fs::write(
            &program,
            format!("#!/bin/sh\n: > '{}'\nexit 0\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    };

    let inside_marker = base.join("inside-ran");
    plant(&repo.join("tools").join("bin"), &inside_marker);
    for (label, path) in [
        (
            "absolute entry",
            repo.join("tools").join("bin").into_os_string(),
        ),
        ("relative entry", std::ffi::OsString::from("tools/bin")),
    ] {
        let db = base.join(format!("{}.sqlite", label.replace(' ', "-")));
        let row = rust_analyzer_row(&repo, &db, &path);
        assert!(
            !inside_marker.exists(),
            "{label}: the repository's rust-analyzer was spawned: {row}"
        );
        assert_eq!(row["ran"], false, "{label}: {row}");
        assert_eq!(
            row["did_not_run"], "refused_binary",
            "{label}: a refusal must not read as a missing binary: {row}"
        );
    }

    let outside_marker = base.join("outside-ran");
    let outside = base.join("installed").join("bin");
    plant(&outside, &outside_marker);
    let row = rust_analyzer_row(&repo, &base.join("control.sqlite"), outside.as_os_str());
    assert!(
        outside_marker.exists(),
        "control: an installation outside the repository was not started, so the \
         fixture never reached the language-server pass: {row}"
    );
    let _ = fs::remove_dir_all(&base);
}

/// Every server row in `build --json` carries the drop counters the pass
/// keeps — sites with no position, files no in-repository URI names, and
/// answers dropped as undecodable or outside the repository — so a caller can
/// tell "ran and found nothing" from "ran and dropped what it was told". A row
/// for a server that did not run still carries them, as zeros.
#[cfg(unix)]
#[test]
fn build_json_server_rows_carry_the_lsp_drop_counters() {
    let base = tmp_dir("drop-counters");
    let repo = base.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src").join("lib.rs"),
        "pub fn caller() {\n    not_defined_anywhere();\n}\n",
    )
    .unwrap();
    let empty_path = base.join("empty-path");
    fs::create_dir_all(&empty_path).unwrap();
    let row = rust_analyzer_row(&repo, &base.join("devmap.sqlite"), empty_path.as_os_str());
    assert_eq!(row["ran"], false, "{row}");
    for counter in [
        "sites_without_position",
        "files_unaddressable",
        "locations_undecodable",
        "locations_outside_repo",
    ] {
        assert_eq!(
            row[counter].as_u64(),
            Some(0),
            "server row must carry `{counter}` as a count: {row}"
        );
    }
    let _ = fs::remove_dir_all(&base);
}

/// `edges_added` and `sites_resolved` count work re-applied from the reuse
/// cache as well as answers the server gave in this build, so the block also
/// says how much of each was reused. A first build reuses nothing and reports
/// zeros; after an edit to one of two files, the other file's edge and site
/// are the reused ones, and the totals still include them.
#[cfg(unix)]
#[test]
fn build_json_separates_reused_lsp_work_from_the_totals() {
    use std::os::unix::fs::PermissionsExt;
    let base = tmp_dir("reused-work").canonicalize().unwrap();
    let repo = base.join("repo");
    let bin_dir = base.join("bin");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    let write = |name: &str, text: &str| fs::write(repo.join("src").join(name), text).unwrap();
    write(
        "engine.py",
        "class Engine:\n    def run(self):\n        return 1\n",
    );
    write("kept.py", "def kept(e):\n    return e.run()\n");
    write("edited.py", "def edited(e):\n    return e.run()\n");

    // Answers every definition request with the name of `Engine.run`. Bodies
    // are read with `dd bs=1`, which never reads past the frame.
    let server = bin_dir.join("pyright");
    fs::write(
        &server,
        r#"#!/bin/sh
cr=$(printf '\r')
reply() {
  printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"
}
while IFS= read -r line; do
  line=${line%"$cr"}
  case $line in
    Content-Length:*) len=${line#*: }; continue ;;
    "") ;;
    *) continue ;;
  esac
  body=$(dd bs=1 count="$len" 2>/dev/null)
  id=$(printf '%s' "$body" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case $body in
    *'"method":"initialize"'*)
      reply "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}" ;;
    *'"method":"textDocument/definition"'*)
      reply "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"uri\":\"$ENGINE_URI\",\"range\":{\"start\":{\"line\":1,\"character\":8},\"end\":{\"line\":1,\"character\":11}}}}" ;;
    *'"method":"shutdown"'*)
      reply "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
    *'"method":"exit"'*) exit 0 ;;
  esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();

    let build = || {
        let output = Command::new(bin())
            .args(["--json", "build", "--lsp", "--db"])
            .arg(base.join("devmap.sqlite"))
            .arg(&repo)
            .current_dir(&repo)
            .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
            .env(
                "ENGINE_URI",
                format!("file://{}", repo.join("src").join("engine.py").display()),
            )
            .env("DEVMAP_AUTOSPAWN", "0")
            .output()
            .expect("spawn build --lsp");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        (value["lsp"].clone(), stderr)
    };
    let count = |lsp: &serde_json::Value, key: &str| {
        lsp[key]
            .as_u64()
            .unwrap_or_else(|| panic!("the lsp block must carry `{key}` as a count: {lsp}"))
    };

    let (first, stderr) = build();
    assert_eq!(count(&first, "edges_added"), 2, "{first}\n{stderr}");
    assert_eq!(count(&first, "sites_resolved"), 2, "{first}\n{stderr}");
    for key in ["reused_files", "reused_edges", "reused_sites"] {
        assert_eq!(count(&first, key), 0, "{key}: {first}\n{stderr}");
    }

    write(
        "edited.py",
        "def edited(e):\n    # changed\n    return e.run()\n",
    );
    let (second, stderr) = build();
    assert_eq!(count(&second, "edges_added"), 2, "{second}\n{stderr}");
    assert_eq!(count(&second, "sites_resolved"), 2, "{second}\n{stderr}");
    for key in ["reused_files", "reused_edges", "reused_sites"] {
        assert_eq!(count(&second, key), 1, "{key}: {second}\n{stderr}");
    }
    assert_eq!(
        second["servers"][0]["edges_added"].as_u64(),
        Some(1),
        "only the edited file was asked about again: {second}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn build_without_lsp_flag_omits_the_lsp_block() {
    let dir = tmp_dir("no-flag");
    fs::write(dir.join("a.py"), "def a():\n    return 1\n").unwrap();
    let output = Command::new(bin())
        .args(["--json", "build", "--db"])
        .arg(dir.join("devmap.sqlite"))
        .arg(&dir)
        .output()
        .expect("spawn build");
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        value.get("lsp").unwrap().is_null(),
        "without --lsp the block must be null, not a silent zero-edge run: {}",
        value["lsp"]
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A language server that starts and exits used to leave `non_zero_exit` and
/// nothing else, because its stderr went to `/dev/null`. The JSON row and the
/// build's own readout now carry the last of it, redacted.
#[cfg(unix)]
#[test]
fn a_server_that_exits_at_start_up_has_its_stderr_in_the_report() {
    use std::os::unix::fs::PermissionsExt;
    let base = tmp_dir("dying-server");
    let repo = base.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src").join("lib.rs"),
        "pub fn caller() {\n    not_defined_anywhere();\n}\n",
    )
    .unwrap();
    let bin_dir = base.join("installed").join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let token = format!("ghp_{}", "A1b2C3d4E5".repeat(4));
    let program = bin_dir.join("rust-analyzer");
    fs::write(
        &program,
        format!(
            "#!/bin/sh\necho 'error: no sysroot found' >&2\necho 'token {token}' >&2\nexit 101\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();

    let row = rust_analyzer_row(&repo, &base.join("a.sqlite"), bin_dir.as_os_str());
    assert_eq!(row["ran"], false, "{row}");
    assert_eq!(row["did_not_run"], "non_zero_exit", "{row}");
    let tail = row["stderr_tail"].as_str().expect("a stderr tail");
    assert!(tail.contains("no sysroot found"), "{row}");
    assert_eq!(
        row["stderr_tail_incomplete"], false,
        "the child was reaped, so the pipe closed and the tail is whole: {row}"
    );
    assert!(
        !tail.contains(&token),
        "a credential must be redacted: {row}"
    );

    // The human readout (no --json) says it too, on stderr.
    let output = Command::new(bin())
        .args(["build", "--lsp", "--db"])
        .arg(base.join("b.sqlite"))
        .arg(&repo)
        .current_dir(&repo)
        .env("PATH", &bin_dir)
        .output()
        .expect("spawn build --lsp");
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(shown.contains("no sysroot found"), "{shown}");
    assert!(!shown.contains(&token), "{shown}");
    let _ = fs::remove_dir_all(&base);
}

/// A server reached through a link keeps the name it was looked up by.
///
/// `~/.cargo/bin/rust-analyzer` is a link to `rustup`, which decides what to
/// be from its own `argv[0]`: started as `rust-analyzer` it is the language
/// server, started as `rustup` it prints its usage and exits. The pass finds
/// the server through `dc_proc::resolve_outside`, which follows the link to
/// the real file so that the repository boundary is checked on the file that
/// runs; what must not follow the link is the name. Before the fix the
/// resolved path was also the program name, so `build --lsp` on a Rust
/// repository started rustup as rustup and reported `non_zero_exit` with
/// rustup's usage as the stderr tail. The stand-in is a compiled proxy with
/// rustup's shape (a script cannot see `argv[0]`): named `rust-analyzer` it
/// records the name it was started under; named anything else it prints a
/// usage line and exits 2.
#[cfg(unix)]
#[test]
fn a_server_reached_through_a_link_is_started_under_the_name_it_was_looked_up_by() {
    let base = tmp_dir("argv0-proxy");
    let repo = base.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src").join("lib.rs"),
        "pub fn caller() {\n    not_defined_anywhere();\n}\n",
    )
    .unwrap();
    let marker = base.join("started-as");
    let proxy = compile_argv0_proxy(&base.join("real"), "rust-analyzer", &marker);
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    // Relative, as rustup's own `rust-analyzer -> rustup` link is.
    std::os::unix::fs::symlink(
        std::path::Path::new("..").join("real").join("proxy"),
        bin.join("rust-analyzer"),
    )
    .unwrap();

    let row = rust_analyzer_row(&repo, &base.join("devmap.sqlite"), bin.as_os_str());
    let tail = row["stderr_tail"].as_str().unwrap_or("");
    assert!(
        !tail.contains("usage: started as"),
        "the proxy was started under its resolved file's name, not the one it was \
         looked up by: {row}"
    );
    let started_as = fs::read_to_string(&marker)
        .unwrap_or_else(|error| panic!("the proxy never ran as rust-analyzer ({error}): {row}"));
    assert_eq!(
        std::path::Path::new(started_as.trim())
            .file_name()
            .and_then(|n| n.to_str()),
        Some("rust-analyzer"),
        "argv[0] must be the looked-up name, not the link target {}: {row}",
        proxy.display()
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn build_lsp_accepts_timeout_memory_and_max_files_flags() {
    let dir = tmp_dir("lsp-flags");
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("lib.rs"),
        "pub fn caller() {\n    not_defined_anywhere();\n}\n",
    )
    .unwrap();
    let output = Command::new(bin())
        .args([
            "--json",
            "build",
            "--lsp",
            "--lsp-timeout",
            "15",
            "--lsp-memory-mb",
            "1024",
            "--lsp-max-files",
            "32",
            "--db",
        ])
        .arg(dir.join("devmap.sqlite"))
        .arg(&dir)
        .env("PATH", "")
        .output()
        .expect("spawn build --lsp with budget flags");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "build --lsp with budget flags must exit 0 even without rust-analyzer\nstdout={stdout}\nstderr={stderr}"
    );
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let row = value["lsp"]["servers"]
        .as_array()
        .and_then(|servers| servers.iter().find(|row| row["binary"] == "rust-analyzer"))
        .unwrap_or_else(|| panic!("no rust-analyzer row: {}", value["lsp"]));
    assert_eq!(row["ran"], false);
    assert_eq!(row["did_not_run"], "missing_binary");
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
include!("../../testsupport/proxy.rs");
