package store

import (
	"context"
	"encoding/json"
	"fmt"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// EvidenceTypeStubWaiver is the evidence.type value used to persist signed
// stub waivers in dcstore without requiring a SQLite schema version bump.
const EvidenceTypeStubWaiver = "stub_waiver"

// StoredWaiver is one persisted stub waiver read from the store.
type StoredWaiver struct {
	ID     int64
	Waiver dc.StubWaiver
	Err    error
}

// StubWaiverAppend validates and appends a signed StubWaiver record into the
// store's evidence table.
func (c *Client) StubWaiverAppend(ctx context.Context, waiver dc.StubWaiver) (int64, error) {
	if err := waiver.Validate(); err != nil {
		return 0, err
	}
	raw, err := json.Marshal(waiver)
	if err != nil {
		return 0, fmt.Errorf("stub waiver: %w", err)
	}
	return c.EvidenceAppend(ctx, EvidenceTypeStubWaiver, waiver.TaskID, "", "", json.RawMessage(raw))
}

// StubWaivers loads all stub waiver records stored for taskID (newest first).
func (c *Client) StubWaivers(ctx context.Context, taskID string) ([]StoredWaiver, error) {
	rows, truncated, err := c.EvidenceList(ctx, taskID)
	if err != nil {
		return nil, err
	}
	if truncated {
		return nil, fmt.Errorf("store: task %s has more evidence rows than one reply carries", taskID)
	}
	var out []StoredWaiver
	for _, row := range rows {
		if row.Type != EvidenceTypeStubWaiver {
			continue
		}
		sw := StoredWaiver{ID: row.ID}
		if row.DataError != "" || len(row.DataJSON) == 0 || string(row.DataJSON) == "null" {
			sw.Err = fmt.Errorf("stub waiver %d: stored record does not parse: %s", row.ID, row.DataError)
		} else {
			w, err := dc.DecodeStubWaiver(row.DataJSON)
			if err != nil {
				sw.Err = fmt.Errorf("stub waiver %d: %w", row.ID, err)
			} else if w.TaskID != row.TaskID && row.TaskID != "" {
				sw.Err = fmt.Errorf("stub waiver %d: record names task %s but is stored under %s", row.ID, w.TaskID, row.TaskID)
			} else {
				sw.Waiver = w
			}
		}
		out = append(out, sw)
	}
	return out, nil
}
