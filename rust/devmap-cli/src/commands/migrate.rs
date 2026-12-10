use std::path::PathBuf;

use clap::Subcommand;

use crate::cli::{default_root_hint, Cli};
use crate::migrate;
use crate::output::emit_json;

#[derive(clap::Args)]
#[group(id = "Migrate")]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) action: MigrateAction,
}

#[derive(Subcommand)]
pub(crate) enum MigrateAction {
    /// Back up and retire duplicate project/user-scope Claude MCP entries and
    /// receipt-verified `.claude/skills/` copies beside an enabled Dev Map
    /// Claude plugin. Defaults to read-only preview unless `--apply` is given.
    #[command(name = "claude-plugin")]
    ClaudePlugin {
        /// Repository root to migrate (defaults to the current worktree).
        #[arg(long, default_value_os_t = default_root_hint())]
        project_root: PathBuf,
        /// Preview what `--apply` would back up and retire without modifying disk
        /// (default when neither `--dry-run` nor `--apply` is passed).
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        /// Create backups under `.devcouncil/backups/` and retire owned duplicates.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
    },
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    match &args.action {
        MigrateAction::ClaudePlugin {
            project_root,
            dry_run: _,
            apply,
        } => {
            let report = migrate::migrate_claude_plugin(project_root, *apply)?;
            if cli.json {
                emit_json(cli, &report.to_json())?;
            } else {
                outln!("migrate claude-plugin ({}):", report.mode);
                outln!("  plugin mcp: {}", report.plugin_mcp);
                if let Some(skills_dir) = &report.plugin_skills {
                    outln!("  plugin skills: {skills_dir}");
                }
                if let Some(backup_dir) = &report.backup_dir {
                    outln!("  backup dir: {backup_dir}");
                    for (orig, backup) in &report.backups {
                        outln!("    backup: {orig} -> {backup}");
                    }
                }
                if report.retired_mcp.is_empty() && report.retired_skills.is_empty() {
                    outln!("  no owned duplicate MCP entries or skills to retire");
                } else {
                    for entry in &report.retired_mcp {
                        let verb = if entry.removed {
                            "retired"
                        } else {
                            "would retire"
                        };
                        outln!(
                            "  {verb} mcp ({}): {} — {}",
                            entry.scope,
                            entry.path,
                            entry.reason
                        );
                    }
                    for skill in &report.retired_skills {
                        let verb = if skill.removed {
                            "retired"
                        } else {
                            "would retire"
                        };
                        outln!("  {verb} skill ({}): {}", skill.skill, skill.path);
                    }
                    if report.receipt_updated {
                        outln!("  updated .devcouncil-skills.json");
                    }
                }
                for followup in &report.manual_followups {
                    outln!(
                        "  manual follow-up ({}): {} — {}",
                        followup.kind,
                        followup.path,
                        followup.reason
                    );
                }
            }
            Ok(())
        }
    }
}
