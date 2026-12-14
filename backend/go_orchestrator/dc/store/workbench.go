package store

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"slices"
	"strings"
	"unicode/utf8"
)

const maxWorkbenchInput = 256 << 10
const maxWorkbenchReply = 2 << 20

// WorkbenchMethods is the profile API this Go store client understands. It is
// an internal allowlist for store.Client.Workbench (used by Manvi internal
// runners and CLI commands) and excludes repository-local execution leases,
// permissions and provider operations.
//
// WorkbenchMethods is permanently decoupled from `manvi serve`: starting in
// serve protocol v2, `manvi serve` exposes only explicitly typed Go-owned
// operations and never copies WorkbenchMethods into its RPC router. Modifying
// this list evolves the Go store client independently of the serve wire
// contract.
//
// It also deliberately excludes signals.record and store.vacuum:
//   - signals.record records a host's CI result into task attention; its only
//     writer is GitPulse calling the Rust dc-store in-process, and nothing on
//     the Go side calls it.
//   - store.vacuum rewrites the whole profile file under the write lock; the
//     owner runs it deliberately through the dcstore CLI
//     (`dcstore --db <profile> work --method store.vacuum --input {}`).
//
// Both methods remain available on the Rust dispatcher and the dcstore CLI.
func WorkbenchMethods() []string {
	return []string{
		"workspaces.list", "workspaces.get", "workspaces.put", "workspaces.delete",
		"repositories.list", "repositories.get", "repositories.put", "repositories.relink",
		"items.list", "items.get", "items.brief.get", "items.readiness", "items.put", "items.delete", "items.restore", "items.history",
		"events.list",
		"attention.list", "attention.get", "attention.update",
		"notifications.settings.get", "notifications.settings.put", "notifications.pending.list",
		"notifications.delivery.get", "notifications.claim", "notifications.finish",
		"notifications.activate", "notifications.activations.list", "notifications.ack",
		"decisions.create", "decisions.decide", "decisions.claim", "decisions.resolve", "decisions.get", "decisions.list",
		"enhancements.create", "enhancements.complete", "enhancements.get", "enhancements.list",
		"enhancements.accept", "enhancements.dismiss", "enhancements.undo",
		"enhancements.claim", "enhancements.recover", "enhancements.revise",
		"automation.get", "automation.put", "automation.list", "automation.prepare",
		"runs.prepare", "runs.claim", "runs.started", "runs.bind_thread", "runs.protocol", "runs.finish", "runs.reconcile", "runs.cancel", "runs.get", "runs.list",
		"queue.enqueue", "queue.acquire", "queue.member.update", "queue.verify", "queue.sweep", "queue.cancel", "queue.get", "queue.list",
		"github_sync.link", "github_sync.observe", "github_sync.accept", "github_sync.dismiss", "github_sync.get", "github_sync.list",
		"outbox.preview", "outbox.enqueue", "outbox.claim", "outbox.sweep_restart", "outbox.mark_unknown", "outbox.preflight", "outbox.complete", "outbox.fail", "outbox.cancel", "outbox.get", "outbox.list",
		"store.compact", "store.upgrade",
	}
}

// WorkbenchError is a refusal from the canonical transactional store. Conflicts
// remain distinguishable from unavailable storage and uncertain transport loss.
type WorkbenchError struct {
	Code    string
	Message string
	Cap     string
	Limit   *int64
	Current *int64
}

func (e *WorkbenchError) Error() string { return "workbench: " + e.Code + ": " + e.Message }

// Workbench uses this client's existing lazy, bounded process pool. A host's
// board profile gets a Client of its own; the repository's lease client also
// calls it, because since dc-store schema 10 that store's tasks are workbench
// items in the same database (MoveTaskStatus, `devcouncil task`).
// Mutations carry request_id and expected_revision; transport failures are not
// retried here because the caller must retain the same idempotency identity.
func (c *Client) Workbench(ctx context.Context, method string, input json.RawMessage) (json.RawMessage, error) {
	if !slices.Contains(WorkbenchMethods(), method) {
		return nil, &WorkbenchError{Code: "unknown_method", Message: "unsupported workbench method"}
	}
	if len(input) == 0 {
		input = json.RawMessage(`{}`)
	}
	if len(input) > maxWorkbenchInput || !utf8.Valid(input) || !json.Valid(input) || bytes.TrimSpace(input)[0] != '{' {
		return nil, &WorkbenchError{Code: "invalid_input", Message: "request must be a JSON object of at most 256 KiB"}
	}
	out, err := c.run(ctx, "work", "--method", method, "--input", string(input))
	if err != nil {
		return nil, err
	}
	if len(out.Workbench) == 0 {
		return nil, errors.New("store: work returned no validated result")
	}
	var wire workbenchReply
	if err := json.Unmarshal(out.Workbench, &wire); err != nil {
		return nil, fmt.Errorf("store: work result: %w", err)
	}
	if err := validateWorkbenchMethodReply(method, &wire); err != nil {
		return nil, err
	}
	return out.Workbench, nil
}

func validateWorkbenchMethodReply(method string, wire *workbenchReply) error {
	if method == "outbox.preview" {
		if len(wire.Preview) == 0 || len(wire.Item) != 0 || wire.Items != nil || wire.Sequence != nil {
			return errors.New("store: work returned a different result shape than requested")
		}
		return nil
	}
	if len(wire.Preview) != 0 {
		return errors.New("store: work returned a preview result for a non-preview method")
	}
	if method == "items.readiness" {
		if wire.Sequence != nil {
			return errors.New("store: work returned a sequence for read-only items.readiness")
		}
		if wire.Items != nil {
			if wire.Truncated == nil {
				return errors.New("store: work returned a different result shape than requested")
			}
			return nil
		}
		if !isReadinessItem(wire.Item) {
			return errors.New("store: work returned a different result shape than requested")
		}
		return nil
	}
	listing := strings.HasSuffix(method, ".list") || method == "items.history"
	if listing {
		if wire.Items == nil || wire.Truncated != nil {
			return errors.New("store: work returned a different result shape than requested")
		}
		return nil
	}
	if wire.Items != nil || !isVersionedItem(wire.Item) {
		return errors.New("store: work returned a different result shape than requested")
	}
	// store.compact and store.upgrade are maintenance, not mutations: they commit
	// no event of their own, so their replies carry no event sequence.
	if !strings.HasSuffix(method, ".get") && method != "store.compact" && method != "store.upgrade" {
		if wire.Sequence == nil || *wire.Sequence <= 0 {
			return errors.New("store: work mutation has no committed event sequence")
		}
	}
	return nil
}

type workbenchReply struct {
	OK         *bool             `json:"ok"`
	Code       string            `json:"code"`
	Error      string            `json:"error"`
	Cap        string            `json:"cap"`
	Limit      *int64            `json:"limit"`
	Current    *int64            `json:"current"`
	Item       json.RawMessage   `json:"item"`
	Items      []json.RawMessage `json:"items"`
	Preview    json.RawMessage   `json:"preview"`
	Total      *int64            `json:"total"`
	Shown      *int64            `json:"shown"`
	HasMore    *bool             `json:"has_more"`
	NextCursor json.RawMessage   `json:"next_cursor"`
	Truncated  *bool             `json:"truncated"`
	Sequence   *int64            `json:"sequence"`
}

func isVersionedItem(raw json.RawMessage) bool {
	if len(raw) == 0 {
		return false
	}
	var identity struct {
		ID       string `json:"id"`
		Revision int64  `json:"revision"`
	}
	return json.Unmarshal(raw, &identity) == nil && identity.ID != "" && identity.Revision > 0
}

func isReadinessItem(raw json.RawMessage) bool {
	if len(raw) == 0 {
		return false
	}
	var readiness struct {
		ID              string `json:"id"`
		Revision        int64  `json:"revision"`
		Ready           *bool  `json:"ready"`
		ReadinessReason string `json:"readiness_reason"`
	}
	return json.Unmarshal(raw, &readiness) == nil &&
		readiness.ID != "" &&
		readiness.Revision == 0 &&
		readiness.Ready != nil &&
		readiness.ReadinessReason != ""
}

func isPreviewObject(raw json.RawMessage) bool {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return false
	}
	var preview struct {
		Op            string `json:"op"`
		OutboundOptIn *bool  `json:"outbound_opt_in"`
		CanEnqueue    *bool  `json:"can_enqueue"`
	}
	return json.Unmarshal(trimmed, &preview) == nil &&
		preview.Op != "" &&
		preview.OutboundOptIn != nil &&
		preview.CanEnqueue != nil
}

// decodeWorkbenchReply runs only after the shared decoder has checked process
// exit and truncation. Positive identification prevents {} or a lease response
// from turning into an empty-but-healthy board through zero-value decoding.
func decodeWorkbenchReply(raw []byte) (json.RawMessage, error) {
	if len(raw) > maxWorkbenchReply {
		return nil, fmt.Errorf("store: work %w", errOversize)
	}
	if !utf8.Valid(raw) {
		return nil, errors.New("store: work result contains invalid UTF-8")
	}
	if err := uniqueWorkbenchFields(raw); err != nil {
		return nil, err
	}
	var wire workbenchReply
	if err := json.Unmarshal(raw, &wire); err != nil {
		return nil, fmt.Errorf("store: invalid work result: %w", err)
	}
	if wire.OK == nil {
		return nil, errors.New("store: work result has no explicit outcome")
	}
	if !*wire.OK {
		if wire.Code == "" || strings.TrimSpace(wire.Error) == "" {
			return nil, errors.New("store: work refusal has no code or reason")
		}
		return nil, &WorkbenchError{
			Code:    wire.Code,
			Message: wire.Error,
			Cap:     wire.Cap,
			Limit:   wire.Limit,
			Current: wire.Current,
		}
	}
	if wire.Code != "" || wire.Error != "" {
		return nil, errors.New("store: contradictory work result")
	}
	if len(wire.Preview) != 0 {
		if len(wire.Item) != 0 || wire.Items != nil || wire.Total != nil || wire.Shown != nil ||
			wire.HasMore != nil || len(wire.NextCursor) != 0 || wire.Truncated != nil || wire.Sequence != nil ||
			!isPreviewObject(wire.Preview) {
			return nil, errors.New("store: work preview result has invalid shape")
		}
		return bytes.Clone(raw), nil
	}
	if wire.Items != nil {
		if wire.Truncated != nil {
			if len(wire.Item) != 0 || wire.Total == nil || wire.Shown != nil || wire.HasMore != nil ||
				len(wire.NextCursor) != 0 || wire.Sequence != nil ||
				*wire.Total != int64(len(wire.Items)) || len(wire.Items) > 500 {
				return nil, errors.New("store: work readiness batch has incomplete or inconsistent counts")
			}
			for _, item := range wire.Items {
				if !isReadinessItem(item) {
					return nil, errors.New("store: work readiness batch contains a non-readiness entry")
				}
			}
			return bytes.Clone(raw), nil
		}
		if len(wire.Item) != 0 || wire.Total == nil || wire.Shown == nil || wire.HasMore == nil ||
			*wire.Shown != int64(len(wire.Items)) || *wire.Total < *wire.Shown || len(wire.Items) > 200 || len(wire.NextCursor) == 0 {
			return nil, errors.New("store: work page has incomplete or inconsistent counts")
		}
		if *wire.HasMore && (len(wire.Items) == 0 || bytes.Equal(wire.NextCursor, []byte("null"))) {
			return nil, errors.New("store: work page cannot advance its cursor")
		}
		for _, item := range wire.Items {
			if len(item) == 0 || bytes.TrimSpace(item)[0] != '{' {
				return nil, errors.New("store: work page contains a non-object")
			}
		}
	} else {
		if !isVersionedItem(wire.Item) && !(wire.Sequence == nil && isReadinessItem(wire.Item)) {
			return nil, errors.New("store: work result has no versioned record")
		}
	}
	return bytes.Clone(raw), nil
}

// Use encoding/json for syntax and escaping, but refuse duplicate envelope
// fields instead of letting different consumers disagree on first/last wins.
func uniqueWorkbenchFields(raw []byte) error {
	d := json.NewDecoder(bytes.NewReader(raw))
	token, err := d.Token()
	if err != nil || token != json.Delim('{') {
		return errors.New("store: work result is not an object")
	}
	seen := make(map[string]bool)
	for d.More() {
		token, err := d.Token()
		if err != nil {
			return fmt.Errorf("store: work field: %w", err)
		}
		key, ok := token.(string)
		if !ok || seen[key] {
			return errors.New("store: work result has duplicate or invalid fields")
		}
		seen[key] = true
		var value json.RawMessage
		if err := d.Decode(&value); err != nil {
			return fmt.Errorf("store: work field value: %w", err)
		}
	}
	if _, err := d.Token(); err != nil {
		return fmt.Errorf("store: work object: %w", err)
	}
	if _, err := d.Token(); !errors.Is(err, io.EOF) {
		return errors.New("store: work result has trailing data")
	}
	return nil
}
