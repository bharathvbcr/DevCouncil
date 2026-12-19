//! Every skill DevCouncil ships names only DevMap commands and MCP tools that
//! exist, and carries no link that breaks once it is installed.
//!
//! The generated guide has had this check for a while
//! (`standalone_namespace::every_command_the_guide_names_is_a_real_subcommand`);
//! the skills did not, though they are read the same way — literally, by an
//! agent with no other source. That covers the five DevMap skills and the
//! eighteen in DevCouncil's library, which `devcouncil skills scaffold`
//! installs. The library's `devcouncil` commands and `devcouncil_*` tools are
//! held to the host's dispatch table on the Go side
//! (`cmd/devcouncil/liveness_test.go`); this is the DevMap half.
//!
//! Skills are copied into `.claude/skills/<name>/SKILL.md` and the like, so a
//! relative link that resolves in this repository resolves to nothing there.
//! None is allowed.

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

/// (label, text) for every shipped skill, with how many of each kind were
/// found so an empty glob cannot pass.
fn shipped_skills() -> Vec<(String, String)> {
    let root = repo_root();
    let mut out = Vec::new();
    let devmap_skills = root.join("rust/devmap-cli/skills");
    for entry in std::fs::read_dir(&devmap_skills).expect("devmap skills dir") {
        let path = entry.expect("entry").path().join("SKILL.md");
        if path.is_file() {
            out.push((
                path.strip_prefix(&root).unwrap().display().to_string(),
                std::fs::read_to_string(&path).expect("read skill"),
            ));
        }
    }
    let devmap_count = out.len();
    assert_eq!(
        devmap_count, 5,
        "expected the five DevMap skills, found {devmap_count}"
    );
    let library = root.join("backend/go_orchestrator/devcouncil/skills/library");
    for entry in std::fs::read_dir(&library).expect("library dir") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|e| e == "md") {
            out.push((
                path.strip_prefix(&root).unwrap().display().to_string(),
                std::fs::read_to_string(&path).expect("read skill"),
            ));
        }
    }
    assert_eq!(
        out.len() - devmap_count,
        18,
        "expected the eighteen library skills (skills.TestEmbeddedLibraryHasEighteenSkills)"
    );
    out
}

/// The contents of every inline code span, outside fenced code too: a fenced
/// `devmap foo` is as much an instruction as an inline one.
fn code_spans(text: &str) -> Vec<String> {
    let mut spans = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced.toggle();
            continue;
        }
        if fenced {
            spans.push(trimmed.trim_start_matches("$ ").to_string());
            continue;
        }
        let mut parts = line.split('`');
        parts.next();
        while let (Some(inside), Some(_)) = (parts.next(), parts.next()) {
            spans.push(inside.to_string());
        }
    }
    spans
}

fn known_subcommands() -> Vec<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--help")
        .env("DEVMAP_AUTOSPAWN", "0")
        .output()
        .expect("devmap --help");
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    let mut names: Vec<String> = help
        .lines()
        .skip_while(|l| !l.starts_with("Commands:"))
        .skip(1)
        .take_while(|l| l.starts_with("  "))
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect();
    // Visible aliases are subcommands too: `Commands:` lists them on the
    // line of the command they alias, as `[aliases: a, b]`.
    for line in help.lines() {
        if let Some(rest) = line.split("[aliases: ").nth(1) {
            for alias in rest.trim_end_matches(']').split(", ") {
                names.push(alias.trim().to_string());
            }
        }
    }
    assert!(
        names.len() >= 10,
        "could not read the subcommands from --help:\n{help}"
    );
    names
}

#[test]
fn every_devmap_command_a_shipped_skill_names_is_a_real_subcommand() {
    let known = known_subcommands();
    let mut seen = 0usize;
    for (label, text) in shipped_skills() {
        for span in code_spans(&text) {
            for segment in span.split(['|', ';', '&']) {
                let mut words = segment.split_whitespace();
                if words.next() != Some("devmap") {
                    continue;
                }
                let Some(word) = words.next() else { continue };
                if word.starts_with('-') || word.starts_with('<') {
                    continue;
                }
                seen += 1;
                assert!(
                    known.iter().any(|k| k == word),
                    "{label} tells an agent to run `devmap {word}`, which is not a subcommand \
                     (known: {known:?})"
                );
            }
        }
    }
    assert!(
        seen >= 20,
        "expected the skills to name many devmap commands, found {seen}"
    );
}

#[test]
fn every_devmap_tool_a_shipped_skill_names_is_served() {
    let mut seen = 0usize;
    for (label, text) in shipped_skills() {
        for span in code_spans(&text) {
            let span = span.trim();
            if !span.starts_with("devmap_")
                || !span.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            {
                continue;
            }
            seen += 1;
            assert!(
                devmap_serve::mcp::TOOL_NAMES.contains(&span),
                "{label} names the MCP tool `{span}`, which the server does not serve \
                 (served: {:?})",
                devmap_serve::mcp::TOOL_NAMES
            );
        }
    }
    assert!(
        seen >= 8,
        "expected the skills to name the MCP tools, found {seen}"
    );
}

#[test]
fn no_shipped_skill_carries_a_link_that_breaks_once_installed() {
    for (label, text) in shipped_skills() {
        for (index, _) in text.match_indices("](") {
            let target = text[index + 2..].split(')').next().unwrap_or("");
            let absolute = target.starts_with("https://")
                || target.starts_with("http://")
                || target.starts_with("mailto:")
                || target.starts_with('#');
            assert!(
                absolute,
                "{label} links to `{target}`, which resolves against this repository and \
                 to nothing in the directory the skill is installed into"
            );
        }
    }
}

fn help_for(subcommand: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args([subcommand, "--help"])
        .env("DEVMAP_AUTOSPAWN", "0")
        .output()
        .expect("devmap <cmd> --help");
    assert!(output.status.success(), "devmap {subcommand} --help failed");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The Code Mode recipe is JavaScript, so the span reader above skips it (its
/// lines start with `const`, not `devmap`). It is held here instead: short,
/// fanned out, returning the counts that say whether a list was cut, and
/// naming only subcommands and flags the built binary accepts.
#[test]
fn the_code_mode_recipe_is_short_and_names_only_real_commands_and_flags() {
    let root = repo_root();
    let text = std::fs::read_to_string(root.join("rust/devmap-cli/skills/devmap/SKILL.md"))
        .expect("read devmap skill");
    let section = text
        .split("## Code Mode")
        .nth(1)
        .expect("the devmap skill carries a Code Mode section");
    let recipe = section
        .split("```js\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("the Code Mode section carries a ```js recipe");
    let lines = recipe.lines().count();
    assert!(
        lines <= 15,
        "the recipe is {lines} lines; keep it at 15 or fewer:\n{recipe}"
    );
    assert!(
        recipe.contains("Promise.all("),
        "the recipe must fan out:\n{recipe}"
    );
    assert!(
        recipe.contains(".json()"),
        "the recipe must parse JSON:\n{recipe}"
    );
    for key in ["total:", "truncated:", "walk_incomplete:"] {
        assert!(
            recipe.contains(key),
            "the recipe must return `{key}`:\n{recipe}"
        );
    }

    let known = known_subcommands();
    let subcommands: Vec<&str> = recipe
        .split("q(['")
        .skip(1)
        .filter_map(|rest| rest.split('\'').next())
        .collect();
    assert!(
        subcommands.len() >= 2,
        "the recipe must fan out at least two queries:\n{recipe}"
    );
    let template = recipe
        .lines()
        .find(|l| l.contains("$`devmap"))
        .expect("the recipe runs devmap through `$`");
    let flags: Vec<&str> = template
        .split(['`', ' '])
        .filter(|w| w.starts_with("--"))
        .collect();
    assert!(flags.contains(&"--json"), "{template}");
    assert!(flags.contains(&"--root"), "{template}");
    for subcommand in subcommands {
        assert!(
            known.iter().any(|k| k == subcommand),
            "the recipe runs `devmap {subcommand}`, which is not a subcommand"
        );
        let help = help_for(subcommand);
        for flag in &flags {
            assert!(
                help.contains(&format!("{flag} ")) || help.contains(&format!("{flag}\n")),
                "the recipe passes `{flag}` to `devmap {subcommand}`, which its --help does not \
                 list:\n{help}"
            );
        }
    }
}

#[test]
fn the_span_reader_sees_what_an_agent_sees() {
    let spans =
        code_spans("run `devmap status --json` then\n```sh\n$ devmap paths --json\n```\n`x`");
    assert_eq!(spans, ["devmap status --json", "devmap paths --json", "x"]);
}

/// (label, text) for every shipped agent definition across Claude, Codex,
/// plugin, and Antigravity mirrors.
fn agent_definitions() -> Vec<(String, String)> {
    let root = repo_root();
    let dirs = [
        (".claude/agents", "md"),
        (".codex/agents", "toml"),
        (".devcouncil/claude-plugin/devcouncil/agents", "md"),
        ("backend/go_orchestrator/devcouncil/agents/library", "md"),
    ];
    let mut out = Vec::new();
    for (rel_dir, ext) in dirs {
        let dir = root.join(rel_dir);
        let mut count = 0usize;
        for entry in std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("read agent dir {}: {e}", dir.display()))
        {
            let path = entry.expect("entry").path();
            if path.is_file() && path.extension().is_some_and(|e| e == ext) {
                count += 1;
                out.push((
                    path.strip_prefix(&root).unwrap().display().to_string(),
                    std::fs::read_to_string(&path).expect("read agent def"),
                ));
            }
        }
        assert!(
            count >= 3,
            "expected at least 3 agent definitions in {rel_dir}, found {count}"
        );
    }
    out
}

/// Extracts every `devmap_<ident>` MCP tool name appearing in an agent
/// definition — both in inline code spans (`devmap_access`) and in prefixed
/// YAML `tools:` grants (`mcp__devmap__devmap_access`).
fn extract_devmap_tool_names(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let needle = b"devmap_";
    let mut tools = Vec::new();
    let mut i = 0usize;
    while i + needle.len() < bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric()
                    || (bytes[i - 1] == b'_' && (i < 2 || bytes[i - 2] != b'_')));
            let next = bytes[i + needle.len()];
            if !prev_is_ident && next.is_ascii_lowercase() {
                let mut end = i + needle.len();
                while end < bytes.len()
                    && (bytes[end].is_ascii_lowercase()
                        || bytes[end].is_ascii_digit()
                        || bytes[end] == b'_')
                {
                    end += 1;
                }
                tools.push(text[i..end].to_string());
                i = end;
                continue;
            }
        }
        i += 1;
    }
    tools
}

#[test]
fn every_devmap_tool_in_agent_definitions_is_served() {
    let mut seen = 0usize;
    for (label, text) in agent_definitions() {
        for tool in extract_devmap_tool_names(&text) {
            seen += 1;
            assert!(
                devmap_serve::mcp::TOOL_NAMES.contains(&tool.as_str()),
                "{label} names the DevMap MCP tool `{tool}`, which the server does not serve \
                 (served: {:?})",
                devmap_serve::mcp::TOOL_NAMES
            );
        }
    }
    assert!(
        seen >= 20,
        "expected agent definitions to name many devmap_* tools, found {seen}"
    );
}
