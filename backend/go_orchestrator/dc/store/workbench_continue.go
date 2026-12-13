package store

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
)

// ContinueReceipt is a durable record of a managed run's continuation outcome,
// keyed by (RunID, RequestID). It lets idempotent work.runs.managed.continue
// retries return the exact prior outcome after job eviction or daemon restart.
type ContinueReceipt struct {
	RunID        string `json:"run_id"`
	RequestID    string `json:"request_id"`
	Digest       string `json:"digest"`
	Turn         int    `json:"turn"`
	MaxTurns     int    `json:"max_turns"`
	State        string `json:"state"`
	ErrorCode    string `json:"error_code,omitempty"`
	ErrorMessage string `json:"error_message,omitempty"`
	RecordedAt   int64  `json:"recorded_at,omitempty"`
}

// RecordContinueReceipt durably stores a continuation receipt in dc-store.
// The method is internal to the Go client and intentionally omitted from
// WorkbenchMethods so external serve clients cannot forge receipts directly.
func (c *Client) RecordContinueReceipt(ctx context.Context, receipt ContinueReceipt) error {
	payload := struct {
		RunID        string `json:"run_id"`
		RequestID    string `json:"request_id"`
		Digest       string `json:"digest"`
		Turn         int    `json:"turn"`
		MaxTurns     int    `json:"max_turns"`
		State        string `json:"state"`
		ErrorCode    string `json:"error_code,omitempty"`
		ErrorMessage string `json:"error_message,omitempty"`
	}{
		RunID:        receipt.RunID,
		RequestID:    receipt.RequestID,
		Digest:       receipt.Digest,
		Turn:         receipt.Turn,
		MaxTurns:     receipt.MaxTurns,
		State:        receipt.State,
		ErrorCode:    receipt.ErrorCode,
		ErrorMessage: receipt.ErrorMessage,
	}
	raw, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	out, err := c.run(ctx, "work", "--method", "runs.continue_receipt.put", "--input", string(raw))
	if err != nil {
		return err
	}
	if len(out.Workbench) == 0 {
		return errors.New("store: runs.continue_receipt.put returned no validated result")
	}
	return nil
}

// GetContinueReceipt looks up a persisted continuation receipt by (runID, requestID).
// When no receipt exists, it returns (ContinueReceipt{}, false, nil).
func (c *Client) GetContinueReceipt(ctx context.Context, runID, requestID string) (ContinueReceipt, bool, error) {
	raw, err := json.Marshal(struct {
		RunID     string `json:"run_id"`
		RequestID string `json:"request_id"`
	}{
		RunID:     runID,
		RequestID: requestID,
	})
	if err != nil {
		return ContinueReceipt{}, false, err
	}
	out, err := c.run(ctx, "work", "--method", "runs.continue_receipt.get", "--input", string(raw))
	if err != nil {
		var werr *WorkbenchError
		if errors.As(err, &werr) && werr.Code == "not_found" {
			return ContinueReceipt{}, false, nil
		}
		return ContinueReceipt{}, false, err
	}
	if len(out.Workbench) == 0 {
		return ContinueReceipt{}, false, errors.New("store: runs.continue_receipt.get returned no validated result")
	}
	var envelope struct {
		Item ContinueReceipt `json:"item"`
	}
	if err := json.Unmarshal(out.Workbench, &envelope); err != nil {
		return ContinueReceipt{}, false, fmt.Errorf("store: decode continue receipt: %w", err)
	}
	return envelope.Item, true, nil
}
