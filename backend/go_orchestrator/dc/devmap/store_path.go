package devmap

import (
	"path/filepath"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

// StoreRelPath is the canonical relative path of the DevMap SQLite store
// within the resolved DevMap state directory.
const StoreRelPath = "codeintel/devmap.sqlite"

// StorePath returns the canonical DevMap SQLite store path for root resolved
// through repomap.StateDir(root) ($DEVMAP_HOME > .devmap > .devcouncil).
func StorePath(root string) string {
	return filepath.Join(repomap.StateDir(root), filepath.FromSlash(StoreRelPath))
}
