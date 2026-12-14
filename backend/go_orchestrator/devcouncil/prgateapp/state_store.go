package prgateapp

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	_ "modernc.org/sqlite"
)

const (
	// DefaultClosedPRTTL is the default retention window for closed PR state rows
	// before TTL pruning removes them from SQLite.
	DefaultClosedPRTTL = 30 * 24 * time.Hour

	currentStateSchemaVersion = 1
)

// PRStateKey uniquely identifies a pull request within a GitHub App installation.
type PRStateKey struct {
	InstallationID int64
	RepositoryID   int64
	PullNumber     int
}

// PRStateRecord holds persisted per-PR review metadata for incremental diffing,
// no-op rebase skipping, and force-push rebase delta recovery.
//
// Privacy invariant: records store ONLY commit SHAs, repository-relative file
// paths, git patch-id hashes, timestamps, and check conclusions — never
// repository source code or secrets.
type PRStateRecord struct {
	InstallationID   int64             `json:"installation_id"`
	RepositoryID     int64             `json:"repository_id"`
	PullNumber       int               `json:"pull_number"`
	LastReviewedSHA  string            `json:"last_reviewed_sha"`
	LastBaseSHA      string            `json:"last_base_sha"`
	CanonicalPatchID string            `json:"canonical_patch_id"`
	FilePatchIDs     map[string]string `json:"file_patch_ids,omitempty"`
	LastConclusion   string            `json:"last_conclusion"`
	UpdatedAt        time.Time         `json:"updated_at"`
	ClosedAt         *time.Time        `json:"closed_at,omitempty"`
}

// PRStateStore persists per-PR review history and webhook delivery
// deduplication records across single-replica restarts.
type PRStateStore interface {
	GetPRState(ctx context.Context, key PRStateKey) (PRStateRecord, bool, error)
	UpsertPRState(ctx context.Context, rec PRStateRecord) error
	MarkPRClosed(ctx context.Context, key PRStateKey, closedAt time.Time) error
	RecordDelivery(ctx context.Context, deliveryID string, expiresAt time.Time) (seen bool, err error)
	DeleteDelivery(ctx context.Context, deliveryID string) error
	Prune(ctx context.Context, now time.Time, closedPRTTL time.Duration) error
	Close() error
}

// SQLitePRStateStore is a pure-Go (zero-CGO) SQLite WAL implementation of
// PRStateStore targeting single-replica devcouncil-app deployments.
type SQLitePRStateStore struct {
	db  *sql.DB
	now func() time.Time
}

// OpenSQLitePRStateStore opens (or creates) a SQLite WAL database at path and
// runs idempotent schema migrations.
func OpenSQLitePRStateStore(path string) (*SQLitePRStateStore, error) {
	path = strings.TrimSpace(path)
	if path == "" {
		return nil, errors.New("state database path is empty")
	}
	if path != ":memory:" && !strings.HasPrefix(path, "file:") {
		dir := filepath.Dir(path)
		if dir != "" && dir != "." {
			if err := os.MkdirAll(dir, 0o700); err != nil {
				return nil, fmt.Errorf("create state db directory: %w", err)
			}
		}
	}

	db, err := sql.Open("sqlite", path)
	if err != nil {
		return nil, fmt.Errorf("open sqlite state db: %w", err)
	}
	// Serialize writes through a single pooled connection while keeping WAL mode
	// enabled for crash durability and concurrent reader visibility.
	db.SetMaxOpenConns(1)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	pragmas := []string{
		"PRAGMA journal_mode=WAL;",
		"PRAGMA synchronous=NORMAL;",
		"PRAGMA busy_timeout=5000;",
		"PRAGMA foreign_keys=ON;",
	}
	for _, p := range pragmas {
		if _, err := db.ExecContext(ctx, p); err != nil {
			_ = db.Close()
			return nil, fmt.Errorf("configure sqlite pragma %q: %w", p, err)
		}
	}

	s := &SQLitePRStateStore{
		db:  db,
		now: time.Now,
	}
	if err := s.migrate(ctx); err != nil {
		_ = db.Close()
		return nil, err
	}
	return s, nil
}

func (s *SQLitePRStateStore) migrate(ctx context.Context) error {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return fmt.Errorf("begin schema migration tx: %w", err)
	}
	defer func() { _ = tx.Rollback() }()

	if _, err := tx.ExecContext(ctx, `
		CREATE TABLE IF NOT EXISTS schema_migrations (
			version    INTEGER PRIMARY KEY,
			applied_at INTEGER NOT NULL
		);
	`); err != nil {
		return fmt.Errorf("create schema_migrations table: %w", err)
	}

	var current int
	if err := tx.QueryRowContext(ctx, `SELECT COALESCE(MAX(version), 0) FROM schema_migrations`).Scan(&current); err != nil {
		return fmt.Errorf("read schema version: %w", err)
	}

	if current < 1 {
		const v1SQL = `
		CREATE TABLE IF NOT EXISTS pr_review_state (
			installation_id    INTEGER NOT NULL,
			repository_id      INTEGER NOT NULL,
			pull_number        INTEGER NOT NULL,
			last_reviewed_sha  TEXT    NOT NULL DEFAULT '',
			last_base_sha      TEXT    NOT NULL DEFAULT '',
			canonical_patch_id TEXT    NOT NULL DEFAULT '',
			file_patch_ids     TEXT    NOT NULL DEFAULT '{}',
			last_conclusion    TEXT    NOT NULL DEFAULT '',
			updated_at         INTEGER NOT NULL,
			closed_at          INTEGER,
			PRIMARY KEY (installation_id, repository_id, pull_number)
		);
		CREATE INDEX IF NOT EXISTS idx_pr_review_state_closed_at
			ON pr_review_state (closed_at) WHERE closed_at IS NOT NULL;

		CREATE TABLE IF NOT EXISTS webhook_deliveries (
			delivery_id TEXT    PRIMARY KEY,
			expires_at  INTEGER NOT NULL
		);
		CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_expires_at
			ON webhook_deliveries (expires_at);
		`
		if _, err := tx.ExecContext(ctx, v1SQL); err != nil {
			return fmt.Errorf("apply schema migration v1: %w", err)
		}
		if _, err := tx.ExecContext(ctx, `INSERT INTO schema_migrations (version, applied_at) VALUES (?, ?)`, 1, s.now().UTC().UnixNano()); err != nil {
			return fmt.Errorf("record schema migration v1: %w", err)
		}
	}

	if err := tx.Commit(); err != nil {
		return fmt.Errorf("commit schema migration: %w", err)
	}
	return nil
}

// JournalMode returns the active SQLite journal mode (expected `"wal"` for file-backed DBs).
func (s *SQLitePRStateStore) JournalMode(ctx context.Context) (string, error) {
	var mode string
	if err := s.db.QueryRowContext(ctx, `PRAGMA journal_mode;`).Scan(&mode); err != nil {
		return "", err
	}
	return strings.ToLower(strings.TrimSpace(mode)), nil
}

// SchemaVersion returns the highest applied migration version.
func (s *SQLitePRStateStore) SchemaVersion(ctx context.Context) (int, error) {
	var version int
	if err := s.db.QueryRowContext(ctx, `SELECT COALESCE(MAX(version), 0) FROM schema_migrations`).Scan(&version); err != nil {
		return 0, err
	}
	return version, nil
}

// GetPRState loads the persisted review state for key. Returns (zero, false, nil)
// when no record exists.
func (s *SQLitePRStateStore) GetPRState(ctx context.Context, key PRStateKey) (PRStateRecord, bool, error) {
	var (
		rec         PRStateRecord
		patchIDsRaw string
		updatedNS   int64
		closedNS    sql.NullInt64
	)
	err := s.db.QueryRowContext(ctx, `
		SELECT installation_id, repository_id, pull_number,
		       last_reviewed_sha, last_base_sha, canonical_patch_id,
		       file_patch_ids, last_conclusion, updated_at, closed_at
		FROM pr_review_state
		WHERE installation_id = ? AND repository_id = ? AND pull_number = ?
	`, key.InstallationID, key.RepositoryID, key.PullNumber).Scan(
		&rec.InstallationID,
		&rec.RepositoryID,
		&rec.PullNumber,
		&rec.LastReviewedSHA,
		&rec.LastBaseSHA,
		&rec.CanonicalPatchID,
		&patchIDsRaw,
		&rec.LastConclusion,
		&updatedNS,
		&closedNS,
	)
	if errors.Is(err, sql.ErrNoRows) {
		return PRStateRecord{}, false, nil
	}
	if err != nil {
		return PRStateRecord{}, false, fmt.Errorf("query pr state: %w", err)
	}

	if strings.TrimSpace(patchIDsRaw) != "" && patchIDsRaw != "{}" {
		var parsed map[string]string
		if err := json.Unmarshal([]byte(patchIDsRaw), &parsed); err != nil {
			return PRStateRecord{}, false, fmt.Errorf("decode file_patch_ids: %w", err)
		}
		rec.FilePatchIDs = parsed
	}
	rec.UpdatedAt = time.Unix(0, updatedNS).UTC()
	if closedNS.Valid {
		t := time.Unix(0, closedNS.Int64).UTC()
		rec.ClosedAt = &t
	}
	return rec, true, nil
}

// UpsertPRState atomically inserts or replaces the PR review state record and
// clears any prior closed_at marker (e.g. when a PR is reopened).
func (s *SQLitePRStateStore) UpsertPRState(ctx context.Context, rec PRStateRecord) error {
	patchIDsJSON := "{}"
	if len(rec.FilePatchIDs) > 0 {
		b, err := json.Marshal(rec.FilePatchIDs)
		if err != nil {
			return fmt.Errorf("encode file_patch_ids: %w", err)
		}
		patchIDsJSON = string(b)
	}
	updatedAt := rec.UpdatedAt
	if updatedAt.IsZero() {
		updatedAt = s.now().UTC()
	}

	_, err := s.db.ExecContext(ctx, `
		INSERT INTO pr_review_state (
			installation_id, repository_id, pull_number,
			last_reviewed_sha, last_base_sha, canonical_patch_id,
			file_patch_ids, last_conclusion, updated_at, closed_at
		) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)
		ON CONFLICT(installation_id, repository_id, pull_number) DO UPDATE SET
			last_reviewed_sha  = excluded.last_reviewed_sha,
			last_base_sha      = excluded.last_base_sha,
			canonical_patch_id = excluded.canonical_patch_id,
			file_patch_ids     = excluded.file_patch_ids,
			last_conclusion    = excluded.last_conclusion,
			updated_at         = excluded.updated_at,
			closed_at          = NULL
	`,
		rec.InstallationID,
		rec.RepositoryID,
		rec.PullNumber,
		rec.LastReviewedSHA,
		rec.LastBaseSHA,
		rec.CanonicalPatchID,
		patchIDsJSON,
		rec.LastConclusion,
		updatedAt.UTC().UnixNano(),
	)
	if err != nil {
		return fmt.Errorf("upsert pr state: %w", err)
	}
	return nil
}

// MarkPRClosed records closedAt on an existing PR state row so TTL pruning can
// later reclaim it.
func (s *SQLitePRStateStore) MarkPRClosed(ctx context.Context, key PRStateKey, closedAt time.Time) error {
	if closedAt.IsZero() {
		closedAt = s.now().UTC()
	}
	_, err := s.db.ExecContext(ctx, `
		UPDATE pr_review_state
		SET closed_at = ?, updated_at = ?
		WHERE installation_id = ? AND repository_id = ? AND pull_number = ?
	`, closedAt.UTC().UnixNano(), closedAt.UTC().UnixNano(), key.InstallationID, key.RepositoryID, key.PullNumber)
	if err != nil {
		return fmt.Errorf("mark pr closed: %w", err)
	}
	return nil
}

// RecordDelivery atomically checks whether deliveryID has already been observed
// and is unexpired; if not, it records deliveryID with expiresAt and returns
// seen=false.
func (s *SQLitePRStateStore) RecordDelivery(ctx context.Context, deliveryID string, expiresAt time.Time) (bool, error) {
	nowNS := s.now().UTC().UnixNano()
	expNS := expiresAt.UTC().UnixNano()

	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return false, fmt.Errorf("begin delivery tx: %w", err)
	}
	defer func() { _ = tx.Rollback() }()

	if _, err := tx.ExecContext(ctx, `DELETE FROM webhook_deliveries WHERE delivery_id = ? AND expires_at <= ?`, deliveryID, nowNS); err != nil {
		return false, fmt.Errorf("purge expired delivery: %w", err)
	}
	res, err := tx.ExecContext(ctx, `INSERT OR IGNORE INTO webhook_deliveries (delivery_id, expires_at) VALUES (?, ?)`, deliveryID, expNS)
	if err != nil {
		return false, fmt.Errorf("insert delivery: %w", err)
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return false, fmt.Errorf("delivery rows affected: %w", err)
	}
	if err := tx.Commit(); err != nil {
		return false, fmt.Errorf("commit delivery tx: %w", err)
	}
	return affected == 0, nil
}

// DeleteDelivery removes deliveryID so a transient failure allows GitHub
// redeliveries to retry.
func (s *SQLitePRStateStore) DeleteDelivery(ctx context.Context, deliveryID string) error {
	if _, err := s.db.ExecContext(ctx, `DELETE FROM webhook_deliveries WHERE delivery_id = ?`, deliveryID); err != nil {
		return fmt.Errorf("delete delivery: %w", err)
	}
	return nil
}

// Prune removes expired webhook delivery IDs and closed PR state rows older
// than closedPRTTL relative to now.
func (s *SQLitePRStateStore) Prune(ctx context.Context, now time.Time, closedPRTTL time.Duration) error {
	if now.IsZero() {
		now = s.now().UTC()
	}
	if closedPRTTL <= 0 {
		closedPRTTL = DefaultClosedPRTTL
	}
	nowNS := now.UTC().UnixNano()
	closedCutoffNS := now.UTC().Add(-closedPRTTL).UnixNano()

	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return fmt.Errorf("begin prune tx: %w", err)
	}
	defer func() { _ = tx.Rollback() }()

	if _, err := tx.ExecContext(ctx, `DELETE FROM webhook_deliveries WHERE expires_at <= ?`, nowNS); err != nil {
		return fmt.Errorf("prune webhook deliveries: %w", err)
	}
	if _, err := tx.ExecContext(ctx, `DELETE FROM pr_review_state WHERE closed_at IS NOT NULL AND closed_at <= ?`, closedCutoffNS); err != nil {
		return fmt.Errorf("prune closed pr state: %w", err)
	}
	if err := tx.Commit(); err != nil {
		return fmt.Errorf("commit prune tx: %w", err)
	}
	return nil
}

// Close closes the underlying SQLite database handle.
func (s *SQLitePRStateStore) Close() error {
	if s == nil || s.db == nil {
		return nil
	}
	return s.db.Close()
}
