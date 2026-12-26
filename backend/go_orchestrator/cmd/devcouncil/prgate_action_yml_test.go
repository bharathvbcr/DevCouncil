package main

import (
	"crypto/sha256"
	"encoding/hex"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// actionYMLScript returns the shell script of one step of action.yml.
func actionYMLScript(t *testing.T, step string) string {
	t.Helper()
	action := mustReadFile(t, filepath.Join("..", "..", "..", "..", "action.yml"))
	_, rest, ok := strings.Cut(action, "- name: "+step+"\n")
	if !ok {
		t.Fatalf("action.yml has no step %q", step)
	}
	if rest, _, _ = strings.Cut(rest, "\n    - name: "); rest == "" {
		t.Fatalf("step %q is empty", step)
	}
	_, script, ok := strings.Cut(rest, "      run: |\n")
	if !ok {
		t.Fatalf("step %q runs no script", step)
	}
	return strings.ReplaceAll("\n"+script, "\n        ", "\n")
}

// TestActionDownloadsManviReleaseBinary runs the real bootstrap script against a
// fake curl. Manvi's scripts/release-build.sh names each binary
// manvi-<version>-<os>-<arch>; it publishes no archive.
func TestActionDownloadsManviReleaseBinary(t *testing.T) {
	testsupport.RequireShellFakes(t)
	bash, err := exec.LookPath("bash")
	if err != nil {
		t.Skip("bash required")
	}
	script := actionYMLScript(t, "Bootstrap DevCouncil binary outside workspace")
	const binary = "#!/bin/sh\necho manvi\n"
	sum := sha256.Sum256([]byte(binary))

	bootstrap := func(t *testing.T, sha string) (output, url, runnerTemp string, err error) {
		tmp := t.TempDir()
		dirs := map[string]string{}
		for _, name := range []string{"fakes", "bin", "workspace", "temp"} {
			dirs[name] = filepath.Join(tmp, name)
			if err := os.Mkdir(dirs[name], 0o755); err != nil {
				t.Fatal(err)
			}
		}
		urlFile := filepath.Join(tmp, "url")
		for path, content := range map[string]string{
			filepath.Join(dirs["bin"], "devcouncil"): "#!/bin/sh\n",
			filepath.Join(dirs["fakes"], "uname"):    "#!/bin/sh\n[ \"$1\" = -s ] && echo Linux || echo x86_64\n",
			filepath.Join(dirs["fakes"], "curl"): "#!/bin/sh\nwhile [ $# -gt 1 ]; do [ \"$1\" = -o ] && out=\"$2\"; shift; done\n" +
				"printf '%s' \"$1\" > '" + urlFile + "'\nprintf '%s\\n' '#!/bin/sh' 'echo manvi' > \"$out\"\n",
		} {
			if err := os.WriteFile(path, []byte(content), 0o755); err != nil { // #nosec G306 -- test executable
				t.Fatal(err)
			}
		}
		outputFile := filepath.Join(tmp, "output")
		cmd := exec.Command(bash, "-c", script)
		cmd.Env = append(os.Environ(),
			"PATH="+dirs["fakes"]+string(os.PathListSeparator)+os.Getenv("PATH"),
			"GITHUB_WORKSPACE="+dirs["workspace"], "RUNNER_TEMP="+dirs["temp"], "GITHUB_OUTPUT="+outputFile,
			"GATE_MODE=enforce", "REVIEW_MODE=manvi-review", "REPO_DIR_IN="+dirs["workspace"], "BIN_DIR_IN="+dirs["bin"],
			"MANVI_VERSION=v0.1.0", "MANVI_EXPECTED_SHA256="+sha, "MANVI_RELEASE_REPO=bharathvbcr/Manvi",
			"VERSION=", "EXPECTED_SHA256=", "RELEASE_REPO=",
		)
		log, err := cmd.CombinedOutput()
		t.Logf("%s", log)
		written, _ := os.ReadFile(outputFile)
		got, _ := os.ReadFile(urlFile)
		return string(written), string(got), dirs["temp"], err
	}

	t.Run("verified", func(t *testing.T) {
		output, url, _, err := bootstrap(t, strings.ToUpper(hex.EncodeToString(sum[:])))
		if err != nil {
			t.Fatal(err)
		}
		if want := "https://github.com/bharathvbcr/Manvi/releases/download/v0.1.0/manvi-v0.1.0-linux-amd64"; url != want {
			t.Fatalf("downloaded %q, want %q", url, want)
		}
		_, manvi, _ := strings.Cut(output, "manvi_bin=")
		manvi = strings.TrimSpace(manvi)
		if got, err := exec.Command(manvi).Output(); err != nil || string(got) != "manvi\n" { // #nosec G204 -- the fake written above
			t.Fatalf("manvi_bin %q does not run: %q, %v", manvi, got, err)
		}
	})
	t.Run("wrong checksum", func(t *testing.T) {
		output, _, temp, err := bootstrap(t, strings.Repeat("0", 64))
		if err == nil || output != "" {
			t.Fatalf("accepted a binary with the wrong checksum: %v, output %q", err, output)
		}
		_ = filepath.WalkDir(temp, func(path string, d os.DirEntry, _ error) error {
			if !d.IsDir() {
				t.Errorf("left %s behind", path)
			}
			return nil
		})
	})
	t.Run("no checksum", func(t *testing.T) {
		if output, url, _, err := bootstrap(t, ""); err == nil || output != "" || url != "" {
			t.Fatalf("downloaded %q without a checksum: %v, output %q", url, err, output)
		}
	})
}

// actionYMLEnv returns the names of the variables that one step of action.yml sets.
func actionYMLEnv(t *testing.T, step string) []string {
	t.Helper()
	action := mustReadFile(t, filepath.Join("..", "..", "..", "..", "action.yml"))
	_, rest, _ := strings.Cut(action, "- name: "+step+"\n")
	_, rest, ok := strings.Cut(rest, "      env:\n")
	block, _, ran := strings.Cut(rest, "      run: |\n")
	if !ok || !ran {
		t.Fatalf("step %q sets no environment", step)
	}
	var names []string
	for _, m := range regexp.MustCompile(`(?m)^        ([A-Z][A-Z0-9_]*): `).FindAllStringSubmatch(block, -1) {
		names = append(names, m[1])
	}
	return names
}

// TestManviStartsInTheActionsEnvironment: Manvi refuses to run with a MANVI_
// variable that it does not know, even an empty one, and it inherits what the step
// sets. Released binaries pass such variables on, so the step must set none.
func TestManviStartsInTheActionsEnvironment(t *testing.T) {
	names := actionYMLEnv(t, "Run DevCouncil PR Gate")
	if !slices.Contains(names, "GATE_MANVI_BIN") || !slices.Contains(names, prGateProgressEnv) {
		t.Fatalf("names = %v", names)
	}
	for _, name := range names {
		if strings.HasPrefix(name, "MANVI_") {
			t.Errorf("action.yml sets %s for the gate", name)
		}
	}
	for title, extra := range map[string][]string{"this action.yml": nil, "an older action.yml": {"MANVI_BIN", "MANVI_ALLOW_EGRESS"}} {
		t.Run(title, func(t *testing.T) {
			run := newPRGateProgressRun(t, e2eCleanDCVerify)
			run.manvi("", false, cleanManviReply(run.head), 0)
			for _, name := range append(slices.Clone(names), extra...) {
				if _, set := os.LookupEnv(name); !set {
					t.Setenv(name, "")
				}
			}
			gh := newFakePRGateGitHub(t, run.head)
			if code := run.action(gh, "off", "manvi-review"); code != prgate.ExitPass {
				t.Fatalf("exit = %d, want %d", code, prgate.ExitPass)
			}
		})
	}
}

// TestActionYMLPassesManviToTheGate runs the step's script with a devcouncil that
// prints its arguments.
func TestActionYMLPassesManviToTheGate(t *testing.T) {
	testsupport.RequireShellFakes(t)
	bash, err := exec.LookPath("bash")
	if err != nil {
		t.Skip("bash required")
	}
	bin := t.TempDir()
	if err := os.WriteFile(filepath.Join(bin, "devcouncil"), []byte("#!/bin/sh\nprintf '%s\\n' \"$@\"\n"), 0o755); err != nil { // #nosec G306 -- test executable
		t.Fatal(err)
	}
	cmd := exec.Command(bash, "-c", actionYMLScript(t, "Run DevCouncil PR Gate"))
	cmd.Env = []string{"PATH=" + os.Getenv("PATH"), "GITHUB_WORKSPACE=/ws"}
	for _, name := range actionYMLEnv(t, "Run DevCouncil PR Gate") {
		cmd.Env = append(cmd.Env, name+"=")
	}
	cmd.Env = append(cmd.Env, "GATE_MODE=off", "BIN_DIR="+bin, "GATE_MANVI_BIN=/opt/manvi", "GATE_MANVI_ALLOW_EGRESS=yes please")
	out, err := cmd.CombinedOutput()
	if err != nil || !strings.Contains(string(out), "--manvi\n/opt/manvi\n--manvi-allow-egress\nyes please\n") {
		t.Fatalf("%v:\n%s", err, out)
	}
}

func TestActionYMLPassesProgressAndReviewTimeout(t *testing.T) {
	action := mustReadFile(t, filepath.Join("..", "..", "..", "..", "action.yml"))
	for _, want := range []string{
		"        " + prGateProgressEnv + ": ${{ inputs.progress }}\n",
		"        " + prGateReviewTimeoutEnv + ": ${{ inputs.review-timeout }}\n",
	} {
		if !strings.Contains(action, want) {
			t.Errorf("action.yml does not pass %q", want)
		}
	}
	for input, def := range map[string]string{"progress": "animated", "review-timeout": "15m"} {
		_, rest, ok := strings.Cut(action, "\n  "+input+":\n")
		if !ok {
			t.Errorf("action.yml has no input %q", input)
			continue
		}
		if _, rest, _ = strings.Cut(rest, "    default: "); !strings.HasPrefix(rest, `"`+def+`"`) {
			t.Errorf("input %q does not default to %q", input, def)
		}
	}
	// A flag would stop an older pinned binary from starting.
	script := actionYMLScript(t, "Run DevCouncil PR Gate")
	if strings.Contains(script, "--progress") || strings.Contains(script, "--review-timeout") {
		t.Error("action.yml passes the new inputs as flags")
	}
}
