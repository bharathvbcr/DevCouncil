package bedrock

import (
	"context"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"hash/crc32"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/llm"
	"github.com/bharathvbcr/DevCouncil/backend/llm/transport"
)

type frameHeader struct{ name, value string }

// encodeFrameWithHeaders encodes payload with string-typed headers, the shape
// Bedrock uses for :message-type, :event-type and :exception-type.
func encodeFrameWithHeaders(headers []frameHeader, payload []byte) []byte {
	var hb []byte
	for _, h := range headers {
		hb = append(hb, byte(len(h.name)))
		hb = append(hb, h.name...)
		hb = append(hb, 7)
		var l [2]byte
		binary.BigEndian.PutUint16(l[:], uint16(len(h.value)))
		hb = append(hb, l[:]...)
		hb = append(hb, h.value...)
	}
	totalLen := uint32(12 + len(hb) + len(payload) + 4)
	buf := make([]byte, 12, totalLen)
	binary.BigEndian.PutUint32(buf[0:4], totalLen)
	binary.BigEndian.PutUint32(buf[4:8], uint32(len(hb)))
	binary.BigEndian.PutUint32(buf[8:12], crc32.ChecksumIEEE(buf[0:8]))
	buf = append(buf, hb...)
	buf = append(buf, payload...)
	var crc [4]byte
	binary.BigEndian.PutUint32(crc[:], crc32.ChecksumIEEE(buf))
	return append(buf, crc[:]...)
}

func chunkFrame(t *testing.T, event string) []byte {
	t.Helper()
	env, err := json.Marshal(map[string]string{"bytes": base64.StdEncoding.EncodeToString([]byte(event))})
	if err != nil {
		t.Fatal(err)
	}
	return encodeFrameWithHeaders([]frameHeader{
		{":message-type", "event"},
		{":event-type", "chunk"},
		{":content-type", "application/json"},
	}, env)
}

func streamFrames(t *testing.T, frames ...[]byte) llm.Stream {
	t.Helper()
	stream, err := frameAdapter(t, frames...).Stream(context.Background(), testRequest())
	if err != nil {
		t.Fatalf("Stream failed: %v", err)
	}
	t.Cleanup(func() { _ = stream.Close() })
	return stream
}

func testRequest() llm.Request {
	return llm.Request{
		Model: DefaultModel,
		Messages: []llm.Message{
			{Role: llm.RoleUser, Content: []llm.ContentBlock{llm.TextBlock{Text: "hi"}}},
		},
	}
}

// frameAdapter returns an adapter whose endpoint answers every request with
// frames and then ends the body.
func frameAdapter(t *testing.T, frames ...[]byte) *Adapter {
	t.Helper()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/vnd.amazon.eventstream")
		for _, f := range frames {
			_, _ = w.Write(f)
		}
	}))
	t.Cleanup(srv.Close)
	return New(Config{
		Region:          "us-east-1",
		Endpoint:        srv.URL,
		AccessKeyID:     "AKIAEXAMPLE",
		SecretAccessKey: "secret-example-key",
		HTTPClient:      srv.Client(),
	}, nil)
}

// drain reads until Next returns an error and returns that error.
func drain(t *testing.T, stream llm.Stream) error {
	t.Helper()
	for i := 0; i < 100; i++ {
		if _, err := stream.Next(); err != nil {
			return err
		}
	}
	t.Fatal("stream never ended")
	return nil
}

func TestEventStreamExceptionFrameIsReturned(t *testing.T) {
	stream := streamFrames(t,
		chunkFrame(t, `{"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}`),
		chunkFrame(t, `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}`),
		encodeFrameWithHeaders([]frameHeader{
			{":message-type", "exception"},
			{":exception-type", "modelStreamErrorException"},
			{":content-type", "application/json"},
		}, []byte(`{"message":"the model stream failed upstream"}`)),
	)
	err := drain(t, stream)
	if errors.Is(err, io.EOF) {
		t.Fatalf("Next returned io.EOF after an exception frame; want the exception")
	}
	if !strings.Contains(err.Error(), "modelStreamErrorException") || !strings.Contains(err.Error(), "the model stream failed upstream") {
		t.Fatalf("Next error = %v, want it to name the exception type and message", err)
	}
	var te *transport.Error
	if !errors.As(err, &te) || !te.InStream() {
		t.Fatalf("Next error = %#v, want an in-stream *transport.Error", err)
	}
	if _, rerr := stream.Response(); rerr == nil {
		t.Fatal("Response succeeded after an exception frame; want the exception")
	}
}

func TestEventStreamErrorMessageTypeIsReturned(t *testing.T) {
	stream := streamFrames(t,
		chunkFrame(t, `{"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}`),
		encodeFrameWithHeaders([]frameHeader{
			{":message-type", "error"},
			{":error-code", "InternalFailure"},
			{":error-message", "something broke"},
		}, nil),
	)
	err := drain(t, stream)
	if errors.Is(err, io.EOF) || !strings.Contains(err.Error(), "InternalFailure") || !strings.Contains(err.Error(), "something broke") {
		t.Fatalf("Next error = %v, want the error frame's code and message", err)
	}
	if _, rerr := stream.Response(); rerr == nil {
		t.Fatal("Response succeeded after an error frame; want the error")
	}
}

func TestEventStreamChunkFramesWithHeadersStillDecode(t *testing.T) {
	stream := streamFrames(t,
		chunkFrame(t, `{"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":0}}}`),
		chunkFrame(t, `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}`),
		chunkFrame(t, `{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}`),
		chunkFrame(t, `{"type":"message_stop"}`),
	)
	var text strings.Builder
	for {
		ch, err := stream.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			t.Fatalf("Next failed: %v", err)
		}
		text.WriteString(ch.Text)
	}
	if text.String() != "hello" {
		t.Fatalf("text = %q, want %q", text.String(), "hello")
	}
	resp, err := stream.Response()
	if err != nil || resp.Usage.OutputTokens != 3 {
		t.Fatalf("Response = %+v, %v", resp.Usage, err)
	}
}
