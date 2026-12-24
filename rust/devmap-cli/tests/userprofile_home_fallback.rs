//! End-to-end subprocess tests for `USERPROFILE` home-directory fallback when
//! `HOME` is unset or empty. Each test spawns `devmap` in its own child process
//! so the test binary's own environment is never mutated.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-userprofile-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

fn devmap_with_home_vars(cwd: &Path, home: Option<&str>, userprofile: Option<&Path>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_devmap"));
    cmd.current_dir(cwd)
        .env_remove("DEVMAP_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("HOME")
        .env_remove("USERPROFILE");
    if let Some(home) = home {
        cmd.env("HOME", home);
    }
    if let Some(userprofile) = userprofile {
        cmd.env("USERPROFILE", userprofile);
    }
    cmd
}

fn run_doctor_with_home_vars(cwd: &Path, home: Option<&str>, userprofile: Option<&Path>) -> Value {
    let out = devmap_with_home_vars(cwd, home, userprofile)
        .args(["--json", "doctor"])
        .output()
        .expect("doctor runs");
    assert!(
        out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.lines().next().unwrap()).expect("doctor json")
}

#[test]
fn doctor_duplicate_skills_warning_falls_back_to_userprofile_when_home_unset_or_empty() {
    let base = scratch("doctor-skills");
    let fake_home = base.join("home");
    let repo_root = base.join("repo");

    // Build an enabled DevMap Claude plugin under fake_home/.claude.
    let claude_dir = fake_home.join(".claude");
    let plugins_dir = claude_dir.join("plugins");
    let install_dir = plugins_dir
        .join("cache")
        .join("devmap-local")
        .join("devmap")
        .join("1.0.0");
    let skill_names = [
        "devmap",
        "devmap-exploring",
        "devmap-debugging",
        "devmap-impact",
        "devmap-refactoring",
    ];
    for name in skill_names {
        let skill_dir = install_dir.join("skills").join(name);
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "# skill\n").unwrap();
    }
    let plugin_key = "devmap@devmap-local";
    fs::write(
        plugins_dir.join("installed_plugins.json"),
        json!({
            "plugins": {
                plugin_key: [{ "installPath": install_dir.to_string_lossy() }]
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        json!({
            "enabledPlugins": {
                plugin_key: true
            }
        })
        .to_string(),
    )
    .unwrap();

    // Plant a duplicate project skill in repo_root/.claude/skills/.
    let dup_skill_dir = repo_root
        .join(".claude")
        .join("skills")
        .join(skill_names[0]);
    fs::create_dir_all(&dup_skill_dir).unwrap();
    fs::write(dup_skill_dir.join("SKILL.md"), "# duplicate\n").unwrap();

    // 1. HOME unset, USERPROFILE set -> duplicate_skills_warning detected.
    let unset_payload = run_doctor_with_home_vars(&repo_root, None, Some(&fake_home));
    assert!(
        unset_payload["duplicate_skills_warning"].as_str().is_some(),
        "expected duplicate_skills_warning when HOME is unset and USERPROFILE is set; got {unset_payload}"
    );

    // 2. HOME empty, USERPROFILE set -> duplicate_skills_warning detected.
    let empty_payload = run_doctor_with_home_vars(&repo_root, Some(""), Some(&fake_home));
    assert!(
        empty_payload["duplicate_skills_warning"].as_str().is_some(),
        "expected duplicate_skills_warning when HOME is empty and USERPROFILE is set; got {empty_payload}"
    );

    // 3. Both HOME and USERPROFILE unset -> degrades safely with no warning.
    let none_payload = run_doctor_with_home_vars(&repo_root, None, None);
    assert!(
        none_payload["duplicate_skills_warning"].is_null(),
        "expected null duplicate_skills_warning when both HOME and USERPROFILE are unset; got {none_payload}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn implicit_build_refuses_userprofile_as_home_when_home_unset_or_empty() {
    let base = scratch("unsafe-root");
    let fake_home = base.join("home");
    fs::create_dir_all(&fake_home).unwrap();

    for home_var in [None, Some("")] {
        let out = devmap_with_home_vars(&fake_home, home_var, Some(&fake_home))
            .arg("build")
            .output()
            .expect("devmap build runs");
        assert!(
            !out.status.success(),
            "expected devmap build to refuse indexing USERPROFILE (home={home_var:?})"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("refusing to index"),
            "wrong refusal: {stderr}"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn user_scope_integration_writes_under_userprofile_when_home_unset_or_empty() {
    let base = scratch("user-scope");
    for (index, home_var) in [None, Some("")].into_iter().enumerate() {
        let fake_home = base.join(format!("home{index}"));
        fs::create_dir_all(&fake_home).unwrap();
        let out = devmap_with_home_vars(&base, home_var, Some(&fake_home))
            .args(["--json", "integrate", "cursor", "--scope", "user"])
            .output()
            .expect("integrate runs");
        assert!(
            out.status.success(),
            "integrate failed (home={home_var:?}): {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            fake_home.join(".cursor").join("mcp.json").is_file(),
            "home={home_var:?}"
        );
    }

    let out = devmap_with_home_vars(&base, None, None)
        .args(["integrate", "cursor", "--scope", "user"])
        .output()
        .expect("integrate runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("HOME and USERPROFILE"),
        "the error must name both variables: {stderr}"
    );

    let _ = fs::remove_dir_all(&base);
}

/// A home directory kept under git is not a repository that could plant a
/// hook command, whichever variable names it.
#[test]
fn a_git_tracked_userprofile_is_not_the_repository_a_command_lands_in() {
    let fake_home = scratch("git-home");
    fs::create_dir_all(fake_home.join(".git")).unwrap();
    // Not installed yet: `--binary` is judged by where it will land.
    let binary = fake_home.join("bin").join("devmap");
    let hooks = |userprofile: Option<&Path>| {
        devmap_with_home_vars(&fake_home, None, userprofile)
            .args(["claude", "hooks", "--binary"])
            .arg(&binary)
            .output()
            .expect("claude hooks runs")
    };

    let known = hooks(Some(&fake_home));
    assert!(
        known.status.success(),
        "{}",
        String::from_utf8_lossy(&known.stderr)
    );
    let unknown = hooks(None);
    assert!(!unknown.status.success());
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(stderr.contains("inside the repository"), "{stderr}");

    let _ = fs::remove_dir_all(&fake_home);
}
