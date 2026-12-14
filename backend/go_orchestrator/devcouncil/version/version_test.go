package version

import (
	"runtime/debug"
	"testing"
)

func TestBuildIDFromInfo(t *testing.T) {
	tests := []struct {
		name string
		info *debug.BuildInfo
		want string
	}{
		{
			name: "nil info",
			info: nil,
			want: "unknown",
		},
		{
			name: "no vcs settings",
			info: &debug.BuildInfo{},
			want: "unknown",
		},
		{
			name: "clean full sha truncated to 12",
			info: &debug.BuildInfo{
				Settings: []debug.BuildSetting{
					{Key: "vcs.revision", Value: "0123456789abcdef0123456789abcdef01234567"},
					{Key: "vcs.modified", Value: "false"},
				},
			},
			want: "0123456789ab",
		},
		{
			name: "dirty short sha",
			info: &debug.BuildInfo{
				Settings: []debug.BuildSetting{
					{Key: "vcs.revision", Value: "deadbeef1234"},
					{Key: "vcs.modified", Value: "true"},
				},
			},
			want: "deadbeef1234-dirty",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := buildIDFromInfo(tc.info); got != tc.want {
				t.Fatalf("buildIDFromInfo() = %q, want %q", got, tc.want)
			}
		})
	}
}

func TestBuildIDRespectsOverride(t *testing.T) {
	origRev, origDirty := buildRevision, buildDirty
	t.Cleanup(func() {
		buildRevision, buildDirty = origRev, origDirty
	})
	buildRevision = "abcdef0123456789"
	buildDirty = "true"
	if got := BuildID(); got != "abcdef012345-dirty" {
		t.Fatalf("BuildID() = %q, want %q", got, "abcdef012345-dirty")
	}
}
