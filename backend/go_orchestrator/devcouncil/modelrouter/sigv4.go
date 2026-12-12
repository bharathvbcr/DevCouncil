// Package modelrouter implements a pure-Go AWS Bedrock model router with
// AWS Signature Version 4 (SigV4) request signing and cost-tiered inference
// selection (flex for interactive commands, batch for large automated reviews).
package modelrouter

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"sort"
	"strings"
	"time"
)

const (
	// BedrockSigningService is the AWS SigV4 service name for Bedrock Runtime
	// and Bedrock control-plane endpoints.
	BedrockSigningService = "bedrock"
	sigV4Algorithm        = "AWS4-HMAC-SHA256"
	amzDateFormat         = "20060102T150405Z"
	amzShortDateFormat    = "20060102"
)

// AWSCredentials holds static or temporary STS credentials for SigV4 signing.
type AWSCredentials struct {
	AccessKeyID     string
	SecretAccessKey string
	SessionToken    string
}

// SignRequestV4 signs an outbound HTTP request using AWS Signature Version 4
// (AWS4-HMAC-SHA256) using only the Go standard library.
func SignRequestV4(req *http.Request, payload []byte, creds AWSCredentials, region, service string, now time.Time) error {
	if req == nil || req.URL == nil {
		return errors.New("sigv4: request and URL are required")
	}
	accessKey := strings.TrimSpace(creds.AccessKeyID)
	secretKey := strings.TrimSpace(creds.SecretAccessKey)
	if accessKey == "" || secretKey == "" {
		return errors.New("sigv4: AWS access key ID and secret access key are required")
	}
	region = strings.TrimSpace(region)
	if region == "" {
		return errors.New("sigv4: AWS region is required")
	}
	service = strings.TrimSpace(service)
	if service == "" {
		service = BedrockSigningService
	}

	utcNow := now.UTC()
	amzDate := utcNow.Format(amzDateFormat)
	dateStamp := utcNow.Format(amzShortDateFormat)

	payloadHash := sha256Hex(payload)
	req.Header.Set("X-Amz-Date", amzDate)
	req.Header.Set("X-Amz-Content-Sha256", payloadHash)
	if tok := strings.TrimSpace(creds.SessionToken); tok != "" {
		req.Header.Set("X-Amz-Security-Token", tok)
	}

	host := req.Host
	if host == "" {
		host = req.URL.Host
	}
	req.Host = host

	canonicalURI := canonicalizeURI(req.URL)
	canonicalQuery := canonicalizeQuery(req.URL.Query())
	canonicalHeaders, signedHeaders := canonicalizeHeaders(req, host)

	canonicalRequest := strings.Join([]string{
		req.Method,
		canonicalURI,
		canonicalQuery,
		canonicalHeaders,
		signedHeaders,
		payloadHash,
	}, "\n")

	credentialScope := fmt.Sprintf("%s/%s/%s/aws4_request", dateStamp, region, service)
	stringToSign := strings.Join([]string{
		sigV4Algorithm,
		amzDate,
		credentialScope,
		sha256Hex([]byte(canonicalRequest)),
	}, "\n")

	signingKey := deriveSigningKey(secretKey, dateStamp, region, service)
	signature := hex.EncodeToString(hmacSHA256(signingKey, []byte(stringToSign)))

	authHeader := fmt.Sprintf("%s Credential=%s/%s, SignedHeaders=%s, Signature=%s",
		sigV4Algorithm, accessKey, credentialScope, signedHeaders, signature)
	req.Header.Set("Authorization", authHeader)
	return nil
}

func deriveSigningKey(secretKey, dateStamp, region, service string) []byte {
	kDate := hmacSHA256([]byte("AWS4"+secretKey), []byte(dateStamp))
	kRegion := hmacSHA256(kDate, []byte(region))
	kService := hmacSHA256(kRegion, []byte(service))
	return hmacSHA256(kService, []byte("aws4_request"))
}

func hmacSHA256(key, data []byte) []byte {
	mac := hmac.New(sha256.New, key)
	_, _ = mac.Write(data)
	return mac.Sum(nil)
}

func sha256Hex(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func canonicalizeURI(u *url.URL) string {
	path := u.EscapedPath()
	if path == "" {
		return "/"
	}
	// AWS SigV4 requires double-encoding of non-S3 URI path segments where
	// reserved characters like ':' appear in Bedrock model IDs.
	segments := strings.Split(path, "/")
	for i, seg := range segments {
		if seg == "" {
			continue
		}
		unescaped, err := url.PathUnescape(seg)
		if err != nil {
			unescaped = seg
		}
		// Double-encode per SigV4 spec (except '/')
		segments[i] = awsURIEncode(awsURIEncode(unescaped))
	}
	return strings.Join(segments, "/")
}

func awsURIEncode(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); i++ {
		c := s[i]
		if (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') ||
			c == '-' || c == '_' || c == '.' || c == '~' {
			b.WriteByte(c)
		} else {
			fmt.Fprintf(&b, "%%%02X", c)
		}
	}
	return b.String()
}

func canonicalizeQuery(values url.Values) string {
	if len(values) == 0 {
		return ""
	}
	type kv struct{ k, v string }
	var pairs []kv
	for k, vs := range values {
		ek := awsURIEncode(k)
		for _, v := range vs {
			pairs = append(pairs, kv{k: ek, v: awsURIEncode(v)})
		}
	}
	sort.Slice(pairs, func(i, j int) bool {
		if pairs[i].k != pairs[j].k {
			return pairs[i].k < pairs[j].k
		}
		return pairs[i].v < pairs[j].v
	})
	parts := make([]string, len(pairs))
	for i, p := range pairs {
		parts[i] = p.k + "=" + p.v
	}
	return strings.Join(parts, "&")
}

func canonicalizeHeaders(req *http.Request, host string) (string, string) {
	headerMap := map[string][]string{
		"host": {strings.TrimSpace(host)},
	}
	for k, vs := range req.Header {
		lk := strings.ToLower(strings.TrimSpace(k))
		if lk == "" || lk == "authorization" || lk == "user-agent" {
			continue
		}
		for _, v := range vs {
			headerMap[lk] = append(headerMap[lk], collapseWhitespace(v))
		}
	}
	keys := make([]string, 0, len(headerMap))
	for k := range headerMap {
		keys = append(keys, k)
	}
	sort.Strings(keys)

	var canon strings.Builder
	for _, k := range keys {
		canon.WriteString(k)
		canon.WriteByte(':')
		canon.WriteString(strings.Join(headerMap[k], ","))
		canon.WriteByte('\n')
	}
	return canon.String(), strings.Join(keys, ";")
}

func collapseWhitespace(s string) string {
	s = strings.TrimSpace(s)
	var b strings.Builder
	b.Grow(len(s))
	inSpace := false
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c == ' ' || c == '\t' {
			if !inSpace {
				b.WriteByte(' ')
				inSpace = true
			}
			continue
		}
		inSpace = false
		b.WriteByte(c)
	}
	return b.String()
}
