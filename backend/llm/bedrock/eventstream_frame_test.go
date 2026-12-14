package bedrock

import (
	"bytes"
	"encoding/binary"
	"hash/crc32"
	"testing"
)

// craftFrame builds a frame whose prelude claims headersLen and whose CRCs are
// valid, with body as everything between the prelude and the message CRC.
func craftFrame(totalLen, headersLen uint32, body []byte) []byte {
	buf := make([]byte, 12, 12+len(body)+4)
	binary.BigEndian.PutUint32(buf[0:4], totalLen)
	binary.BigEndian.PutUint32(buf[4:8], headersLen)
	binary.BigEndian.PutUint32(buf[8:12], crc32.ChecksumIEEE(buf[0:8]))
	buf = append(buf, body...)
	var crc [4]byte
	binary.BigEndian.PutUint32(crc[:], crc32.ChecksumIEEE(buf))
	return append(buf, crc[:]...)
}

func TestReadEventStreamFrameRejectsWrappingHeaderLength(t *testing.T) {
	// 12 + 0xFFFFFFF4 wraps to 0 in uint32, so a naive bound check admits it.
	frame := craftFrame(16, 0xFFFFFFF4, nil)
	defer func() {
		if r := recover(); r != nil {
			t.Fatalf("readEventStreamFrame panicked on a wrapping header length: %v", r)
		}
	}()
	if _, err := readEventStreamFrame(bytes.NewReader(frame)); err == nil {
		t.Fatal("readEventStreamFrame accepted a header length larger than the frame")
	}
}

func FuzzReadEventStreamFrame(f *testing.F) {
	f.Add(uint32(16), uint32(0), []byte{})
	f.Add(uint32(16), uint32(0xFFFFFFF4), []byte{})
	f.Add(uint32(20), uint32(4), []byte{1, 2, 3, 4})
	f.Fuzz(func(t *testing.T, totalLen, headersLen uint32, body []byte) {
		if len(body) > 1<<12 {
			return
		}
		_, _ = readEventStreamFrame(bytes.NewReader(craftFrame(totalLen, headersLen, body)))
	})
}
