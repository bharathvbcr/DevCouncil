package components

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/agents"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
)

// DriftItem describes one read-only drift finding with an exact remediation command.
type DriftItem struct {
	Kind    string `json:"kind"`
	Message string `json:"message"`
	Remedy  string `json:"remedy,omitempty"`
}

const maxDriftReceiptBytes = 1 << 20 // 1 MiB

type hashReceipt struct {
	Schema int               `json:"schema"`
	Files  map[string]string `json:"files"`
}

type integrateReceipt struct {
	Schema int      `json:"schema"`
	Host   string   `json:"host"`
	Wrote  []string `json:"wrote"`
}

// CheckReceiptDrift inspects $PREFIX/share/devcouncil/components.json read-only
// and reports corrupt receipts, missing binaries, PATH shadowing / prefix skew,
// missing/broken aliases, and remote release-tag skew against hostVersion.
func CheckReceiptDrift(prefix string, lookPath func(string) (string, error), hostVersion string) []DriftItem {
	if prefix == "" {
		prefix = DefaultPrefix()
	}
	if lookPath == nil {
		lookPath = Options{}.lookPath()
	}
	st, err := LoadState(prefix)
	if err != nil {
		return []DriftItem{{
			Kind:    "component_receipt",
			Message: err.Error(),
			Remedy:  "devcouncil install",
		}}
	}
	var items []DriftItem
	for _, c := range Catalog {
		rec, ok := st.Installed[c.ID]
		if !ok || st.IsDisabled(c.ID) {
			continue
		}
		binName := rustBinaryName(c.Binary)
		if c.ID == "host" {
			binName = hostBinaryName()
		}
		if _, statErr := os.Stat(rec.Binary); statErr != nil {
			items = append(items, DriftItem{
				Kind:    "component_receipt",
				Message: fmt.Sprintf("component %s is recorded at %s, but the binary is missing", c.ID, rec.Binary),
				Remedy:  fmt.Sprintf("devcouncil install %s", c.ID),
			})
			continue
		}
		found, lpErr := lookPath(binName)
		switch {
		case lpErr != nil:
			items = append(items, DriftItem{
				Kind:    "path_skew",
				Message: fmt.Sprintf("%s is installed at %s, but %s is not on PATH", c.ID, rec.Binary, binName),
				Remedy:  fmt.Sprintf("export PATH=%q:\"$PATH\"", filepath.Dir(rec.Binary)),
			})
		case !samePath(found, rec.Binary):
			items = append(items, DriftItem{
				Kind:    "path_skew",
				Message: fmt.Sprintf("%s resolves to %s on PATH instead of %s (prefix shadowing)", binName, found, rec.Binary),
				Remedy:  fmt.Sprintf("remove %s or place %s earlier in PATH, then re-run `devcouncil install %s`", found, filepath.Dir(rec.Binary), c.ID),
			})
		}
		if hostVersion != "" && rec.Source == PublicGit && strings.HasPrefix(rec.Ref, "tag v") {
			wantRef := "tag v" + hostVersion
			if rec.Ref != wantRef {
				items = append(items, DriftItem{
					Kind:    "component_receipt",
					Message: fmt.Sprintf("component %s was installed from %s, but this host is v%s", c.ID, rec.Ref, hostVersion),
					Remedy:  fmt.Sprintf("devcouncil install %s", c.ID),
				})
			}
		}
		bindir := filepath.Dir(rec.Binary)
		if runtime.GOOS != "windows" {
			for _, alias := range c.Aliases {
				linkPath := filepath.Join(bindir, alias)
				kind, linkErr := classifyComponentLink(linkPath, c.Binary)
				if linkErr != nil || kind != devLinkOurs {
					items = append(items, DriftItem{
						Kind:    "component_alias",
						Message: fmt.Sprintf("alias %s for %s is missing or does not point to %s", linkPath, c.ID, c.Binary),
						Remedy:  fmt.Sprintf("devcouncil install %s", c.ID),
					})
				}
			}
		}
	}
	return items
}

// CheckWorkspaceDrift inspects workspace receipts and embedded DevCouncil
// skills and Antigravity agents strictly read-only. It never creates or alters
// any file.
func CheckWorkspaceDrift(root string) []DriftItem {
	if root == "" {
		return nil
	}
	var items []DriftItem
	items = append(items, checkSkillsDrift(root)...)
	items = append(items, checkAgentsDrift(root)...)
	items = append(items, checkIntegrateReceiptsDrift(root)...)
	return items
}

func readFileBounded(path string, limit int64) ([]byte, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	data, err := io.ReadAll(io.LimitReader(f, limit+1))
	if err != nil {
		return nil, err
	}
	if int64(len(data)) > limit {
		return nil, fmt.Errorf("%s exceeds %d bytes", path, limit)
	}
	return data, nil
}

func sha256Hex(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func checkSkillsDrift(root string) []DriftItem {
	receiptPath := filepath.Join(root, ".devcouncil-skills.json")
	if _, err := os.Stat(receiptPath); err != nil {
		return nil
	}
	raw, err := readFileBounded(receiptPath, maxDriftReceiptBytes)
	if err != nil {
		return []DriftItem{{
			Kind:    "skills",
			Message: fmt.Sprintf("skills receipt %s could not be read: %v", receiptPath, err),
			Remedy:  "devmap skills install && devcouncil skills scaffold",
		}}
	}
	var rec hashReceipt
	if err := json.Unmarshal(raw, &rec); err != nil || rec.Files == nil {
		return []DriftItem{{
			Kind:    "skills",
			Message: fmt.Sprintf("skills receipt %s is malformed", receiptPath),
			Remedy:  "devmap skills install && devcouncil skills scaffold",
		}}
	}

	var receiptDrifted []string
	for rel, wantHash := range rec.Files {
		target := filepath.Join(root, filepath.FromSlash(rel))
		got, err := readFileBounded(target, maxDriftReceiptBytes)
		if err != nil || sha256Hex(got) != wantHash {
			receiptDrifted = append(receiptDrifted, rel)
		}
	}
	sort.Strings(receiptDrifted)

	// Also check DevCouncil's embedded domain skills against existing skill
	// destination directories when any DevCouncil skill is recorded in the
	// receipt (or any destination directory holds DevCouncil skills).
	var embeddedDrifted []string
	if embeddedSkills, loadErr := skills.Embedded.Load(); loadErr == nil {
		dests := []string{".claude/skills", ".cursor/skills", ".agents/skills"}
		var activeDests []string
		for _, d := range dests {
			if info, err := os.Stat(filepath.Join(root, filepath.FromSlash(d))); err == nil && info.IsDir() {
				activeDests = append(activeDests, d)
			}
		}
		// Only check DevCouncil domain skills if at least one domain skill is
		// tracked in the receipt or present under an active destination.
		hasDomainSkill := false
		for _, s := range embeddedSkills {
			for _, d := range activeDests {
				rel := d + "/" + s.Name + "/SKILL.md"
				if _, ok := rec.Files[rel]; ok {
					hasDomainSkill = true
					break
				}
				if _, err := os.Stat(filepath.Join(root, filepath.FromSlash(rel))); err == nil {
					hasDomainSkill = true
					break
				}
			}
			if hasDomainSkill {
				break
			}
		}
		if hasDomainSkill {
			for _, d := range activeDests {
				for _, s := range embeddedSkills {
					rel := d + "/" + s.Name + "/SKILL.md"
					got, err := readFileBounded(filepath.Join(root, filepath.FromSlash(rel)), maxDriftReceiptBytes)
					if err != nil || !bytes.Equal(got, s.Content) {
						embeddedDrifted = append(embeddedDrifted, rel)
					}
				}
			}
		}
	}
	sort.Strings(embeddedDrifted)

	var items []DriftItem
	if len(embeddedDrifted) > 0 {
		items = append(items, DriftItem{
			Kind:    "devcouncil_skills",
			Message: fmt.Sprintf("%d DevCouncil skill file(s) are missing or differ from this binary (%s)", len(embeddedDrifted), summarizePaths(embeddedDrifted)),
			Remedy:  "devcouncil skills scaffold",
		})
	}
	if len(receiptDrifted) > 0 {
		// Filter out paths already reported as embedded DevCouncil skill drift.
		embeddedSet := map[string]bool{}
		for _, p := range embeddedDrifted {
			embeddedSet[p] = true
		}
		var other []string
		for _, p := range receiptDrifted {
			if !embeddedSet[p] {
				other = append(other, p)
			}
		}
		if len(other) > 0 {
			items = append(items, DriftItem{
				Kind:    "skills",
				Message: fmt.Sprintf("%d skill file(s) recorded in .devcouncil-skills.json are missing or modified (%s)", len(other), summarizePaths(other)),
				Remedy:  "devmap skills install",
			})
		}
	}
	return items
}

func checkAgentsDrift(root string) []DriftItem {
	receiptPath := filepath.Join(root, ".devcouncil-agents.json")
	if _, err := os.Stat(receiptPath); err != nil {
		return nil
	}
	raw, err := readFileBounded(receiptPath, maxDriftReceiptBytes)
	if err != nil {
		return []DriftItem{{
			Kind:    "agents",
			Message: fmt.Sprintf("agents receipt %s could not be read: %v", receiptPath, err),
			Remedy:  "devcouncil integrate antigravity --apply",
		}}
	}
	var rec hashReceipt
	if err := json.Unmarshal(raw, &rec); err != nil || rec.Files == nil {
		return []DriftItem{{
			Kind:    "agents",
			Message: fmt.Sprintf("agents receipt %s is malformed", receiptPath),
			Remedy:  "devcouncil integrate antigravity --apply",
		}}
	}

	driftedSet := map[string]bool{}
	for rel, wantHash := range rec.Files {
		target := filepath.Join(root, filepath.FromSlash(rel))
		got, err := readFileBounded(target, maxDriftReceiptBytes)
		if err != nil || sha256Hex(got) != wantHash {
			driftedSet[rel] = true
		}
	}
	if set, loadErr := agents.Load(); loadErr == nil {
		for _, a := range set.Agents {
			rel := ".agents/agents/" + a.Name + ".md"
			got, err := readFileBounded(filepath.Join(root, filepath.FromSlash(rel)), maxDriftReceiptBytes)
			if err != nil || !bytes.Equal(got, a.Content) {
				driftedSet[rel] = true
			}
		}
		for _, r := range set.Rules {
			rel := ".agents/rules/" + r.Name + ".md"
			got, err := readFileBounded(filepath.Join(root, filepath.FromSlash(rel)), maxDriftReceiptBytes)
			if err != nil || !bytes.Equal(got, r.Content) {
				driftedSet[rel] = true
			}
		}
	}
	if len(driftedSet) == 0 {
		return nil
	}
	drifted := make([]string, 0, len(driftedSet))
	for rel := range driftedSet {
		drifted = append(drifted, rel)
	}
	sort.Strings(drifted)
	return []DriftItem{{
		Kind:    "agents",
		Message: fmt.Sprintf("%d Antigravity agent/rule file(s) in .devcouncil-agents.json are missing or differ from this binary (%s)", len(drifted), summarizePaths(drifted)),
		Remedy:  "devcouncil integrate antigravity --apply",
	}}
}

func checkIntegrateReceiptsDrift(root string) []DriftItem {
	entries, err := os.ReadDir(root)
	if err != nil {
		return nil
	}
	var items []DriftItem
	for _, entry := range entries {
		name := entry.Name()
		if !strings.HasPrefix(name, ".devcouncil-integrate-") || !strings.HasSuffix(name, ".json") {
			continue
		}
		raw, err := readFileBounded(filepath.Join(root, name), maxDriftReceiptBytes)
		if err != nil {
			items = append(items, DriftItem{
				Kind:    "integration",
				Message: fmt.Sprintf("integration receipt %s could not be read: %v", name, err),
				Remedy:  "devcouncil integrate --apply",
			})
			continue
		}
		var rec integrateReceipt
		if err := json.Unmarshal(raw, &rec); err != nil || rec.Host == "" {
			items = append(items, DriftItem{
				Kind:    "integration",
				Message: fmt.Sprintf("integration receipt %s is malformed", name),
				Remedy:  "devcouncil integrate --apply",
			})
			continue
		}
		var missing []string
		for _, rel := range rec.Wrote {
			if _, statErr := os.Stat(filepath.Join(root, filepath.FromSlash(rel))); statErr != nil {
				missing = append(missing, rel)
			}
		}
		if len(missing) > 0 {
			sort.Strings(missing)
			items = append(items, DriftItem{
				Kind:    "integration",
				Message: fmt.Sprintf("%s integration is missing %d managed file(s) (%s)", rec.Host, len(missing), summarizePaths(missing)),
				Remedy:  fmt.Sprintf("devcouncil integrate %s --apply", rec.Host),
			})
		}
	}
	return items
}

func summarizePaths(paths []string) string {
	if len(paths) <= 3 {
		return strings.Join(paths, ", ")
	}
	return fmt.Sprintf("%s, +%d more", strings.Join(paths[:3], ", "), len(paths)-3)
}

// postInstallDriftReminders returns read-only drift reminders to print after
// `devcouncil install` succeeds, without modifying any host or workspace files.
func postInstallDriftReminders(root string) []string {
	items := CheckWorkspaceDrift(root)
	if len(items) == 0 {
		return nil
	}
	lines := make([]string, 0, len(items))
	for _, item := range items {
		if item.Remedy != "" {
			lines = append(lines, fmt.Sprintf("reminder (%s): %s — run `%s`", item.Kind, item.Message, item.Remedy))
		} else {
			lines = append(lines, fmt.Sprintf("reminder (%s): %s", item.Kind, item.Message))
		}
	}
	return lines
}
