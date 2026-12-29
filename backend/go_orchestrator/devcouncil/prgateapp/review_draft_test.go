package prgateapp

import (
	"fmt"
	"testing"
)

// A full memory gives up its oldest entry. Any other could be one that a draft
// job is posting under, and the ready job would then not find its check.
func TestDraftReviewsDropTheOldest(t *testing.T) {
	var d draftReviews
	for i := range maxDraftReviews {
		d.entry(fmt.Sprint("old", i))
	}
	const later = maxDraftReviews / 2
	for i := range later {
		key := fmt.Sprint("new", i)
		e := d.entry(key)
		e.checkRunID = int64(i + 1)
		if d.entry(key) != e {
			t.Fatalf("%s was dropped while in use", key)
		}
	}
	if len(d.m) != maxDraftReviews || len(d.order) != maxDraftReviews {
		t.Fatalf("%d entries and %d keys, want %d of each", len(d.m), len(d.order), maxDraftReviews)
	}
	for i := range later {
		if d.m[fmt.Sprint("old", i)] != nil {
			t.Fatalf("old%d was kept and a newer entry dropped", i)
		}
		if id := d.markReady(fmt.Sprint("new", i)); id != int64(i+1) {
			t.Fatalf("new%d: check run %d, want %d", i, id, i+1)
		}
	}
}
