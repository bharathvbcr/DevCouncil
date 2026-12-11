package dc

import (
	"encoding/json"
	"slices"
	"strings"
	"testing"
)

// The default that would have silently inverted.
//
// DevCouncil's Python models used to declare `required: bool = True` and omit
// defaults on the wire. Phase 7 deleted that producer; this package is now the
// sole owner of the shape, and the default below is still load-bearing for any
// artifact that leaves the key off. Go zeroes an absent bool to false, so
// decoding with the plain struct tag turns every criterion without the key into
// an optional one. Nothing downstream would report it: the criterion is still
// listed, still looks checked, and has simply stopped being something the work
// must satisfy.
func TestAnAbsentRequiredFlagMeansRequired(t *testing.T) {
	var ac AcceptanceCriterion
	if err := json.Unmarshal([]byte(
		`{"id":"AC-1","description":"adds","verification_method":"unit_test"}`), &ac); err != nil {
		t.Fatalf("decoding: %v", err)
	}
	if !ac.Required {
		t.Error("a criterion with no `required` key decoded as optional; DevCouncil's default is true")
	}
}

// An explicit false is still false -- the default must not overwrite a stated
// intention.
func TestAnExplicitFalseRequiredSurvives(t *testing.T) {
	var ac AcceptanceCriterion
	if err := json.Unmarshal([]byte(
		`{"id":"AC-1","description":"nice to have","verification_method":"manual","required":false}`), &ac); err != nil {
		t.Fatalf("decoding: %v", err)
	}
	if ac.Required {
		t.Error("an explicit required:false was overwritten by the default")
	}
}

// A verification method no gate implements must not decode.
//
// The alternative is a criterion that sits in the plan looking checkable while
// no gate will ever claim it -- an acceptance criterion that can never fail,
// which is worse than one that is missing.
func TestAnUnknownVerificationMethodIsRefused(t *testing.T) {
	var ac AcceptanceCriterion
	err := json.Unmarshal([]byte(
		`{"id":"AC-1","description":"x","verification_method":"vibes"}`), &ac)
	if err == nil {
		t.Fatal("an unknown verification_method decoded successfully")
	}
	if !strings.Contains(err.Error(), "AC-1") {
		t.Errorf("the error must name the criterion so it is actionable: %v", err)
	}
}

// llm_review was refused here while nothing discharged it. It decodes again
// because a ReviewRecord now does; that it is dispatched to the review
// executor, never to the command one, is held by
// verify.TestLLMReviewIsDischargedOnlyByAReviewOfThisContent.
func TestLLMReviewDecodesNowThatAReviewRecordDischargesIt(t *testing.T) {
	var ac AcceptanceCriterion
	if err := json.Unmarshal([]byte(
		`{"id":"AC-7","description":"reads well","verification_method":"llm_review"}`), &ac); err != nil {
		t.Fatalf("llm_review did not decode: %v", err)
	}
	if ac.Method != VerifyLLMReview || !ac.Required {
		t.Errorf("decoded as %+v", ac)
	}
	if !slices.Contains(VerificationMethods(), VerifyLLMReview) {
		t.Error("VerificationMethods does not list llm_review")
	}
	// A near miss is still refused: only the exact member is a method.
	for _, near := range []string{"LLM_REVIEW", "llm-review", "llm_review "} {
		err := json.Unmarshal([]byte(
			`{"id":"AC-8","description":"x","verification_method":"`+near+`"}`), &ac)
		if err == nil || !strings.Contains(err.Error(), "AC-8") {
			t.Errorf("%q: err = %v, want a refusal naming AC-8", near, err)
		}
	}
}

// Every listed method decodes, so the list and the validator cannot drift.
func TestEveryListedVerificationMethodDecodes(t *testing.T) {
	if len(VerificationMethods()) == 0 {
		t.Fatal("no verification methods listed")
	}
	for _, m := range VerificationMethods() {
		var ac AcceptanceCriterion
		raw := `{"id":"AC-1","description":"x","verification_method":"` + string(m) + `"}`
		if err := json.Unmarshal([]byte(raw), &ac); err != nil {
			t.Errorf("listed method %q does not decode: %v", m, err)
		}
	}
}

// DevCouncil defaults a missing source to "planner" rather than rejecting the
// requirement, because these round trip through LLM rewrites that drop
// provenance. Both planes must make the same call or one will refuse to load a
// document the other wrote.
func TestAMissingSourceDefaultsToPlanner(t *testing.T) {
	var r Requirement
	if err := json.Unmarshal([]byte(
		`{"id":"REQ-1","title":"t","description":"d","priority":"high"}`), &r); err != nil {
		t.Fatalf("decoding: %v", err)
	}
	if r.Source != SourcePlanner {
		t.Errorf("source = %q, want %q", r.Source, SourcePlanner)
	}
}

func TestAnUnknownPriorityIsRefused(t *testing.T) {
	var r Requirement
	err := json.Unmarshal([]byte(
		`{"id":"REQ-1","title":"t","description":"d","priority":"urgent"}`), &r)
	if err == nil {
		t.Fatal("an unknown priority decoded successfully")
	}
	if !strings.Contains(err.Error(), "REQ-1") {
		t.Errorf("the error must name the requirement: %v", err)
	}
}

func TestAnUnknownSourceIsRefusedRatherThanDefaulted(t *testing.T) {
	var r Requirement
	err := json.Unmarshal([]byte(
		`{"id":"REQ-1","title":"t","description":"d","priority":"low","source":"nobody"}`), &r)
	if err == nil {
		t.Fatal("an unknown source decoded successfully; the default is for an ABSENT key only")
	}
}

// A full requirement decodes with its criteria, and the nested criteria get the
// same defaulting.
func TestARequirementCarriesItsCriteria(t *testing.T) {
	var r Requirement
	body := `{"id":"REQ-1","title":"Add","description":"d","priority":"critical","source":"user",
	  "acceptance_criteria":[
	    {"id":"AC-1","description":"sums","verification_method":"unit_test"},
	    {"id":"AC-2","description":"errors","verification_method":"integration_test","required":false}]}`
	if err := json.Unmarshal([]byte(body), &r); err != nil {
		t.Fatalf("decoding: %v", err)
	}
	if r.Source != SourceUser {
		t.Errorf("source = %q, want user", r.Source)
	}
	if got := r.CriterionIDs(); len(got) != 2 || got[0] != "AC-1" || got[1] != "AC-2" {
		t.Fatalf("criterion ids = %v", got)
	}
	if !r.AcceptanceCriteria[0].Required {
		t.Error("AC-1 omitted `required` and must therefore be required")
	}
	if r.AcceptanceCriteria[1].Required {
		t.Error("AC-2 said required:false and must stay optional")
	}
}

// The gap DevCouncil's backfill exists to close: a criterion no task claims.
func TestUnownedCriteriaFindsWhatNoTaskIsAccountableFor(t *testing.T) {
	reqs := []Requirement{{
		ID: "REQ-1", Priority: PriorityHigh, Source: SourcePlanner,
		AcceptanceCriteria: []AcceptanceCriterion{
			{ID: "AC-1", Method: VerifyUnitTest, Required: true},
			{ID: "AC-2", Method: VerifyUnitTest, Required: true},
			{ID: "AC-3", Method: VerifyManual, Required: true},
		},
	}}
	tasks := []Task{
		{ID: "T-1", AcceptanceCriterionIDs: []string{"AC-1"}},
		{ID: "T-2", AcceptanceCriterionIDs: []string{"AC-3"}},
	}

	got := UnownedCriteria(reqs, tasks)
	if len(got) != 1 || got[0] != "AC-2" {
		t.Fatalf("unowned = %v, want [AC-2]", got)
	}
}

// Every criterion owned means nothing is reported -- the check must not
// manufacture a gap where there is none.
func TestFullyOwnedCriteriaReportNothing(t *testing.T) {
	reqs := []Requirement{{
		ID: "REQ-1", Priority: PriorityLow,
		AcceptanceCriteria: []AcceptanceCriterion{{ID: "AC-1", Method: VerifyUnitTest, Required: true}},
	}}
	tasks := []Task{{ID: "T-1", AcceptanceCriterionIDs: []string{"AC-1"}}}
	if got := UnownedCriteria(reqs, tasks); len(got) != 0 {
		t.Fatalf("unowned = %v, want none", got)
	}
}

// With no tasks at all, every criterion is unowned. This is the shape that
// matters most: an empty plan must report every criterion as unbuilt rather
// than reporting nothing, which is what an ownership check written as an
// intersection would do.
func TestNoTasksMeansEveryCriterionIsUnowned(t *testing.T) {
	reqs := []Requirement{{
		ID: "REQ-1", Priority: PriorityLow,
		AcceptanceCriteria: []AcceptanceCriterion{
			{ID: "AC-1", Method: VerifyUnitTest, Required: true},
			{ID: "AC-2", Method: VerifyUnitTest, Required: true},
		},
	}}
	got := UnownedCriteria(reqs, nil)
	if len(got) != 2 {
		t.Fatalf("unowned = %v, want both criteria", got)
	}
}

func TestAcceptanceCriterionTestTargetsOptionalAndBackwardCompatible(t *testing.T) {
	// Existing JSON without test_targets still decodes cleanly and omits the field on marshal.
	var legacy AcceptanceCriterion
	if err := json.Unmarshal([]byte(
		`{"id":"AC-1","description":"legacy","verification_method":"unit_test"}`), &legacy); err != nil {
		t.Fatalf("legacy decode failed: %v", err)
	}
	if len(legacy.TestTargets) != 0 {
		t.Fatalf("legacy test_targets = %v, want empty", legacy.TestTargets)
	}
	rawLegacy, err := json.Marshal(legacy)
	if err != nil {
		t.Fatalf("legacy marshal failed: %v", err)
	}
	if strings.Contains(string(rawLegacy), "test_targets") {
		t.Errorf("omitted test_targets should not appear in marshaled JSON: %s", rawLegacy)
	}

	// JSON with test_targets decodes and round-trips cleanly.
	var mapped AcceptanceCriterion
	if err := json.Unmarshal([]byte(
		`{"id":"AC-2","description":"mapped","verification_method":"unit_test","test_targets":["pkg/a_test.go","TestFoo"]}`), &mapped); err != nil {
		t.Fatalf("mapped decode failed: %v", err)
	}
	want := []string{"pkg/a_test.go", "TestFoo"}
	if !slices.Equal(mapped.TestTargets, want) {
		t.Fatalf("test_targets = %v, want %v", mapped.TestTargets, want)
	}
	if mapped.Equal(legacy) {
		t.Error("Equal reported different criteria as equal")
	}
	var mappedCopy AcceptanceCriterion
	rawMapped, err := json.Marshal(mapped)
	if err != nil {
		t.Fatalf("mapped marshal failed: %v", err)
	}
	if err := json.Unmarshal(rawMapped, &mappedCopy); err != nil {
		t.Fatalf("mapped re-decode failed: %v", err)
	}
	if !mapped.Equal(mappedCopy) {
		t.Errorf("round-tripped criterion differs: %+v vs %+v", mapped, mappedCopy)
	}

	// Blank test_targets entry is rejected.
	var bad AcceptanceCriterion
	if err := json.Unmarshal([]byte(
		`{"id":"AC-3","description":"bad","verification_method":"unit_test","test_targets":["  "]}`), &bad); err == nil || !strings.Contains(err.Error(), "AC-3") {
		t.Errorf("blank test_targets entry err = %v, want error naming AC-3", err)
	}
}
