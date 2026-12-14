//go:build windows

package components

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// ActivateRelease switches <prefix>/current to <prefix>/releases/<releaseID>
// using a Windows NTFS directory junction (mklink /J), which works without
// administrator privileges, swapped into place with rollback on failure.
func ActivateRelease(prefix, releaseID string) error {
	absPrefix, err := filepath.Abs(prefix)
	if err != nil {
		return fmt.Errorf("resolve prefix %s: %w", prefix, err)
	}
	targetDir := ReleaseDir(absPrefix, releaseID)
	if info, err := os.Stat(filepath.Join(targetDir, "bin")); err != nil || !info.IsDir() {
		return fmt.Errorf("cannot activate release %s: missing bin directory", releaseID)
	}
	linkPath := CurrentLink(absPrefix)
	stamp := strconv.FormatInt(time.Now().UnixNano(), 10) + "-" + strconv.Itoa(os.Getpid())
	tmpLink := filepath.Join(absPrefix, ".current.tmp-"+stamp)
	_ = os.Remove(tmpLink)

	if err := createWindowsJunction(tmpLink, targetDir); err != nil {
		return fmt.Errorf("create directory junction %s -> %s: %w", tmpLink, targetDir, err)
	}

	var backup string
	if info, err := os.Lstat(linkPath); err == nil {
		if info.Mode()&os.ModeSymlink == 0 && info.Mode()&os.ModeIrregular == 0 && info.IsDir() {
			_ = os.Remove(tmpLink)
			return fmt.Errorf("refusing to replace %s: it is a regular directory, not a junction", linkPath)
		}
		backup = filepath.Join(absPrefix, ".current.prev-"+stamp)
		if err := os.Rename(linkPath, backup); err != nil {
			_ = os.Remove(tmpLink)
			return fmt.Errorf("move previous %s aside: %w", linkPath, err)
		}
	}

	if err := os.Rename(tmpLink, linkPath); err != nil {
		_ = os.Remove(tmpLink)
		if backup != "" {
			_ = os.Rename(backup, linkPath)
		}
		return fmt.Errorf("activate %s -> %s: %w", linkPath, targetDir, err)
	}
	if backup != "" {
		_ = os.Remove(backup)
	}
	return nil
}

func createWindowsJunction(linkPath, targetDir string) error {
	ctx, cancel := context.WithTimeout(console.Context(), 30*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, "cmd", "/C", "mklink", "/J", linkPath, targetDir)
	proc.ConfigureGroup(cmd)
	var out proc.CappedBuffer
	out.Limit = 64 << 10
	cmd.Stdout = &out
	cmd.Stderr = &out
	cmd.WaitDelay = 2 * time.Second
	runErr, timedOut := proc.RunBoundedWithCleanup(ctx, cmd.Run)
	if timedOut {
		return fmt.Errorf("mklink /J timed out")
	}
	if runErr != nil {
		return fmt.Errorf("mklink /J failed: %w: %s", runErr, strings.TrimSpace(out.String()))
	}
	return nil
}
