package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// fixture is the Go accuracy fixture, whose expected edges were written before
// DevMap ran.
const fixture = "../../../../rust/testdata/accuracy/go"

// golden is the fixture's labels as committed; the Rust self-test
// (real_corpus_accuracy.rs) scores DevMap against the same file.
const golden = "../../../../rust/testdata/accuracy/go.labels.json"

// TestFixtureLabelsMatchTheCommittedFile keeps go.labels.json equal to what
// the labeller writes. GOLABEL_UPDATE=1 rewrites it.
func TestFixtureLabelsMatchTheCommittedFile(t *testing.T) {
	labels, err := Label(fixture)
	if err != nil {
		t.Fatal(err)
	}
	got, err := labels.Encode()
	if err != nil {
		t.Fatal(err)
	}
	if os.Getenv("GOLABEL_UPDATE") != "" {
		if err := os.WriteFile(golden, got, 0o644); err != nil {
			t.Fatal(err)
		}
		return
	}
	want, err := os.ReadFile(golden)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(got, want) {
		t.Fatalf("%s is not the labeller's output; regenerate with GOLABEL_UPDATE=1 go test ./... (and re-run the Rust self-test)", golden)
	}
}

// TestFixtureRowsCarryTheAuditVerdicts pins the shapes the audit scored,
// written from the fixture source rather than from the labeller's output.
func TestFixtureRowsCarryTheAuditVerdicts(t *testing.T) {
	labels, err := Label(fixture)
	if err != nil {
		t.Fatal(err)
	}
	type row struct{ construct, caller, truth string }
	want := []row{
		{"var x pkg.T", "app/svc/svc.go::Caller03", "app/store/store.go::Store.PtrGet03"},
		{"multi-value binding", "app/svc/probes.go::multiReturnCaller", "app/store/store.go::Store.ElemGet24"},
		{"method-result binding", "app/svc/probes2.go::methodReturnCaller", "app/store/store.go::Store.ElemGet24"},
		{"chain", "app/svc/svc.go::Caller26", "app/store/store.go::Store.Ctor25"},
		{"range var", "app/svc/svc.go::Caller16", "app/store/store.go::Store.RangeGet16"},
		{"type switch", "app/svc/svc.go::Caller17", "app/store/store.go::Circle.Area17"},
		{"element", "app/svc/svc.go::Service.Caller24", "app/store/store.go::Store.ElemGet24"},
		{"generic type", "app/svc/svc.go::Caller10", "app/store/generic.go::Box.Get10"},
		{"package-qualified", "app/svc/svc.go::Caller10", "app/store/generic.go::NewBox10"},
		{"promoted", "app/svc/svc.go::Caller08", "app/store/store.go::Base.Promoted08"},
		{"promoted", "app/svc/svc.go::Service.Caller09",
			"app/store/store.go::Logger.Log09|app/internal/secret/widen.go::FileSink.Log09|app/main.go::nopLogger.Log09"},
		{"interface dispatch", "app/svc/svc.go::Caller07",
			"app/store/store.go::Reader.Read07|app/store/store.go::FileReader.Read07|app/store/store.go::MemReader.Read07"},
		{"interface dispatch", "app/svc/svc.go::Service.Caller15", "app/svc/svc.go::Repo.Find15|app/svc/svc.go::SQLRepo.Find15"},
		{"bare same-package", "app/svc/probes2.go::Holder.Rebuild", "app/svc/probes2.go::Rebuild"},
		{"var x pkg.T", "app/svc/svc.go::Caller20", "libmod/lib.go::LibType20.LibMethod20"},
	}
	have := map[row]bool{}
	for _, r := range labels.Recall {
		if r.Language != "go" {
			t.Fatalf("row in language %q: %+v", r.Language, r)
		}
		have[row{r.Construct, r.Caller, r.Truth}] = true
	}
	for _, w := range want {
		if !have[w] {
			t.Errorf("missing recall row %+v", w)
		}
	}
	// No call reaches a function outside the corpus or a builtin: Q4's
	// `delete(...)` is the builtin, Q5's `Reset` is bytes.Buffer's.
	for _, r := range labels.Recall {
		if r.Caller == "app/svc/probes2.go::cache.delete" || r.Name == "Reset" {
			t.Errorf("row for a builtin or an external method: %+v", r)
		}
	}
	// A bare call inside a same-named method binds the package function,
	// never the method itself (Q3).
	for _, u := range labels.Oracle[0].Uses {
		if u.Caller == u.Callee {
			t.Errorf("self-use %+v", u)
		}
	}
}

// TestALoadErrorRefusesToLabel: a corpus that does not type-check is not
// labelled, so a partial label set cannot read as the whole corpus.
func TestALoadErrorRefusesToLabel(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string) {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("go.mod", "module example.com/broken\n\ngo 1.26\n")
	write("a.go", "package broken\n\nfunc F() int { return undefined() }\n")
	_, err := Label(dir)
	if err == nil || !strings.Contains(err.Error(), "package error") {
		t.Fatalf("want a package-error refusal, got %v", err)
	}
}

// TestNoModuleIsAnError: a root with no go.mod labels nothing, and says so.
func TestNoModuleIsAnError(t *testing.T) {
	if _, err := Label(t.TempDir()); err == nil || !strings.Contains(err.Error(), "no go.mod") {
		t.Fatalf("want a no-go.mod error, got %v", err)
	}
}

// TestDeadRowsAreMergedVerbatim: -dead rows reach the output unchanged.
func TestDeadRowsAreMergedVerbatim(t *testing.T) {
	dead := filepath.Join(t.TempDir(), "dead.json")
	if err := os.WriteFile(dead, []byte(`[{"language":"go","id":"app/svc/probes.go::deadPriv","truly_dead":true}]`), 0o644); err != nil {
		t.Fatal(err)
	}
	var out, errOut bytes.Buffer
	if code := run([]string{"-root", fixture, "-dead", dead}, &out, &errOut); code != 0 {
		t.Fatalf("exit %d: %s", code, errOut.String())
	}
	var labels Labels
	if err := json.Unmarshal(out.Bytes(), &labels); err != nil {
		t.Fatal(err)
	}
	if len(labels.Dead) != 1 || labels.Dead[0] != (DeadLabel{"go", "app/svc/probes.go::deadPriv", true}) {
		t.Fatalf("dead rows: %+v", labels.Dead)
	}
	if code := run(nil, &out, &errOut); code != 2 {
		t.Fatalf("no -root: exit %d, want 2", code)
	}
}

// TestHeritageFactsAreGoTypesFacts pins the embeds and implements facts the
// oracle states for the fixture, written from the source: Store embeds Base,
// Service embeds the Logger interface (sync.Mutex is outside the corpus, so
// no fact names it), and FileReader, SQLRepo and nopLogger implement Reader,
// Repo and Logger. A generic type is not a heritage type: go/types is not
// asked whether it implements anything, so its edges stay unjudged.
func TestHeritageFactsAreGoTypesFacts(t *testing.T) {
	labels, err := Label(fixture)
	if err != nil {
		t.Fatal(err)
	}
	o := labels.Oracle[0]
	if strings.Join(o.Judges, ",") != "calls,heritage,routes" {
		t.Fatalf("judges: %v", o.Judges)
	}
	have := map[Heritage]bool{}
	for _, h := range o.Heritage {
		have[h] = true
		if strings.Contains(h.Base, "Mutex") {
			t.Errorf("fact about a type outside the corpus: %+v", h)
		}
	}
	for _, want := range []Heritage{
		{"app/store/store.go::Store", "app/store/store.go::Base", "embeds"},
		{"app/svc/svc.go::Service", "app/store/store.go::Logger", "embeds"},
		{"app/store/store.go::FileReader", "app/store/store.go::Reader", "implements"},
		{"app/store/store.go::MemReader", "app/store/store.go::Reader", "implements"},
		{"app/svc/svc.go::SQLRepo", "app/svc/svc.go::Repo", "implements"},
		{"app/main.go::nopLogger", "app/store/store.go::Logger", "implements"},
	} {
		if !have[want] {
			t.Errorf("missing heritage fact %+v", want)
		}
	}
	if have[Heritage{"app/store/store.go::Store", "app/store/store.go::Reader", "implements"}] {
		t.Errorf("Store has no Read07, so it does not implement Reader")
	}
	types := map[string]bool{}
	for _, id := range o.HeritageTypes {
		types[id] = true
	}
	for _, id := range []string{"app/store/store.go::Store", "app/store/store.go::Reader", "app/svc/svc.go::Service"} {
		if !types[id] {
			t.Errorf("%s is not a heritage type", id)
		}
	}
	if types["app/store/generic.go::Box"] {
		t.Errorf("a generic type is listed as fully answered")
	}
	for _, h := range o.Heritage {
		if !types[h.Type] || !types[h.Base] {
			t.Errorf("fact outside heritage_types: %+v", h)
		}
		// A package and its test variant hold two copies of one type; they
		// are one type, and a type is never its own supertype.
		if h.Type == h.Base {
			t.Errorf("self fact: %+v", h)
		}
	}
}

// TestEmbeddingAGenericTypeStatesNoFact: a generic type is not a heritage type,
// so embedding one (`Base[int]`) must not state a fact naming it. The runner
// refuses a labels file whose heritage names a type outside heritage_types,
// so one such fact would void the whole corpus's labels.
func TestEmbeddingAGenericTypeStatesNoFact(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string) {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("go.mod", "module example.com/gen\n\ngo 1.26\n")
	write("a.go", "package gen\n\ntype Base[T any] struct{ v T }\n\ntype Plain struct{}\n\ntype S struct {\n\tBase[int]\n\tPlain\n}\n")
	labels, err := Label(dir)
	if err != nil {
		t.Fatal(err)
	}
	o := labels.Oracle[0]
	types := map[string]bool{}
	for _, id := range o.HeritageTypes {
		types[id] = true
	}
	if types["a.go::Base"] {
		t.Fatalf("a generic type is listed as fully answered: %v", o.HeritageTypes)
	}
	found := false
	for _, h := range o.Heritage {
		if !types[h.Type] || !types[h.Base] {
			t.Errorf("fact outside heritage_types: %+v", h)
		}
		if h == (Heritage{"a.go::S", "a.go::Plain", "embeds"}) {
			found = true
		}
	}
	if !found {
		t.Errorf("S embeds Plain is missing: %+v", o.Heritage)
	}
}

// TestAnInterfaceImplementsTheInterfacesItsMethodSetCovers: DevMap reports an
// interface embedding another as Implements, and go/types agrees that B
// implements A when B's method set covers A's. The fact is stated for
// interfaces as for concrete types; an interface is never listed among the
// implementations an interface-dispatch recall row accepts.
func TestAnInterfaceImplementsTheInterfacesItsMethodSetCovers(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string) {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("go.mod", "module example.com/ifaces\n\ngo 1.26\n")
	write("a.go", "package ifaces\n\ntype A interface{ M() }\n\ntype B interface {\n\tA\n\tN()\n}\n\ntype C struct{}\n\nfunc (C) M() {}\n\nfunc Use(a A) { a.M() }\n")
	labels, err := Label(dir)
	if err != nil {
		t.Fatal(err)
	}
	have := map[Heritage]bool{}
	for _, h := range labels.Oracle[0].Heritage {
		have[h] = true
	}
	for _, want := range []Heritage{
		{"a.go::B", "a.go::A", "embeds"},
		{"a.go::B", "a.go::A", "implements"},
		{"a.go::C", "a.go::A", "implements"},
	} {
		if !have[want] {
			t.Errorf("missing %+v in %+v", want, labels.Oracle[0].Heritage)
		}
	}
	if have[Heritage{"a.go::A", "a.go::B", "implements"}] {
		t.Errorf("A lacks N, so it does not implement B")
	}
	for _, r := range labels.Recall {
		if r.Name == "M" && strings.Contains(r.Truth, "a.go::B") {
			t.Errorf("an interface is listed as an implementation: %+v", r)
		}
	}
}

// TestAnAliasIsAHeritageTypeWithItsTargetsFacts: DevMap binds an embedding
// written through an alias (`llmpb.LLMService_GenerateStreamClient`, an alias
// of grpc's generic `ServerStreamingClient[GenerateChunk]`) to the alias's own
// declaration. The alias is then a heritage type: what embeds it, and what
// satisfies the interface it names, are stated in full and named by the
// alias's id, so the edge is judged instead of dropped as unanswerable.
func TestAnAliasIsAHeritageTypeWithItsTargetsFacts(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string) {
		if err := os.MkdirAll(filepath.Dir(filepath.Join(dir, name)), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("go.mod", "module example.com/al\n\ngo 1.26\n")
	write("stream/stream.go", "package stream\n\ntype Stream[T any] interface{ Recv() (T, error) }\n")
	write("pb/pb.go", "package pb\n\nimport (\n\t\"io\"\n\n\t\"example.com/al/stream\"\n)\n\n"+
		"type Client = stream.Stream[int]\n\ntype Plain struct{}\n\ntype PlainAlias = Plain\n\n"+
		"type R = io.Reader\n\ntype Generic[T any] = stream.Stream[T]\n")
	write("use/use.go", "package use\n\nimport \"example.com/al/pb\"\n\n"+
		"type meter struct {\n\tpb.Client\n\tn int\n}\n\n"+
		"type fake struct{}\n\nfunc (fake) Recv() (int, error) { return 0, nil }\n\n"+
		"type holder struct{ pb.PlainAlias }\n\n"+
		"type reader struct{ pb.R }\n\n"+
		"type wide interface {\n\tpb.Client\n\tClose()\n}\n")
	labels, err := Label(dir)
	if err != nil {
		t.Fatal(err)
	}
	o := labels.Oracle[0]
	types := map[string]bool{}
	for _, id := range o.HeritageTypes {
		types[id] = true
	}
	for _, id := range []string{"pb/pb.go::Client", "pb/pb.go::PlainAlias", "pb/pb.go::R"} {
		if !types[id] {
			t.Errorf("alias %s is not a heritage type: %v", id, o.HeritageTypes)
		}
	}
	if types["pb/pb.go::Generic"] {
		t.Errorf("a generic alias is listed as fully answered")
	}
	have := map[Heritage]bool{}
	for _, h := range o.Heritage {
		have[h] = true
		if !types[h.Type] || !types[h.Base] {
			t.Errorf("fact outside heritage_types: %+v", h)
		}
		if h.Type == h.Base {
			t.Errorf("self fact: %+v", h)
		}
	}
	for _, want := range []Heritage{
		{"use/use.go::meter", "pb/pb.go::Client", "embeds"},
		{"use/use.go::meter", "pb/pb.go::Client", "implements"},
		{"use/use.go::fake", "pb/pb.go::Client", "implements"},
		{"use/use.go::wide", "pb/pb.go::Client", "embeds"},
		{"use/use.go::wide", "pb/pb.go::Client", "implements"},
		{"use/use.go::holder", "pb/pb.go::PlainAlias", "embeds"},
		{"use/use.go::holder", "pb/pb.go::Plain", "embeds"},
		{"use/use.go::reader", "pb/pb.go::R", "embeds"},
		{"use/use.go::reader", "pb/pb.go::R", "implements"},
	} {
		if !have[want] {
			t.Errorf("missing %+v in %+v", want, o.Heritage)
		}
	}
	if have[Heritage{"use/use.go::holder", "pb/pb.go::Client", "implements"}] {
		t.Errorf("holder has no Recv, so it does not implement Client")
	}
}

// TestAFunctionLiteralHandlerIsARouteUseOfItsHost: DevMap names the function a
// handler literal is written in as the route's handler. golabel states that as
// a routes-only use of the function by itself, and never as a calls use: the
// calls family still has no self-use. A literal passed to anything but an
// HTTP handler parameter (sort.Slice's less) hosts no route, and neither does
// a package-level registration, which has no function.
func TestAFunctionLiteralHandlerIsARouteUseOfItsHost(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string) {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("go.mod", "module example.com/rt\n\ngo 1.26\n")
	write("a.go", `package rt

import (
	"net/http"
	"sort"
)

type HandlerFunc func(string)

func register(p string, h HandlerFunc) {}

func Routes(mux *http.ServeMux) {
	mux.HandleFunc("/x", func(w http.ResponseWriter, r *http.Request) { helper() })
}

func Custom() {
	register("/y", func(s string) {})
}

func Sorts(xs []int) {
	sort.Slice(xs, func(i, j int) bool { return xs[i] < xs[j] })
}

var _ = func() int { http.HandleFunc("/z", func(w http.ResponseWriter, r *http.Request) {}); return 0 }()

func helper() {}
`)
	labels, err := Label(dir)
	if err != nil {
		t.Fatal(err)
	}
	o := labels.Oracle[0]
	got := map[RouteUse]bool{}
	for _, u := range o.RouteUses {
		got[u] = true
	}
	want := []RouteUse{{"a.go::Routes", "a.go::Routes"}, {"a.go::Custom", "a.go::Custom"}}
	for _, w := range want {
		if !got[w] {
			t.Errorf("missing route use %+v in %+v", w, o.RouteUses)
		}
	}
	if len(o.RouteUses) != len(want) {
		t.Errorf("route uses %+v, want exactly %+v", o.RouteUses, want)
	}
	for _, u := range o.Uses {
		if u.Caller == u.Callee {
			t.Errorf("a calls use of a function by itself: %+v", u)
		}
	}
}

// TestEveryRecallRowCarriesTheByteRangeOfItsSite checks each row's site
// against the fixture source: `<rel>:<start>-<end>`, 0-based bytes, end
// exclusive. A call row's range is the whole call expression (it ends at its
// closing parenthesis and contains the name); a value row's range is the
// value expression, ending at the name. No two rows share a site, so a merge
// can key recall on it. The cgo file is included: its call after a `C.` call
// is checked against the original source, not cgo's rewrite.
func TestEveryRecallRowCarriesTheByteRangeOfItsSite(t *testing.T) {
	labels, err := Label(fixture)
	if err != nil {
		t.Fatal(err)
	}
	values := map[string]bool{"func value": true, "method value": true, "method expression": true}
	seen := map[string]RecallLabel{}
	sawCgo := false
	for _, r := range labels.Recall {
		colon := strings.LastIndex(r.Site, ":")
		if colon < 0 {
			t.Errorf("row without a site: %+v", r)
			continue
		}
		var start, end int
		if _, err := fmt.Sscanf(r.Site[colon+1:], "%d-%d", &start, &end); err != nil {
			t.Errorf("site %q is not <rel>:<start>-<end>: %v", r.Site, err)
			continue
		}
		rel := r.Site[:colon]
		if !strings.HasPrefix(r.Caller, rel+"::") && r.Caller != rel {
			t.Errorf("site %q is not in the caller's file: %+v", r.Site, r)
		}
		src, err := os.ReadFile(filepath.Join(fixture, filepath.FromSlash(rel)))
		if err != nil {
			t.Fatal(err)
		}
		if start < 0 || end > len(src) || start >= end {
			t.Errorf("site %q is outside %s (%d bytes)", r.Site, rel, len(src))
			continue
		}
		text := string(src[start:end])
		// A method expression is a value or is called on the spot
		// (`(*T).M(x)`); the call's range is the whole call.
		called := r.Construct == "method expression" && strings.HasSuffix(text, ")")
		wantForm := "call"
		if values[r.Construct] && !called {
			wantForm = "value"
		}
		if r.Form != wantForm {
			t.Errorf("site %q reads %q: form %q, want %q", r.Site, text, r.Form, wantForm)
		}
		if values[r.Construct] && !called {
			// A method expression may be written with its receiver in
			// parentheses, but the range always ends at the name.
			if !strings.HasSuffix(text, r.Name) {
				t.Errorf("value site %q reads %q, which does not end at %s", r.Site, text, r.Name)
			}
		} else if !strings.HasSuffix(text, ")") || !strings.Contains(text, r.Name+"(") && !strings.Contains(text, r.Name+"[") {
			t.Errorf("call site %q reads %q, not a call of %s", r.Site, text, r.Name)
		}
		if prev, dup := seen[r.Site]; dup {
			t.Errorf("two rows at site %q: %+v and %+v", r.Site, prev, r)
		}
		seen[r.Site] = r
		if rel == "app/cgox/cgox.go" && r.Name == "goSide22" {
			sawCgo = true
		}
	}
	if !sawCgo {
		t.Error("no row for the cgo file's goSide22 call; the cgo check above proved nothing")
	}
}
