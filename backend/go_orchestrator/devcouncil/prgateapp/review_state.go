package prgateapp

import (
	"fmt"
	"sync"
)

const defaultReviewStateMaxEntries = 10_000

// ReviewStateCache is a bounded, concurrency-safe in-memory cache recording
// the last reviewed head commit SHA per pull request so subsequent synchronize
// pushes can run incremental diffs against the previously reviewed commit.
type ReviewStateCache struct {
	mu         sync.Mutex
	maxEntries int
	entries    map[string]string
	order      []string
}

// NewReviewStateCache constructs a ReviewStateCache with a bounded entry cap.
func NewReviewStateCache(maxEntries int) *ReviewStateCache {
	if maxEntries <= 0 {
		maxEntries = defaultReviewStateMaxEntries
	}
	return &ReviewStateCache{
		maxEntries: maxEntries,
		entries:    make(map[string]string),
	}
}

func reviewStateKey(repoID int64, owner, repo string, pullNumber int) string {
	return fmt.Sprintf("%d:%s/%s#%d", repoID, owner, repo, pullNumber)
}

// LastReviewedSHA returns the last reviewed head commit SHA for a PR, or "".
func (c *ReviewStateCache) LastReviewedSHA(repoID int64, owner, repo string, pullNumber int) string {
	if c == nil || pullNumber <= 0 {
		return ""
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.entries[reviewStateKey(repoID, owner, repo, pullNumber)]
}

// RecordReviewedSHA stores headSHA as the latest reviewed commit for a PR.
func (c *ReviewStateCache) RecordReviewedSHA(repoID int64, owner, repo string, pullNumber int, headSHA string) {
	if c == nil || pullNumber <= 0 || headSHA == "" {
		return
	}
	key := reviewStateKey(repoID, owner, repo, pullNumber)
	c.mu.Lock()
	defer c.mu.Unlock()
	if _, exists := c.entries[key]; !exists {
		if len(c.entries) >= c.maxEntries && len(c.order) > 0 {
			oldest := c.order[0]
			c.order = c.order[1:]
			delete(c.entries, oldest)
		}
		c.order = append(c.order, key)
	}
	c.entries[key] = headSHA
}
