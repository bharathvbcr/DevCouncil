package modelrouter

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestRoutingPolicyFlexAndBatchSelection(t *testing.T) {
	policy := RoutingPolicy{
		FlexModelID:                "anthropic.claude-sonnet-4-20250514-v1:0",
		BatchModelID:               "anthropic.claude-sonnet-4-20250514-v1:0",
		EnterpriseFlexModelID:      "anthropic.claude-opus-4-20250514-v1:0",
		BatchDiffBytesThreshold:    32 * 1024,
		BatchChangedFilesThreshold: 15,
	}

	// Interactive slash command -> ALWAYS flex even for huge diff.
	dec := policy.Decide(RouteInput{
		Trigger:      TriggerSlashReview,
		DiffBytes:    500 * 1024,
		ChangedFiles: 100,
		Plan:         "pro",
	})
	if dec.Tier != TierFlex || dec.ServiceTier != "flex" {
		t.Fatalf("expected interactive /review to route to flex, got %+v", dec)
	}

	// Enterprise interactive /ask -> flex with enterprise model.
	decEnt := policy.Decide(RouteInput{
		Trigger: TriggerSlashAsk,
		Plan:    "enterprise",
	})
	if decEnt.Tier != TierFlex || decEnt.ModelID != "anthropic.claude-opus-4-20250514-v1:0" {
		t.Fatalf("expected enterprise /ask to route to flex opus model, got %+v", decEnt)
	}

	// Large automated PR review -> batch tier.
	decLarge := policy.Decide(RouteInput{
		Trigger:      TriggerAutomatedPR,
		DiffBytes:    128 * 1024,
		ChangedFiles: 5,
		Plan:         "team",
	})
	if decLarge.Tier != TierBatch || decLarge.ServiceTier != "batch" {
		t.Fatalf("expected large automated PR to route to batch, got %+v", decLarge)
	}

	// Automated PR with many changed files -> batch tier.
	decFiles := policy.Decide(RouteInput{
		Trigger:      TriggerAutomatedPR,
		DiffBytes:    1024,
		ChangedFiles: 25,
		Plan:         "public",
	})
	if decFiles.Tier != TierBatch {
		t.Fatalf("expected high-file-count automated PR to route to batch, got %+v", decFiles)
	}

	// Small automated PR -> flex tier.
	decSmall := policy.Decide(RouteInput{
		Trigger:      TriggerAutomatedPR,
		DiffBytes:    4096,
		ChangedFiles: 2,
		Plan:         "public",
	})
	if decSmall.Tier != TierFlex {
		t.Fatalf("expected small automated PR to route to flex, got %+v", decSmall)
	}
}

func TestSignRequestV4ProducesValidAuthHeaders(t *testing.T) {
	req, err := http.NewRequest(http.MethodPost, "https://bedrock-runtime.us-east-1.amazonaws.com/model/anthropic.claude-sonnet-4-20250514-v1:0/converse", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Content-Type", "application/json")
	payload := []byte(`{"messages":[]}`)
	fixedTime := time.Date(2026, 12, 12, 15, 0, 0, 0, time.UTC)

	err = SignRequestV4(req, payload, AWSCredentials{
		AccessKeyID:     "AKIAIOSFODNN7EXAMPLE",
		SecretAccessKey: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
		SessionToken:    "FwoGZXIvYXdzEBY",
	}, "us-east-1", BedrockSigningService, fixedTime)
	if err != nil {
		t.Fatalf("SignRequestV4: %v", err)
	}

	auth := req.Header.Get("Authorization")
	if !strings.HasPrefix(auth, "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20261212/us-east-1/bedrock/aws4_request, SignedHeaders=") {
		t.Fatalf("unexpected Authorization header: %q", auth)
	}
	if !strings.Contains(auth, "x-amz-security-token") {
		t.Fatalf("expected x-amz-security-token in SignedHeaders: %q", auth)
	}
	if req.Header.Get("X-Amz-Date") != "20261212T150000Z" {
		t.Fatalf("unexpected X-Amz-Date: %q", req.Header.Get("X-Amz-Date"))
	}
	if req.Header.Get("X-Amz-Content-Sha256") == "" {
		t.Fatal("missing X-Amz-Content-Sha256")
	}
}

func TestBedrockClientDispatchesFlexAndBatchWithSigV4(t *testing.T) {
	var lastPath string
	var lastAuth string
	var lastBody []byte

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		lastPath = r.URL.Path
		lastAuth = r.Header.Get("Authorization")
		var err error
		lastBody, err = io.ReadAll(r.Body)
		if err != nil {
			t.Errorf("read body: %v", err)
		}
		if r.URL.Path == "/model-invocation-job" {
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"jobArn":"arn:aws:bedrock:us-east-1:123456789012:model-invocation-job/abc123"}`))
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"output":{"message":{"content":[{"text":"{\"summary\":\"ok\",\"suggestions\":[]}"}]}},"usage":{"inputTokens":120,"outputTokens":45}}`))
	}))
	defer srv.Close()

	client := &BedrockClient{
		Region:          "us-east-1",
		RuntimeEndpoint: srv.URL,
		Credentials: AWSCredentials{
			AccessKeyID:     "AKIAEXAMPLE",
			SecretAccessKey: "SECRETEXAMPLE",
		},
		Policy: RoutingPolicy{
			FlexModelID:             "anthropic.claude-sonnet-4-20250514-v1:0",
			BatchModelID:            "anthropic.claude-sonnet-4-20250514-v1:0",
			BatchDiffBytesThreshold: 1024,
		},
		Now: func() time.Time { return time.Date(2026, 12, 12, 15, 0, 0, 0, time.UTC) },
	}

	// 1. Interactive slash command -> flex Converse.
	flexResp, err := client.Invoke(context.Background(), InvokeRequest{
		Route: RouteInput{
			Trigger:   TriggerSlashAsk,
			DiffBytes: 4096,
			Persona:   "ask",
		},
		SystemPrompt: "You are a reviewer.",
		UserPrompt:   "Explain the lock ordering.",
	})
	if err != nil {
		t.Fatalf("flex Invoke: %v", err)
	}
	if flexResp.Tier != TierFlex || flexResp.InputTokens != 120 || flexResp.OutputTokens != 45 {
		t.Fatalf("unexpected flex response: %+v", flexResp)
	}
	if !strings.HasPrefix(lastAuth, "AWS4-HMAC-SHA256 ") {
		t.Fatalf("expected SigV4 Authorization header, got %q", lastAuth)
	}
	var flexPayload map[string]any
	if err := json.Unmarshal(lastBody, &flexPayload); err != nil {
		t.Fatalf("unmarshal flex body: %v", err)
	}
	tierObj, _ := flexPayload["serviceTier"].(map[string]any)
	if tierObj["type"] != "flex" {
		t.Fatalf("expected serviceTier.type=flex, got %+v", flexPayload["serviceTier"])
	}

	// 1b. Large automated PR without async batch S3 config -> Converse fallback uses valid serviceTier.type=flex.
	fallbackResp, err := client.Invoke(context.Background(), InvokeRequest{
		Route: RouteInput{
			Trigger:   TriggerAutomatedPR,
			DiffBytes: 8192,
			Persona:   "architecture",
		},
		UserPrompt: "Review architecture without S3 batch config.",
	})
	if err != nil {
		t.Fatalf("batch fallback Invoke: %v", err)
	}
	if fallbackResp.Tier != TierBatch {
		t.Fatalf("expected TierBatch decision on fallback, got %+v", fallbackResp)
	}
	var fallbackPayload map[string]any
	if err := json.Unmarshal(lastBody, &fallbackPayload); err != nil {
		t.Fatalf("unmarshal fallback body: %v", err)
	}
	fallbackTierObj, _ := fallbackPayload["serviceTier"].(map[string]any)
	if fallbackTierObj["type"] != "flex" {
		t.Fatalf("expected Converse fallback serviceTier.type=flex, got %+v", fallbackPayload["serviceTier"])
	}

	// 2. Large automated PR with async batch S3 config -> POST /model-invocation-job.
	client.Batch = BatchConfig{
		ControlEndpoint: srv.URL,
		RoleARN:         "arn:aws:iam::123456789012:role/BedrockBatchRole",
		InputS3URI:      "s3://devcouncil-batch/input.jsonl",
		OutputS3URI:     "s3://devcouncil-batch/output/",
	}
	batchResp, err := client.Invoke(context.Background(), InvokeRequest{
		Route: RouteInput{
			Trigger:   TriggerAutomatedPR,
			DiffBytes: 8192,
			Persona:   "architecture",
		},
		UserPrompt: "Review architecture.",
	})
	if err != nil {
		t.Fatalf("batch Invoke: %v", err)
	}
	if batchResp.Tier != TierBatch || batchResp.BatchJobARN == "" {
		t.Fatalf("unexpected batch response: %+v", batchResp)
	}
	if lastPath != "/model-invocation-job" {
		t.Fatalf("expected POST /model-invocation-job, got %q", lastPath)
	}
	if !strings.HasPrefix(lastAuth, "AWS4-HMAC-SHA256 ") {
		t.Fatalf("expected SigV4 Authorization header on batch job, got %q", lastAuth)
	}
}
