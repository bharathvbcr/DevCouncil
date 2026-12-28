package durablelog

import (
	"context"
	"errors"
	"io/fs"
	"log/slog"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
)

// testClock is an injected clock the tests move by hand.
type testClock struct{ t atomic.Int64 }

func newClock(t time.Time) *testClock { c := &testClock{}; c.t.Store(t.UnixNano()); return c }
func (c *testClock) Now() time.Time   { return time.Unix(0, c.t.Load()).UTC() }
func (c *testClock) Add(d time.Duration) {
	c.t.Add(int64(d))
}

func opts(dir string, clk *testClock) Options {
	return Options{AppDir: "Test", Stem: "devcouncil", Product: "devcouncil", Mode: "mcp", Version: "9.9.9",
		Dir: dir, Clock: clk.Now, DirEnv: "T_DIR", DisableEnv: "T_OFF", LevelEnv: "T_LEVEL",
		Getenv: func(string) string { return "" }}
}

func closeLog(t *testing.T, l *Logger) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	l.Close(ctx)
}

func read(t *testing.T, path string) string {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return string(b)
}

func archives(t *testing.T, dir, stem string) []string {
	t.Helper()
	ents, _ := os.ReadDir(dir)
	var out []string
	for _, e := range ents {
		if m := archiveRE().FindStringSubmatch(e.Name()); m != nil && m[1] == stem {
			out = append(out, e.Name())
		}
	}
	return out
}

func TestMarkersAndLineFormat(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "logs")
	clk := newClock(time.Now())
	l, err := Open(opts(dir, clk))
	if err != nil {
		t.Fatal(err)
	}
	l.Slog().With("target", "serve").Warn("hello world", "k", "a b", "n", 3)
	l.SetOutcome("exit 1")
	closeLog(t, l)
	lines := strings.Split(strings.TrimSpace(read(t, filepath.Join(dir, "devcouncil.log"))), "\n")
	if len(lines) != 3 {
		t.Fatalf("lines = %q", lines)
	}
	if ok, _ := regexp.MatchString(`^--- devcouncil mcp start pid \d+ at \d{4}-\d\d-\d\dT[\d:.]+Z \(v9\.9\.9, \w+ \w+\) ---$`, lines[0]); !ok {
		t.Errorf("start marker %q", lines[0])
	}
	if ok, _ := regexp.MatchString(`^\d{4}-\d\d-\d\dT[\d:.]+Z WARN \[serve\] hello world k="a b" n=3$`, lines[1]); !ok {
		t.Errorf("record %q", lines[1])
	}
	if ok, _ := regexp.MatchString(`^--- devcouncil mcp end pid \d+ at \S+ \(outcome exit 1\) ---$`, lines[2]); !ok {
		t.Errorf("end marker %q", lines[2])
	}
	if enforcesPOSIXModes {
		info, _ := os.Stat(filepath.Join(dir, "devcouncil.log"))
		if info.Mode().Perm() != 0o600 {
			t.Errorf("file mode %v", info.Mode().Perm())
		}
		if d, _ := os.Stat(dir); d.Mode().Perm() != 0o700 {
			t.Errorf("dir mode %v", d.Mode().Perm())
		}
	}
}

func TestDefaultLevelIsInfoAndEnvSelectsDebug(t *testing.T) {
	for _, tc := range []struct {
		level string
		debug bool
	}{{"", false}, {"debug", true}} {
		dir := t.TempDir()
		o := opts(dir, newClock(time.Now()))
		o.Getenv = func(k string) string {
			if k == "T_LEVEL" {
				return tc.level
			}
			return ""
		}
		l, _ := Open(o)
		l.Slog().Debug("dbg-record")
		closeLog(t, l)
		if got := strings.Contains(read(t, filepath.Join(dir, "devcouncil.log")), "dbg-record"); got != tc.debug {
			t.Errorf("level %q: debug record present = %v", tc.level, got)
		}
	}
}

func TestRotatesWhenTheUTCDayChanges(t *testing.T) {
	dir := t.TempDir()
	clk := newClock(time.Now())
	l, _ := Open(opts(dir, clk))
	l.Slog().Info("day-one")
	// Wait until day-one is on disk before the clock moves, so the second
	// record meets a file whose mtime is not "today" on the injected clock.
	waitFor(t, func() bool { return strings.Contains(readQuiet(filepath.Join(dir, "devcouncil.log")), "day-one") })
	clk.Add(48 * time.Hour)
	l.Slog().Info("day-two")
	closeLog(t, l)
	arch := archives(t, dir, "devcouncil")
	if len(arch) != 1 {
		t.Fatalf("archives = %v", arch)
	}
	if got := read(t, filepath.Join(dir, arch[0])); !strings.Contains(got, "day-one") || strings.Contains(got, "day-two") {
		t.Errorf("archive = %q", got)
	}
	if live := read(t, filepath.Join(dir, "devcouncil.log")); !strings.Contains(live, "day-two") || strings.Contains(live, "day-one") {
		t.Errorf("live = %q", live)
	}
}

func TestRotatesAtOpenWhenMtimeIsNotToday(t *testing.T) {
	dir := t.TempDir()
	live := filepath.Join(dir, "devcouncil.log")
	if err := os.WriteFile(live, []byte("old line\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	yesterday := time.Now().Add(-30 * time.Hour)
	if err := os.Chtimes(live, yesterday, yesterday); err != nil {
		t.Fatal(err)
	}
	l, _ := Open(opts(dir, newClock(time.Now())))
	l.Slog().Info("fresh")
	closeLog(t, l)
	arch := archives(t, dir, "devcouncil")
	if len(arch) != 1 || !strings.Contains(arch[0], yesterday.UTC().Format("2006-01-02T150405Z")) {
		t.Fatalf("archives = %v", arch)
	}
	if strings.Contains(read(t, live), "old line") {
		t.Error("old content still in the live file")
	}
}

func TestRotatesAtSizeWithCollisionSuffix(t *testing.T) {
	dir := t.TempDir()
	o := opts(dir, newClock(time.Now()))
	o.MaxFileBytes = 400
	l, _ := Open(o)
	for i := 0; i < 40; i++ {
		l.Slog().Info("record", "i", i, "pad", strings.Repeat("x", 30))
	}
	closeLog(t, l)
	arch := archives(t, dir, "devcouncil")
	if len(arch) < 3 {
		t.Fatalf("archives = %v", arch)
	}
	var suffixed bool
	total := 0
	for _, a := range append(arch, "devcouncil.log") {
		b := read(t, filepath.Join(dir, a))
		if len(b) > 400+200 {
			t.Errorf("%s is %d bytes", a, len(b))
		}
		total += strings.Count(b, " INFO [mcp] record ")
		if regexp.MustCompile(`Z\.\d+\.log$`).MatchString(a) {
			suffixed = true
		}
	}
	if total != 40 {
		t.Errorf("records across files = %d, want 40", total)
	}
	if !suffixed {
		t.Errorf("same-second rotations should collide into .1/.2 names: %v", arch)
	}
	_, err := os.Stat(filepath.Join(dir, "devcouncil.log.lock"))
	switch {
	case lockSidecarPersists && err != nil:
		t.Errorf("lock sidecar: %v", err)
	case !lockSidecarPersists && !errors.Is(err, fs.ErrNotExist):
		t.Errorf("lock sidecar left behind after rotation (err %v)", err)
	}
}

func TestFullQueueDropsAndCountsWithoutBlocking(t *testing.T) {
	l := &Logger{enabled: true, mode: "mcp", ch: make(chan string, 2), level: slog.LevelInfo, opts: opts(t.TempDir(), newClock(time.Now()))}
	lg := l.Slog()
	done := make(chan struct{})
	go func() {
		for i := 0; i < 10; i++ {
			lg.Info("x")
		}
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("logging blocked on a full queue")
	}
	if l.Dropped() != 8 {
		t.Errorf("dropped = %d, want 8", l.Dropped())
	}
}

func TestDropSummaryIsWritten(t *testing.T) {
	dir := t.TempDir()
	o := opts(dir, newClock(time.Now()))
	o.QueueSize = 1
	l, _ := Open(o)
	for i := 0; i < 2000; i++ {
		l.Slog().Info("burst")
	}
	closeLog(t, l)
	if l.Dropped() == 0 {
		t.Skip("writer kept up with the burst; nothing to summarise")
	}
	if !strings.Contains(read(t, filepath.Join(dir, "devcouncil.log")), "dropped") {
		t.Error("drops were counted but not summarised")
	}
}

func TestRecordsAreRedacted(t *testing.T) {
	dir := t.TempDir()
	l, _ := Open(opts(dir, newClock(time.Now())))
	l.Slog().Error("call failed Authorization: Bearer abc123def456ghi789", "password", "hunter2hunter2", "url", "https://u:pw123456@host/x", "k", "sk-abcdefghijklmnopqrstuvwx")
	closeLog(t, l)
	got := read(t, filepath.Join(dir, "devcouncil.log"))
	for _, secret := range []string{"abc123def456ghi789", "hunter2hunter2", "pw123456", "sk-abcdefghijklmnopqrstuvwx"} {
		if strings.Contains(got, secret) {
			t.Errorf("secret %q reached the file:\n%s", secret, got)
		}
	}
	if !strings.Contains(got, "[REDACTED]") {
		t.Errorf("no redaction marker:\n%s", got)
	}
}

func TestRedactShapes(t *testing.T) {
	for in, secret := range map[string]string{
		"Authorization: Basic dXNlcjpwYXNzd29yZA==":                              "dXNlcjpwYXNzd29yZA",
		`{"api_key": "abcd1234efgh5678"}`:                                        "abcd1234efgh5678",
		"export GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123":                 "ghp_abcdefghijklmnopqrstuvwxyz0123",
		"jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghijk":       "eyJzdWIi",
		"-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----": "MIIabc",
		"AKIA" + "ABCDEFGHIJKLMNOP in env":                                       "AKIA" + "ABCDEFGHIJKLMNOP",
		"client_secret='a b c d'":                                                "a b c d",
	} {
		out := Redact(in)
		if strings.Contains(out, secret) {
			t.Errorf("Redact(%q) = %q still holds %q", in, out, secret)
		}
		if Redact(out) != out {
			t.Errorf("Redact is not idempotent on %q", out)
		}
	}
	if got := Redact("plain message, 12 files processed"); got != "plain message, 12 files processed" {
		t.Errorf("clean text changed: %q", got)
	}
}

// Redact stands alone so that other repositories can import this package
// without the verifier stack. This test keeps it from drifting behind the
// repository's fail-closed token scrubber.
func TestRedactCoversEveryFallbackScrubberShape(t *testing.T) {
	for _, s := range []string{
		"AKIA" + "ABCDEFGHIJKLMNOP", "github_pat_abcdefghijklmnopqrstuvwxyz", "ghp_abcdefghijklmnopqrstuvwxyz",
		"sk-ant-abcdefghijklmnopqrst", "sk-proj-abcdefghijklmnopqrst", "sk-or-v1-abcdefghijklmnopqrstuvwxyz", "sk-abcdefghijklmnopqrstuvwx",
		"sk_live_abcdefghijkl", "whsec_abcdefghijklmnopqrstu", "AIzaabcdefghijklmnopqrstuvwxyz0123456", "GOCSPX-abcdefghijklmnopqrstuv",
		"glpat-abcdefghijklmnopqrstuv", "xoxb-abcdefghijklmnopqrstuvw", "npm_abcdefghijklmnopqrstuvwxyz0123456", "hf_abcdefghijklmnopqrstuvwxyz",
		"-----BEGIN PRIVATE KEY-----",
	} {
		in := "value " + s
		if !redact.ContainsFallbackSecret(in) {
			t.Fatalf("test sample %q is not a fallback secret", s)
		}
		if redact.ContainsFallbackSecret(Redact(in)) {
			t.Errorf("Redact(%q) = %q still matches the fallback scrubber", in, Redact(in))
		}
	}
}

func TestRedactAndStderrWriterScrubAllFallbackFamilies(t *testing.T) {
	// Construct synthetic secrets dynamically so the test file carries no
	// literal credential tokens.
	googleOAuth := "ya29." + "a0AfH6SMC_" + strings.Repeat("AbCd1234", 4)
	sendgridKey := "SG." + "aB12cD34eF56gH78iJ90kL" + "." + "mN12oP34qR56sT78uV90wX12yZ34aB56cD78eF90gH1"
	pypiTok := "pypi-" + "AgEIcHlwaS5vcmc" + strings.Repeat("CjAxMjM0NTY3ODk", 5)
	doTok := "dop_v1_" + strings.Repeat("0123456789abcdef", 4)
	linearTok := "lin_api_" + strings.Repeat("AbCdEf0123456789", 2) + "abcdefgh"
	groqKey := "gsk_" + strings.Repeat("AbCdEf0123456789", 3) + "abcd"
	vaultTok := "hvs." + "CAESIJ" + strings.Repeat("AbCdEf0123456789", 2)
	azureKey := strings.Repeat("AbCdEf0123456789+/aB", 4) + "abcdef=="
	cookieSecret := "s3cr3tCookieVal99"
	jwtAlgNone := "ey" + "JhbGciOiJub25lIn0." + "ey" + "JzdWIiOiIxMjM0NTY3ODkwIn0."

	cases := []struct {
		name   string
		line   string
		secret string
	}{
		{"cookie_header", "Cookie: session_id=" + cookieSecret + "; csrftoken=csrf98765", cookieSecret},
		{"jwt_alg_none", "auth failed for " + jwtAlgNone + " on mcp", "eyJhbGciOiJub25lIn0"},
		{"azure_account_key", "DefaultEndpointsProtocol=https;AccountName=demo;AccountKey=" + azureKey + ";EndpointSuffix=core.windows.net", azureKey},
		{"google_oauth_ya29", "oauth failure " + googleOAuth, googleOAuth},
		{"sendgrid_sg", "mail error " + sendgridKey, sendgridKey},
		{"pypi_token", "publish error " + pypiTok, pypiTok},
		{"digitalocean_dop_v1", "cloud error " + doTok, doTok},
		{"linear_lin_api", "issue sync error " + linearTok, linearTok},
		{"groq_gsk", "inference error " + groqKey, groqKey},
		{"vault_hvs", "vault error " + vaultTok, vaultTok},
	}

	dir := t.TempDir()
	l, err := Open(opts(dir, newClock(time.Now())))
	if err != nil {
		t.Fatal(err)
	}
	stderrW := l.StderrWriter("mcp")

	for _, tc := range cases {
		t.Run("Redact/"+tc.name, func(t *testing.T) {
			out := Redact(tc.line)
			if strings.Contains(out, tc.secret) {
				t.Errorf("Redact(%q) = %q still contains secret %q", tc.line, out, tc.secret)
			}
			if redact.ContainsFallbackSecret(out) {
				t.Errorf("Redact(%q) = %q still matches fallback scrubber", tc.line, out)
			}
			if again := Redact(out); again != out {
				t.Errorf("Redact is not idempotent on %q: got %q", out, again)
			}
		})
		if _, err := stderrW.Write([]byte(tc.line + "\n")); err != nil {
			t.Fatalf("StderrWriter.Write(%s): %v", tc.name, err)
		}
	}

	closeLog(t, l)
	persisted := read(t, filepath.Join(dir, "devcouncil.log"))
	for _, tc := range cases {
		if strings.Contains(persisted, tc.secret) {
			t.Errorf("persisted devcouncil.log leaked %s secret %q:\n%s", tc.name, tc.secret, persisted)
		}
	}
	if redact.ContainsFallbackSecret(persisted) {
		t.Errorf("persisted devcouncil.log still matches fallback scrubber:\n%s", persisted)
	}
}

func TestRedactFailsClosedOnScrubError(t *testing.T) {
	orig := scrubSecrets
	scrubSecrets = func(string) (string, error) {
		return "", errors.New("fallback redaction did not converge: secret pattern still present")
	}
	t.Cleanup(func() { scrubSecrets = orig })

	got := Redact("sensitive_secret=hunter2")
	if got != redacted {
		t.Fatalf("Redact on scrub error = %q, want %q", got, redacted)
	}
}

func TestSymlinkedLiveFileIsRefused(t *testing.T) {
	dir := t.TempDir()
	target := filepath.Join(t.TempDir(), "victim")
	if err := os.WriteFile(target, []byte("keep\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(target, filepath.Join(dir, "devcouncil.log")); err != nil {
		t.Skip("symlinks unavailable:", err)
	}
	var reported atomic.Value
	o := opts(dir, newClock(time.Now()))
	o.OnError = func(err error) { reported.Store(err) }
	l, _ := Open(o)
	l.Slog().Info("must not land in the target")
	closeLog(t, l)
	if got := read(t, target); got != "keep\n" {
		t.Errorf("symlink target was written: %q", got)
	}
	if reported.Load() == nil {
		t.Error("refusal was not reported")
	}
	if l.Dropped() == 0 {
		t.Error("refused records were not counted as dropped")
	}
}

func TestLazyLoggerLeavesNoTraceWithoutRecords(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "logs")
	o := opts(dir, newClock(time.Now()))
	o.Lazy = true
	l, _ := Open(o)
	closeLog(t, l)
	if _, err := os.Stat(dir); err == nil {
		t.Error("a lazy logger with no records created the directory")
	}
	l, _ = Open(o)
	l.Slog().Warn("something")
	closeLog(t, l)
	if !strings.HasPrefix(read(t, filepath.Join(dir, "devcouncil.log")), "--- devcouncil mcp start") {
		t.Error("start marker must precede the first record")
	}
}

func TestDisabledAndRelativeDirAndTestDefault(t *testing.T) {
	o := opts("", newClock(time.Now()))
	o.Getenv = func(k string) string {
		if k == "T_OFF" {
			return "0"
		}
		return ""
	}
	if l, err := Open(o); err != nil || l.Enabled() {
		t.Errorf("disable env: enabled=%v err=%v", l.Enabled(), err)
	}
	o.Getenv = func(k string) string {
		if k == "T_DIR" {
			return "relative/dir"
		}
		return ""
	}
	if l, err := Open(o); err == nil || l.Enabled() {
		t.Errorf("relative dir: enabled=%v err=%v", l.Enabled(), err)
	}
	// Under `go test`, with no explicit directory, the real user directory is
	// never used.
	o.Getenv = func(string) string { return "" }
	if l, err := Open(o); err != nil || l.Enabled() {
		t.Errorf("test default: enabled=%v err=%v", l.Enabled(), err)
	}
	// A disabled logger is safe to use.
	l, _ := Open(o)
	l.Slog().Info("discarded")
	l.SetOutcome("x")
	closeLog(t, l)
}

func TestDefaultDirPerOS(t *testing.T) {
	// defaultDir joins and tests absoluteness with the host's filepath, which
	// is right because production passes runtime.GOOS. So every expectation is
	// built with the host's filepath too, and the XDG value is an absolute path
	// on whatever host runs this ("/xdg" is not absolute on Windows).
	h := filepath.FromSlash("/home/u")
	xdg := filepath.Join(t.TempDir(), "xdg")
	home := func() (string, error) { return h, nil }
	env := func(m map[string]string) func(string) string { return func(k string) string { return m[k] } }
	for _, tc := range []struct {
		goos string
		env  map[string]string
		want string
	}{
		{"darwin", nil, filepath.Join(h, "Library", "Logs", "DevCouncil")},
		{"windows", map[string]string{"LOCALAPPDATA": `C:\L`}, filepath.Join(`C:\L`, "DevCouncil", "logs")},
		{"linux", map[string]string{"XDG_STATE_HOME": xdg}, filepath.Join(xdg, "devcouncil", "logs")},
		{"linux", nil, filepath.Join(h, ".local", "state", "devcouncil", "logs")},
		{"linux", map[string]string{"XDG_STATE_HOME": "rel"}, filepath.Join(h, ".local", "state", "devcouncil", "logs")},
	} {
		if got := defaultDir(tc.goos, env(tc.env), home, "DevCouncil"); got != tc.want {
			t.Errorf("%s %v = %q, want %q", tc.goos, tc.env, got, tc.want)
		}
	}
}

func TestStderrWriterSplitsLines(t *testing.T) {
	dir := t.TempDir()
	l, _ := Open(opts(dir, newClock(time.Now())))
	w := l.StderrWriter("stderr")
	_, _ = w.Write([]byte("first line\nsecond "))
	_, _ = w.Write([]byte("line\n\n"))
	closeLog(t, l)
	got := read(t, filepath.Join(dir, "devcouncil.log"))
	if !strings.Contains(got, "WARN [stderr] first line\n") || !strings.Contains(got, "WARN [stderr] second line\n") {
		t.Errorf("log = %q", got)
	}
}

func TestListAndTail(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string, age time.Duration) {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
		m := time.Now().Add(-age)
		_ = os.Chtimes(p, m, m)
	}
	write("devcouncil.2026-01-01T000000Z.log", "a1\na2\n", 72*time.Hour)
	write("devcouncil.2026-01-02T000000Z.log", "b1\nb2\n", 48*time.Hour)
	write("devcouncil.log", "c1\nc2\n", time.Hour)
	write("devmap.log", "other\n", 30*time.Minute)
	write("devcouncil.log.lock", "", 0)
	files, err := List(dir)
	if err != nil {
		t.Fatal(err)
	}
	var names []string
	for _, f := range files {
		names = append(names, f.Name)
	}
	want := []string{"devmap.log", "devcouncil.log", "devcouncil.2026-01-02T000000Z.log", "devcouncil.2026-01-01T000000Z.log"}
	if strings.Join(names, ",") != strings.Join(want, ",") {
		t.Errorf("List = %v, want %v", names, want)
	}
	got, _ := Tail(dir, "devcouncil", 3)
	if strings.Join(got, ",") != "b2,c1,c2" {
		t.Errorf("Tail = %v", got)
	}
	if got, _ := Tail(dir, "devcouncil", 100); strings.Join(got, ",") != "b1,b2,c1,c2" {
		t.Errorf("Tail all = %v (only the newest archive and the live file)", got)
	}
	if got, err := Tail(filepath.Join(dir, "none"), "devcouncil", 5); err != nil || len(got) != 0 {
		t.Errorf("missing dir: %v %v", got, err)
	}
}

func readQuiet(p string) string { b, _ := os.ReadFile(p); return string(b) }

func waitFor(t *testing.T, cond func() bool) {
	t.Helper()
	for i := 0; i < 200; i++ {
		if cond() {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("condition not reached")
}
