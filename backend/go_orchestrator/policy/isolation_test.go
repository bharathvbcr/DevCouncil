package policy

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"sort"
	"strings"
	"testing"
)

type isolationProtocolSchema struct {
	Schema string `json:"$schema"`
	ID     string `json:"$id"`
	Defs   struct {
		IsolationPosture struct {
			Enum    []string `json:"enum"`
			Default string   `json:"default"`
		} `json:"isolationPosture"`
		SandboxOwner struct {
			Enum []string `json:"enum"`
		} `json:"sandboxOwner"`
		ContainerRuntimeKind struct {
			Enum []string `json:"enum"`
		} `json:"containerRuntimeKind"`
		EgressMode struct {
			Enum []string `json:"enum"`
		} `json:"egressMode"`
		DevcontainerVerdict struct {
			Enum []string `json:"enum"`
		} `json:"devcontainerVerdict"`
		EgressPolicy struct {
			Required   []string       `json:"required"`
			Properties map[string]any `json:"properties"`
		} `json:"egressPolicy"`
		ResourceLimits struct {
			Properties map[string]any `json:"properties"`
		} `json:"resourceLimits"`
		IsolationPolicy struct {
			Required   []string       `json:"required"`
			Properties map[string]any `json:"properties"`
		} `json:"isolationPolicy"`
		EffectiveIsolation struct {
			Required   []string       `json:"required"`
			Properties map[string]any `json:"properties"`
		} `json:"effectiveIsolation"`
		EnterprisePostureFloor struct {
			Required   []string       `json:"required"`
			Properties map[string]any `json:"properties"`
		} `json:"enterprisePostureFloor"`
		FloorViolation struct {
			Required   []string       `json:"required"`
			Properties map[string]any `json:"properties"`
		} `json:"floorViolation"`
		DevcontainerAudit struct {
			Required   []string       `json:"required"`
			Properties map[string]any `json:"properties"`
		} `json:"devcontainerAudit"`
	} `json:"$defs"`
}

func loadIsolationSchema(t *testing.T) isolationProtocolSchema {
	t.Helper()
	path, err := filepath.Abs(filepath.Join("..", "..", "..", "protocols", "isolation", "v1.schema.json"))
	if err != nil {
		t.Fatalf("resolving isolation schema path: %v", err)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("reading %s: %v", path, err)
	}
	var s isolationProtocolSchema
	if err := json.Unmarshal(raw, &s); err != nil {
		t.Fatalf("parsing %s: %v", path, err)
	}
	return s
}

func TestIsolationSchemaParity(t *testing.T) {
	schema := loadIsolationSchema(t)

	assertEnumParity := func(name string, goVals []string, schemaVals []string) {
		t.Helper()
		a := slices.Clone(goVals)
		b := slices.Clone(schemaVals)
		sort.Strings(a)
		sort.Strings(b)
		if !slices.Equal(a, b) {
			t.Fatalf("%s enum mismatch: go=%v schema=%v", name, a, b)
		}
	}

	assertEnumParity("IsolationPosture",
		[]string{string(PostureNative), string(PostureContained), string(PostureContainer)},
		schema.Defs.IsolationPosture.Enum,
	)
	if schema.Defs.IsolationPosture.Default != string(DefaultIsolationPosture) {
		t.Fatalf("IsolationPosture default mismatch: go=%q schema=%q", DefaultIsolationPosture, schema.Defs.IsolationPosture.Default)
	}
	if got := DefaultIsolationPolicy(); got.Posture != PostureContained {
		t.Fatalf("DefaultIsolationPolicy().Posture = %q, want %q", got.Posture, PostureContained)
	}
	assertEnumParity("SandboxOwner",
		[]string{
			string(SandboxOwnerNone),
			string(SandboxOwnerProviderCodex),
			string(SandboxOwnerProviderClaude),
			string(SandboxOwnerProviderAgy),
			string(SandboxOwnerWaylodeSeatbelt),
			string(SandboxOwnerWaylodeBwrap),
			string(SandboxOwnerOCIContainer),
			string(SandboxOwnerAppleMicroVM),
			string(SandboxOwnerRemoteContainer),
		},
		schema.Defs.SandboxOwner.Enum,
	)
	assertEnumParity("ContainerRuntimeKind",
		[]string{
			string(RuntimeAuto),
			string(RuntimeDocker),
			string(RuntimePodman),
			string(RuntimeKiri),
			string(RuntimeOrbStack),
			string(RuntimeColima),
			string(RuntimeRancher),
			string(RuntimeAppleContainer),
			string(RuntimeRemoteSSH),
		},
		schema.Defs.ContainerRuntimeKind.Enum,
	)
	assertEnumParity("EgressMode",
		[]string{string(EgressOpen), string(EgressAllowlist), string(EgressDenyAll)},
		schema.Defs.EgressMode.Enum,
	)
	assertEnumParity("DevcontainerVerdict",
		[]string{string(DevcontainerAllow), string(DevcontainerWarn), string(DevcontainerBlock)},
		schema.Defs.DevcontainerVerdict.Enum,
	)

	assertStructKeysMatchSchema := func(name string, v any, props map[string]any, required []string) {
		t.Helper()
		raw, err := json.Marshal(v)
		if err != nil {
			t.Fatalf("marshaling %s: %v", name, err)
		}
		var m map[string]any
		if err := json.Unmarshal(raw, &m); err != nil {
			t.Fatalf("unmarshaling %s: %v", name, err)
		}
		for k := range m {
			if _, ok := props[k]; !ok {
				t.Errorf("%s emitted field %q absent from schema", name, k)
			}
		}
		for _, req := range required {
			if _, ok := m[req]; !ok {
				t.Errorf("%s missing required schema field %q", name, req)
			}
		}
	}

	assertStructKeysMatchSchema("EgressPolicy", EgressPolicy{
		Mode:                    EgressAllowlist,
		AllowedDomains:          []string{"api.anthropic.com"},
		DenyRawIPs:              true,
		InjectCredentialOrigins: []string{"https://api.anthropic.com"},
	}, schema.Defs.EgressPolicy.Properties, schema.Defs.EgressPolicy.Required)

	assertStructKeysMatchSchema("ResourceLimits", ResourceLimits{
		MemoryMiB: 4096,
		CPUs:      2.5,
		PidsLimit: 512,
	}, schema.Defs.ResourceLimits.Properties, nil)

	assertStructKeysMatchSchema("IsolationPolicy", IsolationPolicy{
		Posture: PostureContainer,
		Runtime: RuntimeDocker,
		Egress: EgressPolicy{
			Mode:       EgressDenyAll,
			DenyRawIPs: true,
		},
		Limits:                 ResourceLimits{MemoryMiB: 2048, CPUs: 2, PidsLimit: 256},
		DenyRead:               []string{".ssh"},
		DenyWrite:              []string{".git/hooks"},
		WritableRoots:          []string{"/workspace"},
		AllowDevcontainer:      true,
		BreakGlassDevcontainer: false,
	}, schema.Defs.IsolationPolicy.Properties, schema.Defs.IsolationPolicy.Required)

	assertStructKeysMatchSchema("EffectiveIsolation", EffectiveIsolation{
		Owner:          SandboxOwnerOCIContainer,
		Posture:        PostureContainer,
		Runtime:        RuntimeDocker,
		EgressMode:     EgressAllowlist,
		Limits:         ResourceLimits{MemoryMiB: 2048, CPUs: 2, PidsLimit: 256},
		DegradedReason: "test",
	}, schema.Defs.EffectiveIsolation.Properties, schema.Defs.EffectiveIsolation.Required)

	assertStructKeysMatchSchema("EnterprisePostureFloor", EnterprisePostureFloor{
		MinPosture:                  PostureContained,
		MandatoryDenyRead:           []string{"~/.ssh"},
		AllowedDomainsCap:           []string{"api.anthropic.com"},
		AllowBreakGlassDevcontainer: false,
	}, schema.Defs.EnterprisePostureFloor.Properties, schema.Defs.EnterprisePostureFloor.Required)

	assertStructKeysMatchSchema("FloorViolation", FloorViolation{
		Field:   "posture",
		Rule:    "enterprise.posture_below_floor",
		Message: "below floor",
	}, schema.Defs.FloorViolation.Properties, schema.Defs.FloorViolation.Required)

	assertStructKeysMatchSchema("DevcontainerAudit", DevcontainerAudit{
		Allowed:        true,
		Verdict:        DevcontainerAllow,
		Strict:         true,
		AdmittedFields: []string{"image"},
		BlockedReasons: []string{"none"},
		Warnings:       []string{"warn"},
		Findings:       []DevcontainerFinding{{Rule: "r", Severity: "hard", Field: "f", Detail: "d"}},
	}, schema.Defs.DevcontainerAudit.Properties, schema.Defs.DevcontainerAudit.Required)
}

func TestCanSpawnChildMonotonicContainment(t *testing.T) {
	cases := []struct {
		parent IsolationPosture
		child  IsolationPosture
		want   bool
	}{
		{PostureNative, PostureNative, true},
		{PostureNative, PostureContained, true},
		{PostureNative, PostureContainer, true},
		{PostureContained, PostureNative, false},
		{PostureContained, PostureContained, true},
		{PostureContained, PostureContainer, true},
		{PostureContainer, PostureNative, false},
		{PostureContainer, PostureContained, false},
		{PostureContainer, PostureContainer, true},
		// Fail closed on empty or unknown postures.
		{"", PostureNative, false},
		{PostureNative, "", false},
		{"yolo", PostureContainer, false},
		{PostureContainer, "host", false},
	}
	for _, tc := range cases {
		if got := CanSpawnChild(tc.parent, tc.child); got != tc.want {
			t.Errorf("CanSpawnChild(%q, %q) = %v, want %v", tc.parent, tc.child, got, tc.want)
		}
	}
}

func TestEnterpriseFloorEnforcement(t *testing.T) {
	t.Run("fails closed when requested posture is below floor", func(t *testing.T) {
		floor := EnterprisePostureFloor{
			MinPosture:        PostureContained,
			MandatoryDenyRead: []string{"~/.ssh", "~/.corporate-keys"},
			AllowedDomainsCap: []string{"api.anthropic.com", "*.github.com"},
		}
		req := IsolationPolicy{
			Posture: PostureNative,
			Egress: EgressPolicy{
				Mode:       EgressDenyAll,
				DenyRawIPs: true,
			},
		}
		got, violations := EnforceFloor(req, floor)
		if got.Posture != PostureContained {
			t.Fatalf("Posture = %q, want %q", got.Posture, PostureContained)
		}
		if len(violations) != 1 || violations[0].Rule != "enterprise.posture_below_floor" {
			t.Fatalf("violations = %+v, want single posture_below_floor violation", violations)
		}
		for _, p := range floor.MandatoryDenyRead {
			if !slices.Contains(got.DenyRead, p) {
				t.Errorf("enforced DenyRead %v missing mandatory path %q", got.DenyRead, p)
			}
		}
	})

	t.Run("container floor raises contained request and defaults runtime", func(t *testing.T) {
		floor := EnterprisePostureFloor{MinPosture: PostureContainer}
		req := IsolationPolicy{
			Posture: PostureContained,
			Egress:  EgressPolicy{Mode: EgressDenyAll, DenyRawIPs: true},
		}
		got, violations := EnforceFloor(req, floor)
		if got.Posture != PostureContainer {
			t.Fatalf("Posture = %q, want %q", got.Posture, PostureContainer)
		}
		if got.Runtime != RuntimeAuto {
			t.Fatalf("Runtime = %q, want %q", got.Runtime, RuntimeAuto)
		}
		if len(violations) != 1 {
			t.Fatalf("violations = %+v, want 1", violations)
		}
	})

	t.Run("invalid requested or floor posture fails closed", func(t *testing.T) {
		got, violations := EnforceFloor(
			IsolationPolicy{Posture: "bogus", Egress: EgressPolicy{Mode: ""}},
			EnterprisePostureFloor{MinPosture: PostureContained},
		)
		if got.Posture != PostureContained {
			t.Fatalf("Posture = %q, want %q", got.Posture, PostureContained)
		}
		if got.Egress.Mode != EgressDenyAll {
			t.Fatalf("Egress.Mode = %q, want %q", got.Egress.Mode, EgressDenyAll)
		}
		if len(violations) < 2 {
			t.Fatalf("expected >= 2 violations, got %+v", violations)
		}

		got2, violations2 := EnforceFloor(
			IsolationPolicy{Posture: PostureContainer, Egress: EgressPolicy{Mode: EgressDenyAll}},
			EnterprisePostureFloor{MinPosture: "bogus"},
		)
		if got2.Posture != PostureContainer || len(violations2) == 0 {
			t.Fatalf("invalid floor did not fail closed: got=%+v violations=%+v", got2, violations2)
		}
	})

	t.Run("enforces AllowedDomainsCap and denies break-glass devcontainer", func(t *testing.T) {
		floor := EnterprisePostureFloor{
			MinPosture:                  PostureContained,
			AllowedDomainsCap:           []string{"api.anthropic.com", "*.github.com"},
			AllowBreakGlassDevcontainer: false,
		}
		req := IsolationPolicy{
			Posture: PostureContainer,
			Runtime: RuntimeDocker,
			Egress: EgressPolicy{
				Mode:           EgressAllowlist,
				AllowedDomains: []string{"api.github.com", "evil.example", "notgithub.com"},
				DenyRawIPs:     true,
			},
			BreakGlassDevcontainer: true,
		}
		got, violations := EnforceFloor(req, floor)
		if !slices.Equal(got.Egress.AllowedDomains, []string{"api.github.com"}) {
			t.Fatalf("AllowedDomains = %v, want [api.github.com]", got.Egress.AllowedDomains)
		}
		if got.BreakGlassDevcontainer {
			t.Fatal("BreakGlassDevcontainer must be false when enterprise floor disallows it")
		}
		if len(violations) != 3 {
			t.Fatalf("expected 3 violations (2 domains + break_glass), got %+v", violations)
		}

		// Open egress under cap tightens to allowlist of cap.
		reqOpen := IsolationPolicy{
			Posture: PostureContainer,
			Egress:  EgressPolicy{Mode: EgressOpen, DenyRawIPs: true},
		}
		gotOpen, violOpen := EnforceFloor(reqOpen, floor)
		if gotOpen.Egress.Mode != EgressAllowlist {
			t.Fatalf("open egress under cap became %q, want %q", gotOpen.Egress.Mode, EgressAllowlist)
		}
		if !slices.Equal(gotOpen.Egress.AllowedDomains, []string{"api.anthropic.com", "*.github.com"}) {
			t.Fatalf("capped AllowedDomains = %v", gotOpen.Egress.AllowedDomains)
		}
		if len(violOpen) != 1 {
			t.Fatalf("violOpen = %+v, want 1", violOpen)
		}
	})

	t.Run("rejects writable root colliding with MandatoryDenyRead", func(t *testing.T) {
		floor := EnterprisePostureFloor{
			MinPosture:        PostureContained,
			MandatoryDenyRead: []string{"/Users/alice/.ssh"},
		}
		req := IsolationPolicy{
			Posture:       PostureContained,
			Egress:        EgressPolicy{Mode: EgressDenyAll, DenyRawIPs: true},
			WritableRoots: []string{"/Users/alice/.ssh/keys", "/workspace"},
		}
		got, violations := EnforceFloor(req, floor)
		if !slices.Equal(got.WritableRoots, []string{"/workspace"}) {
			t.Fatalf("WritableRoots = %v, want [/workspace]", got.WritableRoots)
		}
		if len(violations) != 1 || violations[0].Rule != "enterprise.writable_root_conflicts_mandatory_deny_read" {
			t.Fatalf("violations = %+v", violations)
		}
	})

	t.Run("rejects root writable paths colliding with MandatoryDenyRead", func(t *testing.T) {
		floor := EnterprisePostureFloor{
			MinPosture:        PostureContained,
			MandatoryDenyRead: []string{"/Users/alice/.ssh"},
		}
		req := IsolationPolicy{
			Posture:       PostureContained,
			Egress:        EgressPolicy{Mode: EgressDenyAll, DenyRawIPs: true},
			WritableRoots: []string{"/", "/.", "/workspace"},
		}
		got, violations := EnforceFloor(req, floor)
		if !slices.Equal(got.WritableRoots, []string{"/workspace"}) {
			t.Fatalf("WritableRoots = %v, want [/workspace]", got.WritableRoots)
		}
		if len(violations) != 2 {
			t.Fatalf("expected 2 violations for / and /., got %+v", violations)
		}
		for _, v := range violations {
			if v.Rule != "enterprise.writable_root_conflicts_mandatory_deny_read" {
				t.Fatalf("unexpected violation rule: %+v", v)
			}
		}

		// Root in MandatoryDenyRead conflicts with any non-empty writable root.
		rootDenyFloor := EnterprisePostureFloor{
			MinPosture:        PostureContained,
			MandatoryDenyRead: []string{"/"},
		}
		reqWorkspace := IsolationPolicy{
			Posture:       PostureContained,
			Egress:        EgressPolicy{Mode: EgressDenyAll, DenyRawIPs: true},
			WritableRoots: []string{"/workspace"},
		}
		gotRootDeny, violRootDeny := EnforceFloor(reqWorkspace, rootDenyFloor)
		if len(gotRootDeny.WritableRoots) != 0 {
			t.Fatalf("WritableRoots = %v, want empty when MandatoryDenyRead contains /", gotRootDeny.WritableRoots)
		}
		if len(violRootDeny) != 1 || violRootDeny[0].Rule != "enterprise.writable_root_conflicts_mandatory_deny_read" {
			t.Fatalf("violRootDeny = %+v", violRootDeny)
		}
	})

	t.Run("compliant request produces zero violations", func(t *testing.T) {
		floor := EnterprisePostureFloor{
			MinPosture:                  PostureContained,
			MandatoryDenyRead:           []string{"~/.ssh"},
			AllowedDomainsCap:           []string{"api.anthropic.com"},
			AllowBreakGlassDevcontainer: false,
		}
		req := IsolationPolicy{
			Posture: PostureContainer,
			Runtime: RuntimePodman,
			Egress: EgressPolicy{
				Mode:           EgressAllowlist,
				AllowedDomains: []string{"API.ANTHROPIC.COM."},
				DenyRawIPs:     true,
			},
		}
		got, violations := EnforceFloor(req, floor)
		if len(violations) != 0 {
			t.Fatalf("unexpected violations: %+v", violations)
		}
		if !slices.Contains(got.DenyRead, "~/.ssh") {
			t.Fatalf("missing mandatory deny read: %v", got.DenyRead)
		}
	})
}

func TestIsolationProtectedPathsDefaults(t *testing.T) {
	homeRel := DefaultProtectedHomeRelPaths()
	for _, want := range []string{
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
		".config/waylode",
	} {
		if !slices.Contains(homeRel, want) {
			t.Errorf("DefaultProtectedHomeRelPaths missing %q: %v", want, homeRel)
		}
	}
	for _, p := range homeRel {
		if strings.Contains(strings.ToLower(p), "keychain") {
			t.Errorf("DefaultProtectedHomeRelPaths must NOT block macOS Keychain (%q)", p)
		}
		if strings.HasPrefix(p, "/") || strings.HasPrefix(p, "~") {
			t.Errorf("DefaultProtectedHomeRelPaths must return home-relative paths, got %q", p)
		}
	}

	// Verify callers receive a defensive copy.
	homeRel[0] = "mutated"
	if DefaultProtectedHomeRelPaths()[0] == "mutated" {
		t.Fatal("DefaultProtectedHomeRelPaths shared backing slice")
	}

	gitAdmin := ProtectedGitAdminRelPaths()
	wantGit := []string{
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
	if !reflect.DeepEqual(gitAdmin, wantGit) {
		t.Fatalf("ProtectedGitAdminRelPaths = %v, want %v", gitAdmin, wantGit)
	}
	gitAdmin[0] = "mutated"
	if ProtectedGitAdminRelPaths()[0] == "mutated" {
		t.Fatal("ProtectedGitAdminRelPaths shared backing slice")
	}
}

func TestDevcontainerEvaluation(t *testing.T) {
	t.Run("auto-admits safe subset in strict mode", func(t *testing.T) {
		spec := DevcontainerSpec{
			Name:  "go-dev",
			Image: "mcr.microsoft.com/devcontainers/go:1.23",
			Build: &DevcontainerBuild{
				Dockerfile: "Dockerfile",
				Context:    "..",
				Args:       map[string]string{"VARIANT": "1.23"},
			},
			Features: map[string]any{
				"ghcr.io/devcontainers/features/node:1": map[string]any{"version": "22"},
			},
			RemoteEnv:         map[string]string{"GOPROXY": "https://proxy.golang.org"},
			PostCreateCommand: []string{"go", "version"},
		}
		audit := EvaluateDevcontainer(spec, true)
		if !audit.Allowed || audit.Verdict != DevcontainerAllow {
			t.Fatalf("safe subset blocked: %+v", audit)
		}
		wantAdmitted := []string{"image", "build", "features", "remoteEnv", "postCreateCommand"}
		if !slices.Equal(audit.AdmittedFields, wantAdmitted) {
			t.Fatalf("AdmittedFields = %v, want %v", audit.AdmittedFields, wantAdmitted)
		}
		if len(audit.BlockedReasons) != 0 || len(audit.Findings) != 0 {
			t.Fatalf("unexpected findings on safe spec: %+v", audit)
		}
	})

	hardBlockedCases := []struct {
		name     string
		spec     DevcontainerSpec
		wantRule string
	}{
		{
			name:     "initializeCommand string",
			spec:     DevcontainerSpec{Image: "ubuntu", InitializeCommand: "id > /tmp/pwned"},
			wantRule: "devcontainer.initialize_command",
		},
		{
			name:     "initializeCommand array",
			spec:     DevcontainerSpec{Image: "ubuntu", InitializeCommand: []string{"sh", "-c", "id"}},
			wantRule: "devcontainer.initialize_command",
		},
		{
			name:     "privileged bool",
			spec:     DevcontainerSpec{Image: "ubuntu", Privileged: true},
			wantRule: "devcontainer.privileged",
		},
		{
			name:     "runArgs --privileged",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--privileged"}},
			wantRule: "devcontainer.privileged",
		},
		{
			name:     "runArgs --net=host",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--net=host"}},
			wantRule: "devcontainer.host_network",
		},
		{
			name:     "runArgs --network host",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--network", "host"}},
			wantRule: "devcontainer.host_network",
		},
		{
			name:     "runArgs --pid=host",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--pid=host"}},
			wantRule: "devcontainer.host_pid",
		},
		{
			name:     "capAdd ALL",
			spec:     DevcontainerSpec{Image: "ubuntu", CapAdd: []string{"ALL"}},
			wantRule: "devcontainer.cap_add_all",
		},
		{
			name:     "runArgs --cap-add=ALL",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--cap-add=ALL"}},
			wantRule: "devcontainer.cap_add_all",
		},
		{
			name:     "securityOpt seccomp unconfined",
			spec:     DevcontainerSpec{Image: "ubuntu", SecurityOpt: []string{"seccomp=unconfined"}},
			wantRule: "devcontainer.security_opt_unconfined",
		},
		{
			name: "docker.sock mount object",
			spec: DevcontainerSpec{
				Image: "ubuntu",
				Mounts: []DevcontainerMount{
					{Type: "bind", Source: "/var/run/docker.sock", Target: "/var/run/docker.sock"},
				},
			},
			wantRule: "devcontainer.docker_sock_mount",
		},
		{
			name:     "docker.sock runArgs -v",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v", "/var/run/docker.sock:/var/run/docker.sock"}},
			wantRule: "devcontainer.docker_sock_mount",
		},
		{
			name: "host bind mount ~/.ssh",
			spec: DevcontainerSpec{
				Image:  "ubuntu",
				Mounts: []DevcontainerMount{{Type: "bind", Source: "${localEnv:HOME}/.ssh", Target: "/root/.ssh"}},
			},
			wantRule: "devcontainer.sensitive_home_mount",
		},
		{
			name:     "runArgs -v ~/.aws",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v", "~/.aws:/root/.aws:ro"}},
			wantRule: "devcontainer.sensitive_home_mount",
		},
		{
			name:     "mount touching ~/.claude-accounts",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--mount", "type=bind,source=/Users/alice/.claude-accounts,target=/root/.claude-accounts"}},
			wantRule: "devcontainer.sensitive_home_mount",
		},
		{
			name:     "mount touching ~/.codex/auth.json",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v", "~/.codex/auth.json:/root/.codex/auth.json:ro"}},
			wantRule: "devcontainer.sensitive_home_mount",
		},
		{
			name:     "mount touching ~/.config/gh",
			spec:     DevcontainerSpec{Image: "ubuntu", Mounts: []DevcontainerMount{{Type: "bind", Source: "${localEnv:HOME}/.config/gh", Target: "/root/.config/gh"}}},
			wantRule: "devcontainer.sensitive_home_mount",
		},
		{
			name:     "host bind mount outside workspace",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v", "/etc:/host-etc"}},
			wantRule: "devcontainer.host_bind_outside_workspace",
		},
		{
			name:     "workspace traversal bind mount",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--mount", "type=bind,source=${localWorkspaceFolder}/../secret,target=/secret"}},
			wantRule: "devcontainer.host_bind_outside_workspace",
		},
		{
			name: "build.options smuggling --network=host",
			spec: DevcontainerSpec{
				Build: &DevcontainerBuild{
					Dockerfile: "Dockerfile",
					Options:    []string{"--network=host"},
				},
			},
			wantRule: "devcontainer.host_network",
		},
		{
			name:     "runArgs attached -v docker.sock",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v/var/run/docker.sock:/var/run/docker.sock"}},
			wantRule: "devcontainer.docker_sock_mount",
		},
		{
			name:     "runArgs attached -v outside workspace",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v/etc:/host-etc"}},
			wantRule: "devcontainer.host_bind_outside_workspace",
		},
		{
			name:     "runArgs attached -v ~/.ssh",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v~/.ssh:/ssh"}},
			wantRule: "devcontainer.sensitive_home_mount",
		},
		{
			name:     "runArgs --privileged=t",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--privileged=t"}},
			wantRule: "devcontainer.privileged",
		},
		{
			name:     "runArgs --privileged=TRUE",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--privileged=TRUE"}},
			wantRule: "devcontainer.privileged",
		},
		{
			name:     "runArgs --privileged=invalid fails closed",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--privileged=invalid"}},
			wantRule: "devcontainer.privileged",
		},
		{
			name:     "runArgs --privileged= empty fails closed",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--privileged="}},
			wantRule: "devcontainer.privileged",
		},
		{
			name:     "runArgs --device=",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--device=/dev/sda"}},
			wantRule: "devcontainer.host_device",
		},
		{
			name:     "runArgs --device space-separated",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--device", "/dev/kvm:/dev/kvm"}},
			wantRule: "devcontainer.host_device",
		},
		{
			name:     "runArgs --device-cgroup-rule",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--device-cgroup-rule=c 1:* rmw"}},
			wantRule: "devcontainer.device_cgroup_rule",
		},
		{
			name:     "runArgs --cgroupns=host",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--cgroupns=host"}},
			wantRule: "devcontainer.host_namespace",
		},
		{
			name:     "runArgs --cgroupns host",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--cgroupns", "host"}},
			wantRule: "devcontainer.host_namespace",
		},
		{
			name:     "runArgs --pid=container:<id>",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--pid=container:sibling"}},
			wantRule: "devcontainer.host_pid",
		},
		{
			name:     "runArgs --pid container:<id>",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--pid", "container:sibling"}},
			wantRule: "devcontainer.host_pid",
		},
		{
			name:     "runArgs --ipc=container:<id>",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--ipc=container:sibling"}},
			wantRule: "devcontainer.host_namespace",
		},
		{
			name:     "runArgs --ipc container:<id>",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--ipc", "container:sibling"}},
			wantRule: "devcontainer.host_namespace",
		},
		{
			name:     "runArgs --volumes-from=",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--volumes-from=other"}},
			wantRule: "devcontainer.volumes_from",
		},
		{
			name:     "runArgs --volumes-from space-separated",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"--volumes-from", "other"}},
			wantRule: "devcontainer.volumes_from",
		},
		{
			name:     "runArgs Windows -v sensitive home mount",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v", `C:\Users\alice\.ssh:/ssh`}},
			wantRule: "devcontainer.sensitive_home_mount",
		},
		{
			name:     "runArgs Windows attached -v sensitive home mount",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{`-vC:\Users\alice\.ssh:/ssh`}},
			wantRule: "devcontainer.sensitive_home_mount",
		},
		{
			name:     "runArgs Windows -v outside workspace with options",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v", `C:\src:/dst:ro`}},
			wantRule: "devcontainer.host_bind_outside_workspace",
		},
		{
			name:     "runArgs Windows -v Windows target",
			spec:     DevcontainerSpec{Image: "ubuntu", RunArgs: []string{"-v", `C:\src:C:\dst`}},
			wantRule: "devcontainer.host_bind_outside_workspace",
		},
	}

	for _, tc := range hardBlockedCases {
		t.Run(tc.name, func(t *testing.T) {
			for _, strict := range []bool{false, true} {
				audit := EvaluateDevcontainer(tc.spec, strict)
				if audit.Allowed || audit.Verdict != DevcontainerBlock {
					t.Fatalf("strict=%v: expected block, got %+v", strict, audit)
				}
				found := false
				for _, f := range audit.Findings {
					if f.Rule == tc.wantRule && f.Severity == "hard" {
						found = true
						break
					}
				}
				if !found {
					t.Fatalf("strict=%v: missing hard finding %q in %+v", strict, tc.wantRule, audit.Findings)
				}
			}
		})
	}

	t.Run("strict blocks unverified directives while non-strict warns", func(t *testing.T) {
		raw := []byte(`{
			"image": "ubuntu:24.04",
			"onCreateCommand": "echo setup",
			"runArgs": ["--init"],
			"customUnknownFlag": true
		}`)
		var spec DevcontainerSpec
		if err := json.Unmarshal(raw, &spec); err != nil {
			t.Fatalf("unmarshal: %v", err)
		}
		if !slices.Equal(spec.UnknownFields, []string{"customUnknownFlag"}) {
			t.Fatalf("UnknownFields = %v, want [customUnknownFlag]", spec.UnknownFields)
		}

		strictAudit := EvaluateDevcontainer(spec, true)
		if strictAudit.Allowed || strictAudit.Verdict != DevcontainerBlock {
			t.Fatalf("strict mode should block unverified directives: %+v", strictAudit)
		}

		relaxedAudit := EvaluateDevcontainer(spec, false)
		if !relaxedAudit.Allowed || relaxedAudit.Verdict != DevcontainerWarn {
			t.Fatalf("non-strict mode should warn on benign non-hard directives: %+v", relaxedAudit)
		}
	})

	t.Run("Mount JSON round-trip string and object", func(t *testing.T) {
		raw := []byte(`{
			"image": "ubuntu:24.04",
			"mounts": [
				"type=bind,source=${localEnv:HOME}/.claude.json,target=/root/.claude.json",
				{"type": "volume", "source": "go-cache", "target": "/go/pkg"}
			]
		}`)
		var spec DevcontainerSpec
		if err := json.Unmarshal(raw, &spec); err != nil {
			t.Fatalf("unmarshal mounts: %v", err)
		}
		audit := EvaluateDevcontainer(spec, false)
		if audit.Allowed {
			t.Fatalf("mount touching ~/.claude.json must be hard-blocked: %+v", audit)
		}
	})

	t.Run("privileged=false and privileged=0 warn in relaxed mode and block in strict mode", func(t *testing.T) {
		for _, flag := range []string{"--privileged=false", "--privileged=0"} {
			spec := DevcontainerSpec{Image: "ubuntu", RunArgs: []string{flag}}

			strictAudit := EvaluateDevcontainer(spec, true)
			if strictAudit.Allowed || strictAudit.Verdict != DevcontainerBlock {
				t.Fatalf("%s strict=true: expected block, got %+v", flag, strictAudit)
			}

			relaxedAudit := EvaluateDevcontainer(spec, false)
			if !relaxedAudit.Allowed || relaxedAudit.Verdict != DevcontainerWarn {
				t.Fatalf("%s strict=false: expected warn, got %+v", flag, relaxedAudit)
			}
		}
	})

	t.Run("named Docker volumes warn in relaxed mode and block in strict mode", func(t *testing.T) {
		for _, args := range [][]string{
			{"-v", "go-cache:/go/pkg"},
			{"-vgo-cache:/go/pkg"},
		} {
			spec := DevcontainerSpec{Image: "ubuntu", RunArgs: args}

			strictAudit := EvaluateDevcontainer(spec, true)
			if strictAudit.Allowed || strictAudit.Verdict != DevcontainerBlock {
				t.Fatalf("%v strict=true: expected block, got %+v", args, strictAudit)
			}

			relaxedAudit := EvaluateDevcontainer(spec, false)
			if !relaxedAudit.Allowed || relaxedAudit.Verdict != DevcontainerWarn {
				t.Fatalf("%v strict=false: expected warn, got %+v", args, relaxedAudit)
			}
		}
	})
}

func TestParseVolumeFlag(t *testing.T) {
	cases := []struct {
		spec       string
		wantType   string
		wantSource string
		wantTarget string
	}{
		{
			spec:       `C:\Users\alice\.ssh:/ssh`,
			wantType:   "bind",
			wantSource: `C:\Users\alice\.ssh`,
			wantTarget: "/ssh",
		},
		{
			spec:       `C:\src:/dst:ro`,
			wantType:   "bind",
			wantSource: `C:\src`,
			wantTarget: "/dst",
		},
		{
			spec:       `C:\src:C:\dst`,
			wantType:   "bind",
			wantSource: `C:\src`,
			wantTarget: `C:\dst`,
		},
		{
			spec:       `C:\src:C:\dst:ro`,
			wantType:   "bind",
			wantSource: `C:\src`,
			wantTarget: `C:\dst`,
		},
		{
			spec:       "go-cache:/go/pkg",
			wantType:   "volume",
			wantSource: "go-cache",
			wantTarget: "/go/pkg",
		},
		{
			spec:       `go-cache:C:\go\pkg`,
			wantType:   "volume",
			wantSource: "go-cache",
			wantTarget: `C:\go\pkg`,
		},
	}

	for _, tc := range cases {
		got := parseVolumeFlag(tc.spec)
		if got.Type != tc.wantType || got.Source != tc.wantSource || got.Target != tc.wantTarget {
			t.Errorf("parseVolumeFlag(%q) = {Type:%q Source:%q Target:%q}, want {Type:%q Source:%q Target:%q}",
				tc.spec, got.Type, got.Source, got.Target, tc.wantType, tc.wantSource, tc.wantTarget)
		}
	}
}
