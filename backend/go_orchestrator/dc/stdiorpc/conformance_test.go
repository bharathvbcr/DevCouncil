package stdiorpc

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

type methodSpec struct {
	Description string                       `json:"description"`
	Required    map[string]string            `json:"required"`
	Nested      map[string]map[string]string `json:"nested"`
	Absent      []string                     `json:"absent"`
}

type componentSpec struct {
	Binary    string                `json:"binary"`
	ServeArgs []string              `json:"serve_args"`
	Methods   map[string]methodSpec `json:"methods"`
}

type protocolSchema struct {
	Protocol   string                   `json:"protocol"`
	Version    int                      `json:"version"`
	Components map[string]componentSpec `json:"components"`
}

func loadProtocolSchema(t *testing.T) protocolSchema {
	t.Helper()
	path := filepath.Join(testsupport.RepoRoot(t), "protocols", "stdio-rpc", "v1.schema.json")
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("reading %s: %v", path, err)
	}
	var schema protocolSchema
	if err := json.Unmarshal(raw, &schema); err != nil {
		t.Fatalf("parsing %s: %v", path, err)
	}
	if schema.Protocol != ProtocolName || schema.Version != ProtocolVersion {
		t.Fatalf("unexpected protocol header in schema: %q v%d", schema.Protocol, schema.Version)
	}
	for _, comp := range []string{"devmap", "dcstore", "dcverify", "dcgrep"} {
		if _, ok := schema.Components[comp]; !ok {
			t.Fatalf("schema missing component %q", comp)
		}
	}
	if got := len(schema.Components["devmap"].Methods); got < 27 {
		t.Fatalf("schema devmap catalog has %d methods, want at least 27", got)
	}
	return schema
}

func jsonType(v any) string {
	switch v.(type) {
	case string:
		return "string"
	case float64:
		return "number"
	case bool:
		return "boolean"
	case []any:
		return "array"
	case map[string]any:
		return "object"
	case nil:
		return "null"
	}
	return "unknown"
}

func assertConforms(t *testing.T, label string, raw json.RawMessage, spec methodSpec) map[string]any {
	t.Helper()
	var doc map[string]any
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatalf("%s: result is not a JSON object (%v): %s", label, err, string(raw))
	}
	for field, wantType := range spec.Required {
		got, ok := doc[field]
		if !ok {
			t.Errorf("%s: missing required field %q in %s", label, field, string(raw))
			continue
		}
		if gotType := jsonType(got); gotType != wantType {
			t.Errorf("%s: field %q has type %s, want %s", label, field, gotType, wantType)
		}
	}
	for field, nested := range spec.Nested {
		obj, ok := doc[field].(map[string]any)
		if !ok {
			t.Errorf("%s: nested object %q missing or not an object", label, field)
			continue
		}
		for subField, wantType := range nested {
			got, ok := obj[subField]
			if !ok || jsonType(got) != wantType {
				t.Errorf("%s: nested field %s.%s is not %s", label, field, subField, wantType)
			}
		}
	}
	for _, field := range spec.Absent {
		if _, ok := doc[field]; ok {
			t.Errorf("%s: forbidden field %q present", label, field)
		}
	}
	return doc
}

func gitRun(t *testing.T, dir string, args ...string) {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
	cmd.Env = append(os.Environ(),
		"GIT_AUTHOR_NAME=Conformance",
		"GIT_AUTHOR_EMAIL=conformance@example.com",
		"GIT_COMMITTER_NAME=Conformance",
		"GIT_COMMITTER_EMAIL=conformance@example.com",
	)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git %v failed: %v\n%s", args, err, out)
	}
}

func createFixtureGitRepo(t *testing.T) string {
	t.Helper()
	root := t.TempDir()
	gitRun(t, root, "init")
	gitRun(t, root, "config", "user.email", "conformance@example.com")
	gitRun(t, root, "config", "user.name", "Conformance")

	if err := os.MkdirAll(filepath.Join(root, "src"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "src", "lib.rs"), []byte(
		"pub const GREETING: &str = \"hello-rpc\";\n"+
			"pub fn helper(x: i32) -> i32 { x + 1 }\n"+
			"pub fn entry(x: i32) -> i32 { helper(x) }\n"+
			"pub fn unused_fn() -> i32 { 42 }\n",
	), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "src", "lib_test.rs"), []byte(
		"fn test_entry() { assert_eq!(entry(1), 2); }\n",
	), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "README.md"), []byte(
		"# Fixture\nSee `src/lib.rs`.\n",
	), 0o644); err != nil {
		t.Fatal(err)
	}
	gitRun(t, root, "add", ".")
	gitRun(t, root, "commit", "-m", "initial fixture")

	// Second commit so blast/suspects have a valid --since HEAD~1 range.
	if err := os.WriteFile(filepath.Join(root, "src", "lib.rs"), []byte(
		"pub const GREETING: &str = \"hello-rpc\";\n"+
			"pub fn helper(x: i32) -> i32 { x + 2 }\n"+
			"pub fn entry(x: i32) -> i32 { helper(x) }\n"+
			"pub fn unused_fn() -> i32 { 42 }\n",
	), 0o644); err != nil {
		t.Fatal(err)
	}
	gitRun(t, root, "add", ".")
	gitRun(t, root, "commit", "-m", "bump helper")
	return root
}

func assertAllMethodsReplayed(t *testing.T, comp string, spec componentSpec, replayed map[string]bool) {
	t.Helper()
	for method := range spec.Methods {
		if !replayed[method] {
			t.Errorf("%s: schema method %q was not replayed by the conformance runner", comp, method)
		}
	}
}

// TestStdioRpcVersionMismatchAllComponents proves that every component returns
// a structured `unsupported_version` negotiation error rather than a generic
// stream error when dialed with an unsupported framing version.
func TestStdioRpcVersionMismatchAllComponents(t *testing.T) {
	db := filepath.Join(t.TempDir(), "state.sqlite")
	cases := []struct {
		name string
		bin  string
		args []string
	}{
		{"devmap", testsupport.Devmap(t), []string{"serve-rpc"}},
		{"dcstore", testsupport.DCStore(t), []string{"--db", db, "serve-rpc"}},
		{"dcverify", testsupport.DCVerify(t), []string{"serve-rpc"}},
		{"dcgrep", testsupport.DCGrep(t), []string{"serve-rpc"}},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			sess, err := Dial(ctx, tc.bin, tc.args, &DialOptions{
				ProtocolVersion: 99,
				ClientName:      "conformance-version-mismatch",
			})
			if sess != nil {
				sess.Close()
				t.Fatalf("%s: expected version mismatch error, got negotiated session", tc.name)
			}
			var mismatch *VersionMismatchError
			if !errors.As(err, &mismatch) {
				t.Fatalf("%s: expected structured VersionMismatchError, got %T: %v", tc.name, err, err)
			}
			if mismatch.RequestedVersion != 99 {
				t.Fatalf("%s: want RequestedVersion=99, got %d", tc.name, mismatch.RequestedVersion)
			}
			if len(mismatch.SupportedVersions) == 0 || mismatch.SupportedVersions[0] != 1 {
				t.Fatalf("%s: want SupportedVersions=[1], got %v", tc.name, mismatch.SupportedVersions)
			}
		})
	}
}

// TestTheLiveStdioRpcConformance replays every method defined in
// protocols/stdio-rpc/v1.schema.json against all four live binaries (devmap,
// dcstore, dcverify, dcgrep) over the unified versioned framed stdio RPC
// transport.
func TestTheLiveStdioRpcConformance(t *testing.T) {
	schema := loadProtocolSchema(t)

	t.Run("devmap", func(t *testing.T) {
		replayDevmap(t, schema.Components["devmap"])
	})
	t.Run("dcstore", func(t *testing.T) {
		replayDCStore(t, schema.Components["dcstore"])
	})
	t.Run("dcverify", func(t *testing.T) {
		replayDCVerify(t, schema.Components["dcverify"])
	})
	t.Run("dcgrep", func(t *testing.T) {
		replayDCGrep(t, schema.Components["dcgrep"])
	})
}

func copyDevmapForIntegrate(t *testing.T, src string) string {
	t.Helper()
	data, err := os.ReadFile(src)
	if err != nil {
		t.Fatalf("reading devmap binary %s: %v", src, err)
	}
	dst := filepath.Join(t.TempDir(), filepath.Base(src))
	// #nosec G306 -- copying a test executable so devmap integrate does not refuse target/devcouncil-testbin.
	if err := os.WriteFile(dst, data, 0o700); err != nil {
		t.Fatalf("writing devmap copy %s: %v", dst, err)
	}
	return dst
}

func replayDevmap(t *testing.T, spec componentSpec) {
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Minute)
	defer cancel()

	root := createFixtureGitRepo(t)
	home := t.TempDir()
	bin := copyDevmapForIntegrate(t, testsupport.Devmap(t))

	sess, err := Dial(ctx, bin, []string{"--root", root, "serve-rpc"}, &DialOptions{
		ClientName: "conformance-devmap",
		Env:        testsupport.HostConfigChildEnv(home),
		Dir:        root,
	})
	if err != nil {
		t.Fatalf("dial devmap serve-rpc: %v", err)
	}
	defer sess.Close()

	ready := sess.Ready()
	if ready.Component != "devmap" || ready.Version != ProtocolVersion {
		t.Fatalf("unexpected devmap READY: %+v", ready)
	}

	replayed := map[string]bool{}
	callOK := func(method string, args []string, stdin string) map[string]any {
		t.Helper()
		replayed[method] = true
		resp, err := sess.Call(ctx, Request{
			ID:     "devmap-" + method,
			Method: method,
			Args:   args,
			Stdin:  stdin,
			Cwd:    root,
		})
		if err != nil {
			t.Fatalf("devmap %s %v failed: %v", method, args, err)
		}
		if !resp.OK || resp.Status != "ok" {
			t.Fatalf("devmap %s: unexpected envelope: %+v", method, resp)
		}
		return assertConforms(t, "devmap/"+method, resp.Result, spec.Methods[method])
	}

	// 1. build (must preserve unchanged build_result contract)
	callOK("build", []string{root}, "")
	// 2-23. graph, query, and lifecycle commands
	callOK("status", nil, "")
	callOK("search", []string{"--", "helper"}, "")
	callOK("ask", []string{"--", "helper"}, "")
	callOK("deps", []string{"--", "src/lib.rs"}, "")
	callOK("impact", []string{"--", "helper"}, "")
	callOK("neighbors", []string{"--", "helper"}, "")
	callOK("trace", []string{"--", "entry", "helper"}, "")
	callOK("dead", nil, "")
	callOK("skeleton", []string{"--", "src/lib.rs"}, "")
	callOK("suspects", []string{"--since", "HEAD~1", "--", "entry"}, "")
	callOK("blast", []string{"--since=HEAD~1"}, "")
	callOK("explore", []string{"--", "helper"}, "")
	callOK("literals", []string{"--", "hello-rpc"}, "")
	callOK("doc-drift", []string{"README.md"}, "")
	callOK("affected", []string{"--", "helper"}, "")
	callOK("preview", []string{"--file", "src/lib.rs", "--content", "-"},
		"pub fn entry(x: i32) -> i32 { x }\n")
	callOK("clones", nil, "")
	mapOut := filepath.Join(t.TempDir(), "repo_map.json")
	graphOut := filepath.Join(t.TempDir(), "code_graph.json")
	callOK("manifest", []string{root, "--output", mapOut, "--graph-output", graphOut}, "")
	callOK("freshness", []string{root}, "")
	callOK("paths", []string{root}, "")
	callOK("history", nil, "")
	callOK("snapshots", []string{"list"}, "")

	// 24-27. integrate, skills, agents, version
	serversJSON := `{"servers":[{"name":"conformance-probe","command":"` +
		testsupport.AbsoluteFixturePath("/opt/probe/bin/probe") + `","args":["mcp"]}]}`
	callOK("integrate", []string{"claude", "--project-root", root, "--servers-stdin", "--check"}, serversJSON)
	callOK("skills", []string{"install", "--project-root", root, "--library-stdin", "--check"}, `{"skills":[]}`)
	callOK("agents", []string{"install", "--project-root", root, "--agents-stdin", "--check"}, `{"agents":[],"rules":[]}`)
	callOK("version", nil, "")

	assertAllMethodsReplayed(t, "devmap", spec, replayed)
}

func replayDCStore(t *testing.T, spec componentSpec) {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	db := filepath.Join(t.TempDir(), "state.sqlite")
	testsupport.SeedTask(t, db, testsupport.TaskSeed{
		ID:    "TASK-RPC-1",
		Title: "RPC Conformance Task",
		Scope: `{"planned_files":["src/lib.rs"]}`,
	})
	bin := testsupport.DCStore(t)

	sess, err := Dial(ctx, bin, []string{"--db", db, "serve-rpc"}, &DialOptions{
		ClientName: "conformance-dcstore",
	})
	if err != nil {
		t.Fatalf("dial dcstore serve-rpc: %v", err)
	}
	defer sess.Close()

	if sess.Ready().Component != "dcstore" {
		t.Fatalf("unexpected dcstore READY: %+v", sess.Ready())
	}

	replayed := map[string]bool{}
	callOK := func(method string, args ...string) map[string]any {
		t.Helper()
		replayed[method] = true
		resp, err := sess.Call(ctx, Request{
			ID:     "dcstore-" + method,
			Method: method,
			Args:   args,
		})
		if err != nil {
			t.Fatalf("dcstore %s %v failed: %v", method, args, err)
		}
		if !resp.OK || resp.Status != "ok" {
			t.Fatalf("dcstore %s: unexpected envelope: %+v", method, resp)
		}
		return assertConforms(t, "dcstore/"+method, resp.Result, spec.Methods[method])
	}

	callOK("health")
	callOK("version")
	callOK("work", "--method", "health", "--input", "{}")
	acq := callOK("acquire", "--task", "TASK-RPC-1", "--owner", "conformance", "--ttl-seconds", "300")
	leaseObj, _ := acq["lease"].(map[string]any)
	token, _ := leaseObj["token"].(string)
	if token == "" {
		t.Fatalf("dcstore acquire returned empty token: %v", acq)
	}
	callOK("diagnose", "--task", "TASK-RPC-1", "--token", token)
	callOK("renew", "--task", "TASK-RPC-1", "--token", token, "--ttl-seconds", "300")
	callOK("scope-append", "--task", "TASK-RPC-1", "--token", token, "--expected", "[]", "--appended", `["src/extra.rs"]`)
	callOK("active", "--task", "TASK-RPC-1")
	callOK("task", "--task", "TASK-RPC-1")
	callOK("ready")
	callOK("local-repository")
	callOK("list")
	callOK("evidence-append", "--task", "TASK-RPC-1", "--type", "test", "--data", `{"ok":true}`)
	callOK("evidence-list", "--task", "TASK-RPC-1")
	callOK("review-append",
		"--task", "TASK-RPC-1",
		"--acceptance-criterion-id", "AC-1",
		"--subject-hash", "deadbeef",
		"--record", `{"summary":"ok"}`,
	)
	callOK("reviews", "--task", "TASK-RPC-1")
	callOK("requirements", "--task", "TASK-RPC-1")
	callOK("gap-upsert",
		"--task", "TASK-RPC-1",
		"--id", "GAP-1",
		"--gap-type", "test_gap",
		"--severity", "low",
		"--description", "conformance gap",
		"--status", "open",
	)
	callOK("gaps", "--task", "TASK-RPC-1")
	callOK("gap-history", "--task", "TASK-RPC-1")
	callOK("gaps-replace", "--task", "TASK-RPC-1", "--wire", "5:DCVC11:N1:0")
	callOK("gaps-clear", "--task", "TASK-RPC-1")
	callOK("run-record",
		"--id", "RUN-1",
		"--task", "TASK-RPC-1",
		"--sandbox", "local",
		"--status", "completed",
		"--started-at", "2026-01-01T00:00:00Z",
	)
	callOK("runs", "--task", "TASK-RPC-1")
	callOK("run-get", "--id", "RUN-1")
	callOK("handoff",
		"--id", "HO-1",
		"--task", "TASK-RPC-1",
		"--from-agent", "a",
		"--to-agent", "b",
		"--run-id", "RUN-1",
		"--manifest-path", "/tmp/manifest.json",
		"--status", "ready",
		"--created-at", "2026-01-01T00:00:00Z",
	)
	callOK("handoff-get", "--id", "HO-1")
	callOK("release", "--task", "TASK-RPC-1", "--token", token)

	assertAllMethodsReplayed(t, "dcstore", spec, replayed)
}

func replayDCVerify(t *testing.T, spec componentSpec) {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	bin := testsupport.DCVerify(t)
	sess, err := Dial(ctx, bin, []string{"serve-rpc"}, &DialOptions{
		ClientName: "conformance-dcverify",
	})
	if err != nil {
		t.Fatalf("dial dcverify serve-rpc: %v", err)
	}
	defer sess.Close()

	if sess.Ready().Component != "dcverify" {
		t.Fatalf("unexpected dcverify READY: %+v", sess.Ready())
	}

	replayed := map[string]bool{}
	callOK := func(method string, args []string, stdin string) map[string]any {
		t.Helper()
		replayed[method] = true
		resp, err := sess.Call(ctx, Request{
			ID:     "dcverify-" + method,
			Method: method,
			Args:   args,
			Stdin:  stdin,
		})
		if err != nil {
			t.Fatalf("dcverify %s failed: %v", method, err)
		}
		if !resp.OK || resp.Status != "ok" {
			t.Fatalf("dcverify %s: unexpected envelope: %+v", method, resp)
		}
		return assertConforms(t, "dcverify/"+method, resp.Result, spec.Methods[method])
	}

	callOK("health", nil, "")
	callOK("version", nil, "")

	diff := strings.Join([]string{
		"diff --git a/src/lib.rs b/src/lib.rs",
		"index 1111111..2222222 100644",
		"--- a/src/lib.rs",
		"+++ b/src/lib.rs",
		"@@ -1 +1,2 @@",
		" pub fn a() {}",
		"+pub fn b() -> i32 { 1 }",
		"",
	}, "\n")
	callOK("check", []string{"--planned", "src/lib.rs"}, diff)

	// Replay evidence-check (missing flags returns structured RPCError rather
	// than stream failure, proving the method is wired and error envelope holds).
	replayed["evidence-check"] = true
	resp, err := sess.Call(ctx, Request{
		ID:     "dcverify-evidence-check",
		Method: "evidence-check",
	})
	var rpcErr *RPCError
	if !errors.As(err, &rpcErr) {
		t.Fatalf("dcverify evidence-check without flags: expected structured RPCError, got resp=%+v err=%v", resp, err)
	}
	if rpcErr.Code != "command_failed" {
		t.Fatalf("dcverify evidence-check: want code=command_failed, got %q", rpcErr.Code)
	}

	assertAllMethodsReplayed(t, "dcverify", spec, replayed)
}

func replayDCGrep(t *testing.T, spec componentSpec) {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	root := createFixtureGitRepo(t)
	bin := testsupport.DCGrep(t)
	sess, err := Dial(ctx, bin, []string{"serve-rpc"}, &DialOptions{
		ClientName: "conformance-dcgrep",
	})
	if err != nil {
		t.Fatalf("dial dcgrep serve-rpc: %v", err)
	}
	defer sess.Close()

	if sess.Ready().Component != "dcgrep" {
		t.Fatalf("unexpected dcgrep READY: %+v", sess.Ready())
	}

	replayed := map[string]bool{}
	callOK := func(method string, stdin string) map[string]any {
		t.Helper()
		replayed[method] = true
		resp, err := sess.Call(ctx, Request{
			ID:     "dcgrep-" + method,
			Method: method,
			Stdin:  stdin,
		})
		if err != nil {
			t.Fatalf("dcgrep %s failed: %v", method, err)
		}
		if !resp.OK || resp.Status != "ok" {
			t.Fatalf("dcgrep %s: unexpected envelope: %+v", method, resp)
		}
		return assertConforms(t, "dcgrep/"+method, resp.Result, spec.Methods[method])
	}

	rootJSON, _ := json.Marshal(root)
	callOK("health", "")
	callOK("version", "")
	callOK("search", `{"root":`+string(rootJSON)+`,"pattern":"hello-rpc"}`)
	callOK("files", `{"root":`+string(rootJSON)+`}`)
	callOK("index", `{"root":`+string(rootJSON)+`}`)
	callOK("rank", `{"root":`+string(rootJSON)+`,"query":"helper"}`)

	assertAllMethodsReplayed(t, "dcgrep", spec, replayed)
}
