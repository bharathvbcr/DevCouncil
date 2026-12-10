package policy

import (
	"encoding/json"
	"fmt"
	pathpkg "path"
	"slices"
	"strconv"
	"strings"
)

// IsolationPosture orders the execution containment tiers from weakest to
// strongest: native < contained < container.
type IsolationPosture string

const (
	PostureNative    IsolationPosture = "native"
	PostureContained IsolationPosture = "contained"
	PostureContainer IsolationPosture = "container"

	// DefaultIsolationPosture is the global default containment tier matching
	// protocols/isolation/v1.schema.json.
	DefaultIsolationPosture = PostureContained
)

// Valid reports whether p is a recognized IsolationPosture.
func (p IsolationPosture) Valid() bool {
	_, ok := postureRank(p)
	return ok
}

func postureRank(p IsolationPosture) (int, bool) {
	switch p {
	case PostureNative:
		return 0, true
	case PostureContained:
		return 1, true
	case PostureContainer:
		return 2, true
	default:
		return -1, false
	}
}

// CanSpawnChild enforces monotonic containment: a child process or sub-agent
// may remain at the parent's posture or escalate to a stronger posture, never
// weaken it (`container` cannot spawn `contained`/`native`; `contained` cannot
// spawn `native`). Unrecognized postures fail closed.
func CanSpawnChild(parent, child IsolationPosture) bool {
	pr, okP := postureRank(parent)
	cr, okC := postureRank(child)
	if !okP || !okC {
		return false
	}
	return cr >= pr
}

// SandboxOwner identifies the single active sandbox owner for a session or
// command so outer OS sandboxes never nest over provider-managed sandboxes.
type SandboxOwner string

const (
	SandboxOwnerNone            SandboxOwner = "none"
	SandboxOwnerProviderCodex   SandboxOwner = "provider_codex"
	SandboxOwnerProviderClaude  SandboxOwner = "provider_claude"
	SandboxOwnerProviderAgy     SandboxOwner = "provider_agy"
	SandboxOwnerWaylodeSeatbelt SandboxOwner = "waylode_seatbelt"
	SandboxOwnerWaylodeBwrap    SandboxOwner = "waylode_bwrap"
	SandboxOwnerOCIContainer    SandboxOwner = "oci_container"
	SandboxOwnerAppleMicroVM    SandboxOwner = "apple_microvm"
	SandboxOwnerRemoteContainer SandboxOwner = "remote_container"
)

// Valid reports whether o is a recognized SandboxOwner.
func (o SandboxOwner) Valid() bool {
	switch o {
	case SandboxOwnerNone,
		SandboxOwnerProviderCodex,
		SandboxOwnerProviderClaude,
		SandboxOwnerProviderAgy,
		SandboxOwnerWaylodeSeatbelt,
		SandboxOwnerWaylodeBwrap,
		SandboxOwnerOCIContainer,
		SandboxOwnerAppleMicroVM,
		SandboxOwnerRemoteContainer:
		return true
	default:
		return false
	}
}

// ContainerRuntimeKind identifies the container engine backend when posture is
// container.
type ContainerRuntimeKind string

const (
	RuntimeAuto           ContainerRuntimeKind = "auto"
	RuntimeDocker         ContainerRuntimeKind = "docker"
	RuntimePodman         ContainerRuntimeKind = "podman"
	RuntimeKiri           ContainerRuntimeKind = "kiri"
	RuntimeOrbStack       ContainerRuntimeKind = "orbstack"
	RuntimeColima         ContainerRuntimeKind = "colima"
	RuntimeRancher        ContainerRuntimeKind = "rancher"
	RuntimeAppleContainer ContainerRuntimeKind = "apple_container"
	RuntimeRemoteSSH      ContainerRuntimeKind = "remote_ssh"
)

// Valid reports whether r is a recognized ContainerRuntimeKind.
func (r ContainerRuntimeKind) Valid() bool {
	switch r {
	case RuntimeAuto,
		RuntimeDocker,
		RuntimePodman,
		RuntimeKiri,
		RuntimeOrbStack,
		RuntimeColima,
		RuntimeRancher,
		RuntimeAppleContainer,
		RuntimeRemoteSSH:
		return true
	default:
		return false
	}
}

// EgressMode specifies how outbound network traffic is constrained.
type EgressMode string

const (
	EgressOpen      EgressMode = "open"
	EgressAllowlist EgressMode = "allowlist"
	EgressDenyAll   EgressMode = "deny_all"
)

// Valid reports whether m is a recognized EgressMode.
func (m EgressMode) Valid() bool {
	switch m {
	case EgressOpen, EgressAllowlist, EgressDenyAll:
		return true
	default:
		return false
	}
}

// EgressPolicy configures outbound network access and origin-bound credential
// injection on the host proxy.
type EgressPolicy struct {
	Mode                    EgressMode `json:"mode"`
	AllowedDomains          []string   `json:"allowed_domains,omitempty"`
	DenyRawIPs              bool       `json:"deny_raw_ips"`
	InjectCredentialOrigins []string   `json:"inject_credential_origins,omitempty"`
}

// ResourceLimits bounds memory, CPU, and process counts for isolated execution.
type ResourceLimits struct {
	MemoryMiB int64   `json:"memory_mib,omitempty"`
	CPUs      float64 `json:"cpus,omitempty"`
	PidsLimit int64   `json:"pids_limit,omitempty"`
}

// IsolationPolicy is the requested isolation configuration for a run or lane.
type IsolationPolicy struct {
	Posture                IsolationPosture     `json:"posture"`
	Runtime                ContainerRuntimeKind `json:"runtime,omitempty"`
	Egress                 EgressPolicy         `json:"egress"`
	Limits                 ResourceLimits       `json:"limits,omitzero"`
	DenyRead               []string             `json:"deny_read,omitempty"`
	DenyWrite              []string             `json:"deny_write,omitempty"`
	WritableRoots          []string             `json:"writable_roots,omitempty"`
	AllowDevcontainer      bool                 `json:"allow_devcontainer,omitempty"`
	BreakGlassDevcontainer bool                 `json:"break_glass_devcontainer,omitempty"`
}

// DefaultIsolationPolicy returns the canonical default IsolationPolicy matching
// protocols/isolation/v1.schema.json (`posture: "contained"`).
func DefaultIsolationPolicy() IsolationPolicy {
	return IsolationPolicy{
		Posture: DefaultIsolationPosture,
		Runtime: RuntimeAuto,
		Egress: EgressPolicy{
			Mode:       EgressOpen,
			DenyRawIPs: true,
		},
	}
}

// EffectiveIsolation records the runtime isolation actually enforced.
type EffectiveIsolation struct {
	Owner          SandboxOwner         `json:"owner"`
	Posture        IsolationPosture     `json:"posture"`
	Runtime        ContainerRuntimeKind `json:"runtime,omitempty"`
	EgressMode     EgressMode           `json:"egress_mode"`
	Limits         ResourceLimits       `json:"limits,omitzero"`
	DegradedReason string               `json:"degraded_reason,omitempty"`
}

// Degraded reports whether effective isolation fell back from or could not
// enforce the requested posture.
func (e EffectiveIsolation) Degraded() bool {
	return e.DegradedReason != ""
}

// EnterprisePostureFloor defines organization-mandated minimum containment
// constraints.
type EnterprisePostureFloor struct {
	MinPosture                  IsolationPosture `json:"min_posture"`
	MandatoryDenyRead           []string         `json:"mandatory_deny_read,omitempty"`
	AllowedDomainsCap           []string         `json:"allowed_domains_cap,omitempty"`
	AllowBreakGlassDevcontainer bool             `json:"allow_break_glass_devcontainer"`
}

// FloorViolation describes one conflict between a requested IsolationPolicy and
// an active EnterprisePostureFloor.
type FloorViolation struct {
	Field   string `json:"field"`
	Rule    string `json:"rule"`
	Message string `json:"message"`
}

// EnforceFloor clamps requested to satisfy floor and returns every violation
// detected. It fails closed whenever requested or floor carries an invalid
// posture or egress mode, or when requested tries to exceed the floor's egress
// cap or break-glass devcontainer allowance.
func EnforceFloor(requested IsolationPolicy, floor EnterprisePostureFloor) (IsolationPolicy, []FloorViolation) {
	enforced := cloneIsolationPolicy(requested)
	var violations []FloorViolation

	// 1. Enforce minimum posture (fail closed on invalid values).
	floorValid := true
	floorRank := 0
	if floor.MinPosture != "" {
		r, ok := postureRank(floor.MinPosture)
		if !ok {
			floorValid = false
			violations = append(violations, FloorViolation{
				Field:   "min_posture",
				Rule:    "enterprise.invalid_min_posture",
				Message: fmt.Sprintf("enterprise floor min_posture %q is unrecognized; failing closed to container", floor.MinPosture),
			})
			enforced.Posture = PostureContainer
		} else {
			floorRank = r
		}
	}

	if floorValid {
		reqRank, reqOK := postureRank(requested.Posture)
		switch {
		case !reqOK:
			target := PostureContainer
			if floor.MinPosture != "" && floorRank > 0 {
				target = floor.MinPosture
			}
			enforced.Posture = target
			violations = append(violations, FloorViolation{
				Field:   "posture",
				Rule:    "enterprise.invalid_posture",
				Message: fmt.Sprintf("requested posture %q is invalid; failing closed to %q", requested.Posture, target),
			})
		case floor.MinPosture != "" && reqRank < floorRank:
			enforced.Posture = floor.MinPosture
			violations = append(violations, FloorViolation{
				Field:   "posture",
				Rule:    "enterprise.posture_below_floor",
				Message: fmt.Sprintf("requested posture %q is below enterprise minimum %q", requested.Posture, floor.MinPosture),
			})
		}
	}

	if enforced.Posture == PostureContainer && enforced.Runtime == "" {
		enforced.Runtime = RuntimeAuto
	}

	// 2. Merge mandatory deny-read paths and reject conflicting writable roots.
	enforced.DenyRead = mergeUniqueStrings(enforced.DenyRead, floor.MandatoryDenyRead)
	if len(floor.MandatoryDenyRead) > 0 && len(enforced.WritableRoots) > 0 {
		var filtered []string
		for _, root := range enforced.WritableRoots {
			if conflictsWithDenyRead(root, floor.MandatoryDenyRead) {
				violations = append(violations, FloorViolation{
					Field:   "writable_roots",
					Rule:    "enterprise.writable_root_conflicts_mandatory_deny_read",
					Message: fmt.Sprintf("writable root %q conflicts with enterprise mandatory_deny_read", root),
				})
				continue
			}
			filtered = append(filtered, root)
		}
		enforced.WritableRoots = filtered
	}

	// 3. Enforce egress mode validity and AllowedDomainsCap.
	if !requested.Egress.Mode.Valid() {
		enforced.Egress.Mode = EgressDenyAll
		enforced.Egress.AllowedDomains = nil
		violations = append(violations, FloorViolation{
			Field:   "egress.mode",
			Rule:    "enterprise.invalid_egress_mode",
			Message: fmt.Sprintf("requested egress mode %q is invalid; failing closed to deny_all", requested.Egress.Mode),
		})
	} else if len(floor.AllowedDomainsCap) > 0 {
		capList := normalizeDomains(floor.AllowedDomainsCap)
		switch requested.Egress.Mode {
		case EgressOpen:
			violations = append(violations, FloorViolation{
				Field:   "egress.mode",
				Rule:    "enterprise.egress_exceeds_cap",
				Message: "requested open egress exceeds enterprise allowed_domains_cap",
			})
			if len(capList) == 0 {
				enforced.Egress.Mode = EgressDenyAll
				enforced.Egress.AllowedDomains = nil
			} else {
				enforced.Egress.Mode = EgressAllowlist
				enforced.Egress.AllowedDomains = capList
			}
		case EgressAllowlist:
			var kept []string
			for _, dom := range requested.Egress.AllowedDomains {
				norm := normalizeDomain(dom)
				if norm == "" || !domainWithinCap(norm, capList) {
					violations = append(violations, FloorViolation{
						Field:   "egress.allowed_domains",
						Rule:    "enterprise.domain_not_in_cap",
						Message: fmt.Sprintf("requested egress domain %q is outside enterprise allowed_domains_cap", dom),
					})
					continue
				}
				kept = append(kept, norm)
			}
			enforced.Egress.AllowedDomains = kept
			if len(requested.Egress.AllowedDomains) > 0 && len(kept) == 0 {
				enforced.Egress.Mode = EgressDenyAll
			}
		case EgressDenyAll:
			enforced.Egress.AllowedDomains = nil
		}
	}

	// 4. Enforce break-glass devcontainer restriction.
	if !floor.AllowBreakGlassDevcontainer && requested.BreakGlassDevcontainer {
		enforced.BreakGlassDevcontainer = false
		violations = append(violations, FloorViolation{
			Field:   "break_glass_devcontainer",
			Rule:    "enterprise.break_glass_forbidden",
			Message: "break-glass devcontainer is prohibited by enterprise floor",
		})
	}

	return enforced, violations
}

func cloneIsolationPolicy(p IsolationPolicy) IsolationPolicy {
	out := p
	out.Egress.AllowedDomains = slices.Clone(p.Egress.AllowedDomains)
	out.Egress.InjectCredentialOrigins = slices.Clone(p.Egress.InjectCredentialOrigins)
	out.DenyRead = slices.Clone(p.DenyRead)
	out.DenyWrite = slices.Clone(p.DenyWrite)
	out.WritableRoots = slices.Clone(p.WritableRoots)
	return out
}

func mergeUniqueStrings(base, extra []string) []string {
	if len(base) == 0 && len(extra) == 0 {
		return nil
	}
	seen := make(map[string]bool, len(base)+len(extra))
	var out []string
	for _, list := range [][]string{base, extra} {
		for _, item := range list {
			trimmed := strings.TrimSpace(item)
			if trimmed == "" || seen[trimmed] {
				continue
			}
			seen[trimmed] = true
			out = append(out, trimmed)
		}
	}
	return out
}

func conflictsWithDenyRead(writableRoot string, denyList []string) bool {
	wr := cleanRelOrAbs(writableRoot)
	if wr == "" {
		return false
	}
	for _, d := range denyList {
		dn := cleanRelOrAbs(d)
		if dn == "" {
			continue
		}
		if wr == "/" || dn == "/" || wr == dn || strings.HasPrefix(wr, dn+"/") || strings.HasPrefix(dn, wr+"/") {
			return true
		}
	}
	return false
}

func cleanRelOrAbs(p string) string {
	p = strings.TrimSpace(strings.ReplaceAll(p, "\\", "/"))
	if p == "" {
		return ""
	}
	p = pathpkg.Clean(p)
	if len(p) > 1 {
		p = strings.TrimSuffix(p, "/")
	}
	return p
}

func normalizeDomain(d string) string {
	d = strings.ToLower(strings.TrimSpace(d))
	d = strings.TrimSuffix(d, ".")
	return d
}

func normalizeDomains(list []string) []string {
	seen := make(map[string]bool, len(list))
	var out []string
	for _, d := range list {
		n := normalizeDomain(d)
		if n == "" || n == "*" || n == "*.*" || seen[n] {
			continue
		}
		seen[n] = true
		out = append(out, n)
	}
	return out
}

func domainWithinCap(dom string, capList []string) bool {
	if dom == "*" || dom == "*.*" {
		return false
	}
	for _, capEntry := range capList {
		if dom == capEntry {
			return true
		}
		if strings.HasPrefix(capEntry, "*.") {
			suffix := strings.TrimPrefix(capEntry, "*") // ".example.com"
			if strings.HasPrefix(dom, "*.") {
				sub := strings.TrimPrefix(dom, "*")
				if sub == suffix || strings.HasSuffix(sub, suffix) {
					return true
				}
			} else if strings.HasSuffix(dom, suffix) && len(dom) > len(suffix) {
				return true
			}
		}
	}
	return false
}

// DefaultProtectedHomeRelPaths returns paths relative to $HOME that sandboxes
// should deny reads against by default.
//
// macOS Keychain (Library/Keychains) is intentionally excluded so outer agent
// processes (Claude Code, Codex, Antigravity) retain OAuth/session credentials.
func DefaultProtectedHomeRelPaths() []string {
	return []string{
		".ssh",
		".aws",
		".gnupg",
		".kube",
		".claude-accounts",
		".anthropic-accounts",
		".config/gh",
		".netrc",
		".git-credentials",
		".docker/config.json",
		".npmrc",
		".cargo/credentials.toml",
		".pypirc",
		".codex/auth.json",
		".config/gcloud",
		"Library/Application Support/Waylode",
		"Library/Application Support/GitPulse",
		".config/waylode",
		".config/gitpulse",
	}
}

// ProtectedGitAdminRelPaths returns repository-relative and git-common-dir-relative
// administrative paths that contained processes must never write, unlink, or clone.
//
// Callers must also:
//   - Resolve `core.hooksPath` (e.g. `.git/gitpulse/hooks`) from git config and deny writes there.
//   - Deny `file-write*`, `file-write-unlink`, `file-link`, and `file-clone` directly on
//     `<repo>/.git` when `.git` is a regular pointer file (`gitdir: ...`) in a linked worktree.
//   - Protect `<git-common-dir>/worktrees/*/config.worktree` and `gitdir` under `worktrees`.
func ProtectedGitAdminRelPaths() []string {
	return []string{
		".git/hooks",
		".git/config",
		".git/commondir",
		".git/modules",
		".git/worktrees",
		"hooks",
		"config",
		"commondir",
		"modules",
		"worktrees",
	}
}

// DevcontainerBuild models the build object in .devcontainer/devcontainer.json.
type DevcontainerBuild struct {
	Dockerfile string            `json:"dockerfile,omitempty"`
	Context    string            `json:"context,omitempty"`
	Args       map[string]string `json:"args,omitempty"`
	Target     string            `json:"target,omitempty"`
	Options    []string          `json:"options,omitempty"`
}

// DevcontainerMount models a mount entry in .devcontainer/devcontainer.json,
// supporting both Docker mount strings and structured mount objects.
type DevcontainerMount struct {
	Raw      string `json:"-"`
	Type     string `json:"type,omitempty"`
	Source   string `json:"source,omitempty"`
	Target   string `json:"target,omitempty"`
	ReadOnly bool   `json:"readonly,omitempty"`
}

// MarshalJSON encodes DevcontainerMount in the same string or object shape it
// carried.
func (m DevcontainerMount) MarshalJSON() ([]byte, error) {
	if m.Raw != "" && m.Type == "" && m.Source == "" && m.Target == "" {
		return json.Marshal(m.Raw)
	}
	type alias struct {
		Type     string `json:"type,omitempty"`
		Source   string `json:"source,omitempty"`
		Target   string `json:"target,omitempty"`
		ReadOnly bool   `json:"readonly,omitempty"`
	}
	return json.Marshal(alias{
		Type:     m.Type,
		Source:   m.Source,
		Target:   m.Target,
		ReadOnly: m.ReadOnly,
	})
}

// UnmarshalJSON decodes either a Docker mount string or a structured mount object.
func (m *DevcontainerMount) UnmarshalJSON(data []byte) error {
	var raw string
	if err := json.Unmarshal(data, &raw); err == nil {
		*m = parseMountSpecString(raw)
		return nil
	}
	type alias struct {
		Type     string `json:"type,omitempty"`
		Source   string `json:"source,omitempty"`
		Src      string `json:"src,omitempty"`
		Target   string `json:"target,omitempty"`
		Dst      string `json:"dst,omitempty"`
		Dest     string `json:"destination,omitempty"`
		ReadOnly bool   `json:"readonly,omitempty"`
	}
	var obj alias
	if err := json.Unmarshal(data, &obj); err != nil {
		return err
	}
	src := obj.Source
	if src == "" {
		src = obj.Src
	}
	tgt := obj.Target
	if tgt == "" {
		tgt = obj.Dst
	}
	if tgt == "" {
		tgt = obj.Dest
	}
	*m = DevcontainerMount{
		Type:     strings.TrimSpace(obj.Type),
		Source:   strings.TrimSpace(src),
		Target:   strings.TrimSpace(tgt),
		ReadOnly: obj.ReadOnly,
	}
	return nil
}

// DevcontainerSpec represents a parsed .devcontainer/devcontainer.json.
type DevcontainerSpec struct {
	Name                 string              `json:"name,omitempty"`
	Image                string              `json:"image,omitempty"`
	Build                *DevcontainerBuild  `json:"build,omitempty"`
	DockerFile           string              `json:"dockerFile,omitempty"`
	Context              string              `json:"context,omitempty"`
	Features             map[string]any      `json:"features,omitempty"`
	RemoteEnv            map[string]string   `json:"remoteEnv,omitempty"`
	ContainerEnv         map[string]string   `json:"containerEnv,omitempty"`
	RemoteUser           string              `json:"remoteUser,omitempty"`
	ContainerUser        string              `json:"containerUser,omitempty"`
	WorkspaceFolder      string              `json:"workspaceFolder,omitempty"`
	WorkspaceMount       string              `json:"workspaceMount,omitempty"`
	ForwardPorts         []any               `json:"forwardPorts,omitempty"`
	PostCreateCommand    any                 `json:"postCreateCommand,omitempty"`
	InitializeCommand    any                 `json:"initializeCommand,omitempty"`
	OnCreateCommand      any                 `json:"onCreateCommand,omitempty"`
	UpdateContentCommand any                 `json:"updateContentCommand,omitempty"`
	PostStartCommand     any                 `json:"postStartCommand,omitempty"`
	PostAttachCommand    any                 `json:"postAttachCommand,omitempty"`
	Privileged           bool                `json:"privileged,omitempty"`
	CapAdd               []string            `json:"capAdd,omitempty"`
	SecurityOpt          []string            `json:"securityOpt,omitempty"`
	RunArgs              []string            `json:"runArgs,omitempty"`
	Mounts               []DevcontainerMount `json:"mounts,omitempty"`
	DockerComposeFile    any                 `json:"dockerComposeFile,omitempty"`
	Service              string              `json:"service,omitempty"`
	Customizations       map[string]any      `json:"customizations,omitempty"`

	// UnknownFields records any unrecognized top-level keys captured during
	// JSON unmarshaling so strict mode can fail closed on unverified directives.
	UnknownFields []string `json:"-"`
}

var knownDevcontainerFields = map[string]bool{
	"name":                 true,
	"image":                true,
	"build":                true,
	"dockerFile":           true,
	"context":              true,
	"features":             true,
	"remoteEnv":            true,
	"containerEnv":         true,
	"remoteUser":           true,
	"containerUser":        true,
	"workspaceFolder":      true,
	"workspaceMount":       true,
	"forwardPorts":         true,
	"postCreateCommand":    true,
	"initializeCommand":    true,
	"onCreateCommand":      true,
	"updateContentCommand": true,
	"postStartCommand":     true,
	"postAttachCommand":    true,
	"privileged":           true,
	"capAdd":               true,
	"securityOpt":          true,
	"runArgs":              true,
	"mounts":               true,
	"dockerComposeFile":    true,
	"service":              true,
	"customizations":       true,
}

// UnmarshalJSON decodes DevcontainerSpec and captures unrecognized top-level keys
// in UnknownFields.
func (s *DevcontainerSpec) UnmarshalJSON(data []byte) error {
	type alias DevcontainerSpec
	var dec alias
	if err := json.Unmarshal(data, &dec); err != nil {
		return err
	}
	var rawMap map[string]json.RawMessage
	if err := json.Unmarshal(data, &rawMap); err == nil {
		var unknown []string
		for k := range rawMap {
			if !knownDevcontainerFields[k] {
				unknown = append(unknown, k)
			}
		}
		slices.Sort(unknown)
		dec.UnknownFields = unknown
	}
	*s = DevcontainerSpec(dec)
	return nil
}

// DevcontainerVerdict is the top-level outcome of EvaluateDevcontainer.
type DevcontainerVerdict string

const (
	DevcontainerAllow DevcontainerVerdict = "allow"
	DevcontainerWarn  DevcontainerVerdict = "warn"
	DevcontainerBlock DevcontainerVerdict = "block"
)

// DevcontainerFinding records a single policy finding on a DevcontainerSpec.
type DevcontainerFinding struct {
	Rule     string `json:"rule"`
	Severity string `json:"severity"`
	Field    string `json:"field"`
	Detail   string `json:"detail"`
}

// DevcontainerAudit is the result of EvaluateDevcontainer.
type DevcontainerAudit struct {
	Allowed        bool                  `json:"allowed"`
	Verdict        DevcontainerVerdict   `json:"verdict"`
	Strict         bool                  `json:"strict"`
	AdmittedFields []string              `json:"admitted_fields,omitempty"`
	BlockedReasons []string              `json:"blocked_reasons,omitempty"`
	Warnings       []string              `json:"warnings,omitempty"`
	Findings       []DevcontainerFinding `json:"findings,omitempty"`
}

// EvaluateDevcontainer audits a parsed .devcontainer/devcontainer.json spec.
//
// Safe subset auto-admitted: image, build, features, remoteEnv, postCreateCommand.
// Hard-blocked (regardless of strict): initializeCommand, --privileged,
// --net=host, --pid=host, --cap-add=ALL, docker.sock mounts, and host bind
// mounts outside the workspace or touching ~/.ssh, ~/.aws, ~/.claude*, or
// other protected $HOME directories.
func EvaluateDevcontainer(spec DevcontainerSpec, strict bool) DevcontainerAudit {
	audit := DevcontainerAudit{
		Allowed: true,
		Verdict: DevcontainerAllow,
		Strict:  strict,
	}

	addBlock := func(rule, field, detail string) {
		audit.Allowed = false
		audit.Verdict = DevcontainerBlock
		audit.BlockedReasons = append(audit.BlockedReasons, detail)
		audit.Findings = append(audit.Findings, DevcontainerFinding{
			Rule:     rule,
			Severity: "hard",
			Field:    field,
			Detail:   detail,
		})
	}
	addStrictBlock := func(rule, field, detail string) {
		if strict {
			audit.Allowed = false
			audit.Verdict = DevcontainerBlock
			audit.BlockedReasons = append(audit.BlockedReasons, detail)
			audit.Findings = append(audit.Findings, DevcontainerFinding{
				Rule:     rule,
				Severity: "hard",
				Field:    field,
				Detail:   detail,
			})
			return
		}
		audit.Warnings = append(audit.Warnings, detail)
		if audit.Verdict != DevcontainerBlock {
			audit.Verdict = DevcontainerWarn
		}
		audit.Findings = append(audit.Findings, DevcontainerFinding{
			Rule:     rule,
			Severity: "warn",
			Field:    field,
			Detail:   detail,
		})
	}

	// Track auto-admitted safe subset fields.
	if strings.TrimSpace(spec.Image) != "" {
		audit.AdmittedFields = append(audit.AdmittedFields, "image")
	}
	if spec.Build != nil || strings.TrimSpace(spec.DockerFile) != "" {
		audit.AdmittedFields = append(audit.AdmittedFields, "build")
	}
	if len(spec.Features) > 0 {
		audit.AdmittedFields = append(audit.AdmittedFields, "features")
	}
	if len(spec.RemoteEnv) > 0 {
		audit.AdmittedFields = append(audit.AdmittedFields, "remoteEnv")
	}
	if hasNonEmptyCommand(spec.PostCreateCommand) {
		audit.AdmittedFields = append(audit.AdmittedFields, "postCreateCommand")
	}

	// 1. initializeCommand runs on the host before container creation: always hard-blocked.
	if hasNonEmptyCommand(spec.InitializeCommand) {
		addBlock("devcontainer.initialize_command", "initializeCommand",
			"initializeCommand executes on the host outside container isolation and is hard-blocked")
	}

	// 2. Privileged mode.
	if spec.Privileged {
		addBlock("devcontainer.privileged", "privileged",
			"privileged=true grants unrestricted host kernel capabilities and is hard-blocked")
	}

	// 3. Capabilities.
	for _, capName := range spec.CapAdd {
		norm := strings.ToUpper(strings.TrimSpace(capName))
		switch norm {
		case "ALL", "CAP_ALL":
			addBlock("devcontainer.cap_add_all", "capAdd",
				fmt.Sprintf("capAdd %q grants all Linux capabilities and is hard-blocked", capName))
		case "SYS_ADMIN", "CAP_SYS_ADMIN", "SYS_PTRACE", "CAP_SYS_PTRACE",
			"SYS_MODULE", "CAP_SYS_MODULE", "DAC_READ_SEARCH", "CAP_DAC_READ_SEARCH":
			addBlock("devcontainer.cap_add_dangerous", "capAdd",
				fmt.Sprintf("capAdd %q permits container escape primitives and is hard-blocked", capName))
		default:
			if norm != "" {
				addStrictBlock("devcontainer.cap_add_not_admitted", "capAdd",
					fmt.Sprintf("capAdd %q is outside the auto-admitted safe subset", capName))
			}
		}
	}

	// 4. securityOpt confinement escapes.
	for _, opt := range spec.SecurityOpt {
		if isUnconfinedSecurityOpt(opt) {
			addBlock("devcontainer.security_opt_unconfined", "securityOpt",
				fmt.Sprintf("securityOpt %q weakens container confinement and is hard-blocked", opt))
		} else if strings.TrimSpace(opt) != "" {
			addStrictBlock("devcontainer.security_opt_not_admitted", "securityOpt",
				fmt.Sprintf("securityOpt %q is outside the auto-admitted safe subset", opt))
		}
	}

	// 5. Inspect runArgs and build.options for dangerous flags and mounts.
	auditContainerFlags("runArgs", spec.RunArgs, strict, addBlock, addStrictBlock)
	if spec.Build != nil && len(spec.Build.Options) > 0 {
		auditContainerFlags("build.options", spec.Build.Options, strict, addBlock, addStrictBlock)
	}

	// 6. Inspect mounts and workspaceMount.
	if strings.TrimSpace(spec.WorkspaceMount) != "" {
		m := parseMountSpecString(spec.WorkspaceMount)
		auditMount("workspaceMount", m, strict, addBlock, addStrictBlock)
	}
	for _, m := range spec.Mounts {
		auditMount("mounts", m, strict, addBlock, addStrictBlock)
	}

	// 7. Docker Compose cannot be verified from devcontainer.json alone.
	if hasNonEmptyCommand(spec.DockerComposeFile) || strings.TrimSpace(spec.Service) != "" {
		addStrictBlock("devcontainer.compose_not_admitted", "dockerComposeFile",
			"dockerComposeFile/service references external compose definitions outside the safe subset")
	}

	// 8. Other lifecycle hooks and non-safe-subset directives under strict mode.
	for _, hook := range []struct {
		name string
		val  any
	}{
		{"onCreateCommand", spec.OnCreateCommand},
		{"updateContentCommand", spec.UpdateContentCommand},
		{"postStartCommand", spec.PostStartCommand},
		{"postAttachCommand", spec.PostAttachCommand},
	} {
		if hasNonEmptyCommand(hook.val) {
			addStrictBlock("devcontainer.lifecycle_hook_not_admitted", hook.name,
				fmt.Sprintf("%s is outside the auto-admitted safe subset", hook.name))
		}
	}
	if len(spec.ContainerEnv) > 0 {
		addStrictBlock("devcontainer.container_env_not_admitted", "containerEnv",
			"containerEnv is outside the auto-admitted safe subset (use remoteEnv)")
	}
	for _, unk := range spec.UnknownFields {
		addStrictBlock("devcontainer.unknown_field_not_admitted", unk,
			fmt.Sprintf("unrecognized devcontainer field %q is not in the safe subset", unk))
	}

	return audit
}

func hasNonEmptyCommand(v any) bool {
	if v == nil {
		return false
	}
	switch x := v.(type) {
	case string:
		return strings.TrimSpace(x) != ""
	case []string:
		return len(x) > 0
	case []any:
		return len(x) > 0
	case map[string]any:
		return len(x) > 0
	case map[string]string:
		return len(x) > 0
	default:
		return true
	}
}

func auditContainerFlags(field string, args []string, strict bool, addBlock, addStrictBlock func(rule, field, detail string)) {
	for i := 0; i < len(args); i++ {
		arg := strings.TrimSpace(args[i])
		if arg == "" {
			continue
		}
		lower := strings.ToLower(arg)

		// Helper to consume "--flag=val" or "--flag val".
		flagVal := func(prefixes ...string) (string, bool) {
			for _, p := range prefixes {
				if strings.HasPrefix(lower, p+"=") {
					return arg[len(p)+1:], true
				}
				if lower == p && i+1 < len(args) {
					i++
					return args[i], true
				}
			}
			return "", false
		}

		if lower == "--privileged" {
			addBlock("devcontainer.privileged", field,
				fmt.Sprintf("%s %q enables privileged mode and is hard-blocked", field, arg))
			continue
		}
		if strings.HasPrefix(lower, "--privileged=") {
			val := strings.TrimSpace(arg[len("--privileged="):])
			enabled, err := strconv.ParseBool(val)
			if err != nil || enabled {
				addBlock("devcontainer.privileged", field,
					fmt.Sprintf("%s %q enables privileged mode and is hard-blocked", field, arg))
				continue
			}
		}

		if netVal, ok := flagVal("--net", "--network"); ok {
			nv := strings.ToLower(strings.TrimSpace(netVal))
			if nv == "host" || strings.HasPrefix(nv, "container:") {
				addBlock("devcontainer.host_network", field,
					fmt.Sprintf("%s %q exposes host or sibling container network namespace and is hard-blocked", field, arg+"="+netVal))
				continue
			}
		}

		if pidVal, ok := flagVal("--pid"); ok {
			pv := strings.ToLower(strings.TrimSpace(pidVal))
			if pv == "host" || strings.HasPrefix(pv, "container:") {
				addBlock("devcontainer.host_pid", field,
					fmt.Sprintf("%s --pid=%s exposes host or sibling container PID namespace and is hard-blocked", field, pidVal))
				continue
			}
		}

		if nsVal, ok := flagVal("--ipc", "--uts", "--userns", "--cgroupns"); ok {
			nv := strings.ToLower(strings.TrimSpace(nsVal))
			if nv == "host" || (strings.HasPrefix(lower, "--ipc") && strings.HasPrefix(nv, "container:")) {
				addBlock("devcontainer.host_namespace", field,
					fmt.Sprintf("%s %q exposes host or sibling container namespace and is hard-blocked", field, arg+"="+nsVal))
				continue
			}
		}

		if devVal, ok := flagVal("--device"); ok {
			addBlock("devcontainer.host_device", field,
				fmt.Sprintf("%s --device=%s exposes host device and is hard-blocked", field, devVal))
			continue
		}

		if ruleVal, ok := flagVal("--device-cgroup-rule"); ok {
			addBlock("devcontainer.device_cgroup_rule", field,
				fmt.Sprintf("%s --device-cgroup-rule=%s grants host device cgroup access and is hard-blocked", field, ruleVal))
			continue
		}

		if volFrom, ok := flagVal("--volumes-from"); ok {
			addBlock("devcontainer.volumes_from", field,
				fmt.Sprintf("%s --volumes-from=%s mounts volumes from another container and is hard-blocked", field, volFrom))
			continue
		}

		if capVal, ok := flagVal("--cap-add"); ok {
			cv := strings.ToUpper(strings.TrimSpace(capVal))
			if cv == "ALL" || cv == "CAP_ALL" {
				addBlock("devcontainer.cap_add_all", field,
					fmt.Sprintf("%s --cap-add=%s grants all Linux capabilities and is hard-blocked", field, capVal))
				continue
			}
			if cv == "SYS_ADMIN" || cv == "CAP_SYS_ADMIN" || cv == "SYS_PTRACE" || cv == "CAP_SYS_PTRACE" ||
				cv == "SYS_MODULE" || cv == "CAP_SYS_MODULE" || cv == "DAC_READ_SEARCH" || cv == "CAP_DAC_READ_SEARCH" {
				addBlock("devcontainer.cap_add_dangerous", field,
					fmt.Sprintf("%s --cap-add=%s permits container escape primitives and is hard-blocked", field, capVal))
				continue
			}
		}

		if secVal, ok := flagVal("--security-opt"); ok {
			if isUnconfinedSecurityOpt(secVal) {
				addBlock("devcontainer.security_opt_unconfined", field,
					fmt.Sprintf("%s --security-opt=%s weakens container confinement and is hard-blocked", field, secVal))
				continue
			}
		}

		if volVal, ok := flagVal("-v", "--volume"); ok {
			m := parseVolumeFlag(volVal)
			auditMount(field, m, strict, addBlock, addStrictBlock)
			continue
		}
		if strings.HasPrefix(arg, "-v") && len(arg) > 2 {
			m := parseVolumeFlag(arg[2:])
			auditMount(field, m, strict, addBlock, addStrictBlock)
			continue
		}

		if mountVal, ok := flagVal("--mount"); ok {
			m := parseMountSpecString(mountVal)
			auditMount(field, m, strict, addBlock, addStrictBlock)
			continue
		}

		addStrictBlock("devcontainer.run_args_not_admitted", field,
			fmt.Sprintf("%s flag %q is outside the auto-admitted safe subset", field, arg))
	}
}

func isUnconfinedSecurityOpt(opt string) bool {
	norm := strings.ToLower(strings.TrimSpace(opt))
	norm = strings.ReplaceAll(norm, " ", "")
	return strings.Contains(norm, "seccomp=unconfined") ||
		strings.Contains(norm, "seccomp:unconfined") ||
		strings.Contains(norm, "apparmor=unconfined") ||
		strings.Contains(norm, "apparmor:unconfined") ||
		strings.Contains(norm, "label=disable") ||
		strings.Contains(norm, "label:disable") ||
		strings.Contains(norm, "systempaths=unconfined") ||
		strings.Contains(norm, "no-new-privileges=false") ||
		strings.Contains(norm, "no-new-privileges:false")
}

func hasWindowsDrivePrefix(s string) bool {
	return len(s) >= 2 &&
		((s[0] >= 'A' && s[0] <= 'Z') || (s[0] >= 'a' && s[0] <= 'z')) &&
		s[1] == ':'
}

func splitVolumeComponent(s string) (string, string, bool) {
	searchFrom := 0
	if hasWindowsDrivePrefix(s) {
		searchFrom = 2
	}
	idx := strings.IndexByte(s[searchFrom:], ':')
	if idx < 0 {
		return s, "", false
	}
	sep := searchFrom + idx
	return s[:sep], s[sep+1:], true
}

func parseVolumeFlag(vol string) DevcontainerMount {
	vol = strings.TrimSpace(vol)
	srcRaw, rest, ok := splitVolumeComponent(vol)
	if !ok {
		return DevcontainerMount{Raw: vol, Type: "volume", Target: vol}
	}
	tgtRaw, _, _ := splitVolumeComponent(rest)
	src := strings.TrimSpace(srcRaw)
	tgt := strings.TrimSpace(tgtRaw)
	mountType := "volume"
	if looksLikeHostPath(src) {
		mountType = "bind"
	}
	return DevcontainerMount{
		Raw:    vol,
		Type:   mountType,
		Source: src,
		Target: tgt,
	}
}

func parseMountSpecString(raw string) DevcontainerMount {
	m := DevcontainerMount{Raw: strings.TrimSpace(raw)}
	for _, part := range strings.Split(raw, ",") {
		k, v, ok := strings.Cut(strings.TrimSpace(part), "=")
		if !ok {
			continue
		}
		k = strings.ToLower(strings.TrimSpace(k))
		v = strings.TrimSpace(v)
		switch k {
		case "type":
			m.Type = strings.ToLower(v)
		case "source", "src":
			m.Source = v
		case "target", "dst", "destination":
			m.Target = v
		case "readonly", "ro":
			m.ReadOnly = v == "" || v == "true" || v == "1"
		}
	}
	if m.Type == "" && looksLikeHostPath(m.Source) {
		m.Type = "bind"
	}
	return m
}

func looksLikeHostPath(src string) bool {
	if src == "" {
		return false
	}
	return strings.HasPrefix(src, "/") ||
		strings.HasPrefix(src, "~") ||
		strings.HasPrefix(src, "$") ||
		strings.HasPrefix(src, ".") ||
		hasWindowsDrivePrefix(src) ||
		strings.Contains(src, "/") ||
		strings.Contains(src, "\\")
}

func auditMount(field string, m DevcontainerMount, strict bool, addBlock, addStrictBlock func(rule, field, detail string)) {
	if touchesContainerSocket(m.Source) || touchesContainerSocket(m.Target) {
		addBlock("devcontainer.docker_sock_mount", field,
			fmt.Sprintf("container socket mount (%q -> %q) grants host container daemon control and is hard-blocked", m.Source, m.Target))
		return
	}

	if touchesSensitiveHomePath(m.Source) {
		addBlock("devcontainer.sensitive_home_mount", field,
			fmt.Sprintf("mount source %q touches protected $HOME credentials and is hard-blocked", m.Source))
		return
	}

	mountType := strings.ToLower(strings.TrimSpace(m.Type))
	if mountType == "" && looksLikeHostPath(m.Source) {
		mountType = "bind"
	}

	if mountType == "bind" || (mountType != "volume" && mountType != "tmpfs" && looksLikeHostPath(m.Source)) {
		if !isWorkspaceScopedBindSource(m.Source) {
			addBlock("devcontainer.host_bind_outside_workspace", field,
				fmt.Sprintf("host bind mount source %q is outside the workspace and is hard-blocked", m.Source))
			return
		}
	}

	addStrictBlock("devcontainer.mounts_not_admitted", field,
		fmt.Sprintf("mount (%q -> %q) is outside the auto-admitted safe subset", m.Source, m.Target))
}

func touchesContainerSocket(p string) bool {
	if p == "" {
		return false
	}
	norm := strings.ToLower(strings.ReplaceAll(strings.TrimSpace(p), "\\", "/"))
	for _, needle := range []string{
		"docker.sock",
		"podman.sock",
		"containerd.sock",
		"crio.sock",
		"docker.pid",
		"/var/run/docker",
		"/run/docker",
	} {
		if strings.Contains(norm, needle) {
			return true
		}
	}
	return false
}

func touchesSensitiveHomePath(p string) bool {
	if p == "" {
		return false
	}
	norm := strings.ToLower(strings.ReplaceAll(strings.TrimSpace(p), "\\", "/"))
	segments := strings.Split(norm, "/")
	for _, seg := range segments {
		switch seg {
		case ".ssh", ".aws", ".gnupg", ".kube", ".claude-accounts", ".anthropic-accounts",
			".netrc", ".npmrc", ".pypirc", ".git-credentials":
			return true
		}
		if strings.HasPrefix(seg, ".claude") {
			return true
		}
	}
	for _, sub := range []string{
		"library/application support/waylode",
		"library/application support/gitpulse",
		".config/waylode",
		".config/gitpulse",
		".config/gh",
		".config/gcloud",
		".docker/config.json",
		".cargo/credentials.toml",
		".codex/auth.json",
	} {
		if strings.Contains(norm, sub) {
			return true
		}
	}
	return false
}

func isWorkspaceScopedBindSource(src string) bool {
	norm := strings.ReplaceAll(strings.TrimSpace(src), "\\", "/")
	if norm == "${localWorkspaceFolder}" {
		return true
	}
	const prefix = "${localWorkspaceFolder}/"
	if !strings.HasPrefix(norm, prefix) {
		return false
	}
	rest := strings.TrimPrefix(norm, prefix)
	if rest == "" {
		return true
	}
	// Refuse any variable expansion or traversal inside the workspace suffix.
	if strings.Contains(rest, "$") {
		return false
	}
	for _, seg := range strings.Split(rest, "/") {
		if seg == ".." {
			return false
		}
	}
	return true
}
