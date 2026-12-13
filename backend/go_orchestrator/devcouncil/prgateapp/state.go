package prgateapp

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const prStateSchemaVersion = "devcouncil.pr_state/v1"

// PRKey uniquely identifies a pull request within a repository.
type PRKey struct {
	Owner      string
	Repo       string
	PullNumber int
}

// String returns the canonical map/storage key for the pull request.
func (k PRKey) String() string {
	return fmt.Sprintf("%s/%s#%d", k.Owner, k.Repo, k.PullNumber)
}

func (k PRKey) valid() bool {
	return k.Owner != "" && k.Repo != "" && k.PullNumber > 0
}

// PRState records the last cleanly verified commit state for a pull request.
type PRState struct {
	LastReviewedSHA  string    `json:"last_reviewed_sha"`
	LastMergeBaseSHA string    `json:"last_merge_base_sha,omitempty"`
	LastCheckRunID   int64     `json:"last_check_run_id,omitempty"`
	UpdatedAt        time.Time `json:"updated_at"`
}

// PRStateStore persists per-PR review state across server restarts.
type PRStateStore interface {
	Get(ctx context.Context, key PRKey) (PRState, bool, error)
	Put(ctx context.Context, key PRKey, state PRState) error
	Delete(ctx context.Context, key PRKey) error
}

func validatePRStateWrite(key PRKey, state PRState) error {
	if !key.valid() {
		return fmt.Errorf("invalid PR key %q", key.String())
	}
	if !gitrev.IsSHA40(state.LastReviewedSHA) {
		return fmt.Errorf("invalid last_reviewed_sha %q", state.LastReviewedSHA)
	}
	if state.LastMergeBaseSHA != "" && !gitrev.IsSHA40(state.LastMergeBaseSHA) {
		return fmt.Errorf("invalid last_merge_base_sha %q", state.LastMergeBaseSHA)
	}
	return nil
}

// MemoryPRStateStore is a concurrency-safe in-memory PRStateStore used when no
// persistent state file is configured.
type MemoryPRStateStore struct {
	mu      sync.RWMutex
	entries map[PRKey]PRState
}

// NewMemoryPRStateStore creates an empty in-memory PRStateStore.
func NewMemoryPRStateStore() *MemoryPRStateStore {
	return &MemoryPRStateStore{
		entries: make(map[PRKey]PRState),
	}
}

// Get retrieves the stored state for key.
func (s *MemoryPRStateStore) Get(_ context.Context, key PRKey) (PRState, bool, error) {
	if !key.valid() {
		return PRState{}, false, nil
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	st, ok := s.entries[key]
	return st, ok, nil
}

// Put validates and stores state for key.
func (s *MemoryPRStateStore) Put(_ context.Context, key PRKey, state PRState) error {
	if err := validatePRStateWrite(key, state); err != nil {
		return err
	}
	if state.UpdatedAt.IsZero() {
		state.UpdatedAt = time.Now().UTC()
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.entries[key] = state
	return nil
}

// Delete removes stored state for key.
func (s *MemoryPRStateStore) Delete(_ context.Context, key PRKey) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.entries, key)
	return nil
}

type filePRStateDisk struct {
	Schema  string             `json:"schema"`
	Entries map[string]PRState `json:"entries"`
}

// FilePRStateStore is a pure-Go, concurrency-safe, crash-atomic local state
// store backed by a JSON file updated via temp-file + fsync + rename.
type FilePRStateStore struct {
	path    string
	mu      sync.RWMutex
	entries map[string]PRState
}

// NewFilePRStateStore opens or initializes a FilePRStateStore at path.
// If path already exists, its contents are loaded and validated immediately.
func NewFilePRStateStore(path string) (*FilePRStateStore, error) {
	if path == "" {
		return nil, errors.New("PR state store path is empty")
	}
	cleanPath := filepath.Clean(path)
	if err := os.MkdirAll(filepath.Dir(cleanPath), 0o700); err != nil {
		return nil, fmt.Errorf("create PR state store directory: %w", err)
	}
	s := &FilePRStateStore{
		path:    cleanPath,
		entries: make(map[string]PRState),
	}
	data, err := os.ReadFile(cleanPath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return s, nil
		}
		return nil, fmt.Errorf("read PR state store %q: %w", cleanPath, err)
	}
	if len(data) == 0 {
		return s, nil
	}
	var disk filePRStateDisk
	if err := json.Unmarshal(data, &disk); err != nil {
		return nil, fmt.Errorf("decode PR state store %q: %w", cleanPath, err)
	}
	if disk.Schema != "" && disk.Schema != prStateSchemaVersion {
		return nil, fmt.Errorf("unsupported PR state store schema %q", disk.Schema)
	}
	for k, st := range disk.Entries {
		if !gitrev.IsSHA40(st.LastReviewedSHA) {
			return nil, fmt.Errorf("corrupt PR state store entry %q: invalid last_reviewed_sha", k)
		}
		if st.LastMergeBaseSHA != "" && !gitrev.IsSHA40(st.LastMergeBaseSHA) {
			return nil, fmt.Errorf("corrupt PR state store entry %q: invalid last_merge_base_sha", k)
		}
		s.entries[k] = st
	}
	return s, nil
}

// Get returns the persisted state for key.
func (s *FilePRStateStore) Get(_ context.Context, key PRKey) (PRState, bool, error) {
	if !key.valid() {
		return PRState{}, false, nil
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	st, ok := s.entries[key.String()]
	return st, ok, nil
}

// Put validates state and atomically persists it to disk.
func (s *FilePRStateStore) Put(_ context.Context, key PRKey, state PRState) error {
	if err := validatePRStateWrite(key, state); err != nil {
		return err
	}
	if state.UpdatedAt.IsZero() {
		state.UpdatedAt = time.Now().UTC()
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	k := key.String()
	prev, hadPrev := s.entries[k]
	s.entries[k] = state
	if err := s.flushLocked(); err != nil {
		if hadPrev {
			s.entries[k] = prev
		} else {
			delete(s.entries, k)
		}
		return err
	}
	return nil
}

// Delete removes key and atomically persists the updated state to disk.
func (s *FilePRStateStore) Delete(_ context.Context, key PRKey) error {
	if !key.valid() {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	k := key.String()
	prev, hadPrev := s.entries[k]
	if !hadPrev {
		return nil
	}
	delete(s.entries, k)
	if err := s.flushLocked(); err != nil {
		s.entries[k] = prev
		return err
	}
	return nil
}

func (s *FilePRStateStore) flushLocked() error {
	payload := filePRStateDisk{
		Schema:  prStateSchemaVersion,
		Entries: s.entries,
	}
	data, err := json.MarshalIndent(payload, "", "  ")
	if err != nil {
		return fmt.Errorf("encode PR state store: %w", err)
	}
	data = append(data, '\n')

	dir := filepath.Dir(s.path)
	tmp, err := os.CreateTemp(dir, filepath.Base(s.path)+".tmp*")
	if err != nil {
		return fmt.Errorf("create temp PR state file: %w", err)
	}
	tmpName := tmp.Name()
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return fmt.Errorf("chmod temp PR state file: %w", err)
	}
	_, werr := tmp.Write(data)
	serr := tmp.Sync()
	cerr := tmp.Close()
	if err := errors.Join(werr, serr, cerr); err != nil {
		_ = os.Remove(tmpName)
		return fmt.Errorf("write temp PR state file: %w", err)
	}
	if err := os.Rename(tmpName, s.path); err != nil {
		_ = os.Remove(tmpName)
		return fmt.Errorf("replace PR state file: %w", err)
	}
	return nil
}
