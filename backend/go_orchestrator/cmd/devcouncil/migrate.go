package main

import (
	"errors"
	"sort"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

const migrateHelp = `devcouncil migrate — auditable, reversible migrations

Usage:
  devcouncil migrate claude-plugin [--project-root DIR] [--dry-run|--apply] [--json] [--devmap-bin PATH]

Back up and retire duplicate project/user-scope Claude MCP entries and
receipt-verified .claude/skills/ copies once the DevMap Claude plugin is
installed and enabled.

Defaults to read-only preview (--dry-run) unless --apply is passed.
On --apply, affected files are snapshotted into
.devcouncil/backups/claude-plugin-migration-<timestamp>/ before retirement.
`

func runMigrate(args []string) int {
	if len(args) < 1 {
		console.Error(migrateHelp)
		return 2
	}
	switch args[0] {
	case "-h", "--help", "help":
		console.Error(migrateHelp)
		return 0
	case "claude-plugin":
		return runMigrateClaudePlugin(args[1:])
	default:
		console.Errorf("unknown migrate target: %s\n", args[0])
		console.Error(migrateHelp)
		return 2
	}
}

func runMigrateClaudePlugin(args []string) int {
	root := ""
	devmapBin := ""
	jsonOut := false
	dryRun := false
	apply := false

	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-h", "--help":
			console.Error(migrateHelp)
			return 0
		case "--dry-run":
			dryRun = true
		case "--apply":
			apply = true
		case "--json":
			jsonOut = true
		case "--project-root":
			i++
			r, ok := projectRootFlag(args, i)
			if !ok {
				return 2
			}
			root = r
		case "--devmap-bin":
			i++
			if i >= len(args) {
				console.Errorln("--devmap-bin needs a path")
				return 2
			}
			devmapBin = args[i]
		default:
			console.Errorf("unknown flag: %s\n", args[i])
			return 2
		}
	}
	if dryRun && apply {
		console.Errorln("conflicting modes: --dry-run and --apply; pass one")
		return 2
	}

	resolvedRoot, err := resolveRoot(root)
	if err != nil {
		console.Errorf("migrate claude-plugin: %v\n", err)
		return 2
	}
	runnable, err := devmap.ResolveOutside(devmapBin, resolvedRoot)
	if err != nil {
		console.Errorf("migrate claude-plugin: %v\n", err)
		return 1
	}

	client := devmap.New(runnable, resolvedRoot)
	report, err := client.MigrateClaudePlugin(console.Context(), apply)
	if err != nil {
		console.Errorf("migrate claude-plugin: %v\n", err)
		var reported *devmap.Reported
		if errors.As(err, &reported) {
			return exitDevmapRefused
		}
		return 1
	}

	if jsonOut {
		if err := console.JSON(report); err != nil {
			console.Errorln(err)
			return 1
		}
		return 0
	}

	printMigrateClaudePlugin(report)
	return 0
}

func printMigrateClaudePlugin(r *devmap.ClaudePluginMigrationReport) {
	console.Printf("migrate claude-plugin (%s):\n", r.Mode)
	console.Printf("  plugin mcp: %s\n", r.PluginMCP)
	if r.PluginSkills != nil && *r.PluginSkills != "" {
		console.Printf("  plugin skills: %s\n", *r.PluginSkills)
	}
	if r.BackupDir != nil && *r.BackupDir != "" {
		console.Printf("  backup dir: %s\n", *r.BackupDir)
		keys := make([]string, 0, len(r.Backups))
		for k := range r.Backups {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			console.Printf("    backup: %s -> %s\n", k, r.Backups[k])
		}
	}
	if len(r.RetiredMCP) == 0 && len(r.RetiredSkills) == 0 {
		console.Println("  no owned duplicate MCP entries or skills to retire")
	} else {
		for _, entry := range r.RetiredMCP {
			verb := "would retire"
			if entry.Removed {
				verb = "retired"
			}
			console.Printf("  %s mcp (%s): %s — %s\n", verb, entry.Scope, entry.Path, entry.Reason)
		}
		for _, skill := range r.RetiredSkills {
			verb := "would retire"
			if skill.Removed {
				verb = "retired"
			}
			console.Printf("  %s skill (%s): %s\n", verb, skill.Skill, skill.Path)
		}
		if r.ReceiptUpdated {
			console.Println("  updated .devcouncil-skills.json")
		}
	}
	for _, followup := range r.ManualFollowups {
		console.Printf("  manual follow-up (%s): %s — %s\n", followup.Kind, followup.Path, followup.Reason)
	}
}
