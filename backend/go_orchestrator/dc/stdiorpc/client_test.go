package stdiorpc

import (
	"bufio"
	"bytes"
	"errors"
	"strings"
	"testing"
)

func TestFrameWriteAndReadRoundTrip(t *testing.T) {
	var buf bytes.Buffer
	payload := []byte("{\"method\":\"echo\",\"args\":[\"line1\\nline2\"]}")
	if err := WriteFrame(&buf, 1, "REQ", payload); err != nil {
		t.Fatalf("WriteFrame: %v", err)
	}
	hdr, got, err := ReadFrame(bufio.NewReader(&buf), 1024)
	if err != nil {
		t.Fatalf("ReadFrame: %v", err)
	}
	if hdr.Version != 1 || hdr.Kind != "REQ" {
		t.Fatalf("unexpected header: %+v", hdr)
	}
	if !bytes.Equal(got, payload) {
		t.Fatalf("payload mismatch: got %q want %q", got, payload)
	}
}

func TestReadFrameRefusesOversizedPayload(t *testing.T) {
	raw := "DC-RPC/1 OK\n99999999\n"
	_, _, err := ReadFrame(bufio.NewReader(strings.NewReader(raw)), 1024)
	if !errors.Is(err, ErrFrameOverflow) {
		t.Fatalf("expected ErrFrameOverflow, got %v", err)
	}
}

func TestReadFrameRefusesOversizedHeader(t *testing.T) {
	raw := "DC-RPC/1 " + strings.Repeat("A", MaxHeaderBytes+10) + "\n0\n"
	_, _, err := ReadFrame(bufio.NewReader(strings.NewReader(raw)), 1024)
	if err == nil || !strings.Contains(err.Error(), "exceeded") {
		t.Fatalf("expected header cap error, got %v", err)
	}
}

func TestParseErrorFrameDecodesVersionMismatch(t *testing.T) {
	payload := []byte(`{"ok":false,"status":"error","code":"unsupported_version","error":"unsupported stdio-rpc version 99","supported_versions":[1],"requested_version":99}`)
	err := parseErrorFrame(payload, 99)
	var mismatch *VersionMismatchError
	if !errors.As(err, &mismatch) {
		t.Fatalf("expected VersionMismatchError, got %T (%v)", err, err)
	}
	if mismatch.RequestedVersion != 99 {
		t.Fatalf("want RequestedVersion=99, got %d", mismatch.RequestedVersion)
	}
	if len(mismatch.SupportedVersions) != 1 || mismatch.SupportedVersions[0] != 1 {
		t.Fatalf("want SupportedVersions=[1], got %v", mismatch.SupportedVersions)
	}
}
