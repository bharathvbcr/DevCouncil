package modelrouter

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"
)

const (
	defaultBedrockTimeout = 60 * time.Second
	maxBedrockRespBytes   = 4 << 20 // 4 MiB
)

// BatchConfig optionally enables asynchronous AWS Bedrock Batch Inference job
// submission (`POST /model-invocation-job`) when S3 URIs and an IAM role ARN
// are configured. When unset, batch-tiered requests dispatch via SigV4-signed
// Converse with `serviceTier: {"type": "batch"}`.
type BatchConfig struct {
	ControlEndpoint string // optional override for https://bedrock.<region>.amazonaws.com
	RoleARN         string
	InputS3URI      string
	OutputS3URI     string
}

// BedrockClient is a pure-Go AWS Bedrock client implementing Router with SigV4 signing.
type BedrockClient struct {
	Region          string
	Credentials     AWSCredentials
	RuntimeEndpoint string // optional override for https://bedrock-runtime.<region>.amazonaws.com
	Batch           BatchConfig
	Policy          RoutingPolicy
	HTTPClient      *http.Client
	Now             func() time.Time
}

// Route returns the routing decision for the given input.
func (c *BedrockClient) Route(in RouteInput) RouteDecision {
	return c.Policy.Decide(in)
}

func (c *BedrockClient) runtimeBaseURL() (string, error) {
	if base := strings.TrimRight(strings.TrimSpace(c.RuntimeEndpoint), "/"); base != "" {
		return base, nil
	}
	region := strings.TrimSpace(c.Region)
	if region == "" {
		return "", errors.New("bedrock: AWS region is required")
	}
	return fmt.Sprintf("https://bedrock-runtime.%s.amazonaws.com", region), nil
}

func (c *BedrockClient) controlBaseURL() (string, error) {
	if base := strings.TrimRight(strings.TrimSpace(c.Batch.ControlEndpoint), "/"); base != "" {
		return base, nil
	}
	region := strings.TrimSpace(c.Region)
	if region == "" {
		return "", errors.New("bedrock: AWS region is required")
	}
	return fmt.Sprintf("https://bedrock.%s.amazonaws.com", region), nil
}

func (c *BedrockClient) httpClient() *http.Client {
	if c.HTTPClient != nil {
		return c.HTTPClient
	}
	return &http.Client{Timeout: defaultBedrockTimeout}
}

func (c *BedrockClient) now() time.Time {
	if c.Now != nil {
		return c.Now()
	}
	return time.Now()
}

// Invoke routes req to AWS Bedrock flex or batch inference using pure-Go SigV4 signing.
func (c *BedrockClient) Invoke(ctx context.Context, req InvokeRequest) (InvokeResponse, error) {
	decision := c.Route(req.Route)
	if decision.Tier == TierBatch && c.hasAsyncBatchConfig() {
		return c.invokeBatchJob(ctx, decision, req)
	}
	return c.invokeConverse(ctx, decision, req)
}

func (c *BedrockClient) hasAsyncBatchConfig() bool {
	return strings.TrimSpace(c.Batch.RoleARN) != "" &&
		strings.TrimSpace(c.Batch.InputS3URI) != "" &&
		strings.TrimSpace(c.Batch.OutputS3URI) != ""
}

type converseRequest struct {
	System          []converseSystemBlock `json:"system,omitempty"`
	Messages        []converseMessage     `json:"messages"`
	InferenceConfig *converseInferenceCfg `json:"inferenceConfig,omitempty"`
	ServiceTier     *converseServiceTier  `json:"serviceTier,omitempty"`
}

type converseSystemBlock struct {
	Text string `json:"text"`
}

type converseMessage struct {
	Role    string                 `json:"role"`
	Content []converseContentBlock `json:"content"`
}

type converseContentBlock struct {
	Text string `json:"text"`
}

type converseInferenceCfg struct {
	MaxTokens   int     `json:"maxTokens,omitempty"`
	Temperature float64 `json:"temperature,omitempty"`
}

type converseServiceTier struct {
	Type string `json:"type"`
}

type converseResponse struct {
	Output struct {
		Message struct {
			Content []struct {
				Text string `json:"text"`
			} `json:"content"`
		} `json:"message"`
	} `json:"output"`
	Usage struct {
		InputTokens  int `json:"inputTokens"`
		OutputTokens int `json:"outputTokens"`
	} `json:"usage"`
}

func (c *BedrockClient) invokeConverse(ctx context.Context, decision RouteDecision, req InvokeRequest) (InvokeResponse, error) {
	base, err := c.runtimeBaseURL()
	if err != nil {
		return InvokeResponse{}, err
	}
	maxTokens := req.MaxTokens
	if maxTokens <= 0 {
		maxTokens = 2048
	}
	serviceTier := decision.ServiceTier
	if serviceTier == "" || serviceTier == string(TierBatch) {
		serviceTier = string(TierFlex)
	}
	bodyObj := converseRequest{
		Messages: []converseMessage{
			{
				Role:    "user",
				Content: []converseContentBlock{{Text: req.UserPrompt}},
			},
		},
		InferenceConfig: &converseInferenceCfg{
			MaxTokens:   maxTokens,
			Temperature: req.Temperature,
		},
		ServiceTier: &converseServiceTier{
			Type: serviceTier,
		},
	}
	if strings.TrimSpace(req.SystemPrompt) != "" {
		bodyObj.System = []converseSystemBlock{{Text: req.SystemPrompt}}
	}
	payload, err := json.Marshal(bodyObj)
	if err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock: marshal converse request: %w", err)
	}

	endpoint := fmt.Sprintf("%s/model/%s/converse", base, url.PathEscape(decision.ModelID))
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock: build request: %w", err)
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set("X-DevCouncil-Inference-Tier", string(decision.Tier))

	if err := SignRequestV4(httpReq, payload, c.Credentials, c.Region, BedrockSigningService, c.now()); err != nil {
		return InvokeResponse{}, err
	}

	resp, err := c.httpClient().Do(httpReq)
	if err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock converse request failed: %w", err)
	}
	defer resp.Body.Close()

	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, maxBedrockRespBytes))
	if err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock converse read response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return InvokeResponse{}, fmt.Errorf("bedrock converse failed (HTTP %d)", resp.StatusCode)
	}

	var parsed converseResponse
	if err := json.Unmarshal(respBytes, &parsed); err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock converse decode response: %w", err)
	}
	var textParts []string
	for _, blk := range parsed.Output.Message.Content {
		if blk.Text != "" {
			textParts = append(textParts, blk.Text)
		}
	}
	return InvokeResponse{
		Text:         strings.Join(textParts, "\n"),
		ModelID:      decision.ModelID,
		Tier:         decision.Tier,
		InputTokens:  parsed.Usage.InputTokens,
		OutputTokens: parsed.Usage.OutputTokens,
	}, nil
}

func (c *BedrockClient) invokeBatchJob(ctx context.Context, decision RouteDecision, req InvokeRequest) (InvokeResponse, error) {
	base, err := c.controlBaseURL()
	if err != nil {
		return InvokeResponse{}, err
	}
	jobName := fmt.Sprintf("devcouncil-pr-%s-%d", sanitizeJobToken(req.Route.Persona), c.now().UTC().Unix())
	payloadObj := map[string]any{
		"jobName": jobName,
		"modelId": decision.ModelID,
		"roleArn": strings.TrimSpace(c.Batch.RoleARN),
		"inputDataConfig": map[string]any{
			"s3InputDataConfig": map[string]string{
				"s3Uri": strings.TrimSpace(c.Batch.InputS3URI),
			},
		},
		"outputDataConfig": map[string]any{
			"s3OutputDataConfig": map[string]string{
				"s3Uri": strings.TrimSpace(c.Batch.OutputS3URI),
			},
		},
	}
	payload, err := json.Marshal(payloadObj)
	if err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock: marshal batch job request: %w", err)
	}

	endpoint := base + "/model-invocation-job"
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock: build batch request: %w", err)
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")

	if err := SignRequestV4(httpReq, payload, c.Credentials, c.Region, BedrockSigningService, c.now()); err != nil {
		return InvokeResponse{}, err
	}

	resp, err := c.httpClient().Do(httpReq)
	if err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock batch job request failed: %w", err)
	}
	defer resp.Body.Close()

	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, maxBedrockRespBytes))
	if err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock batch job read response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return InvokeResponse{}, fmt.Errorf("bedrock batch job failed (HTTP %d)", resp.StatusCode)
	}

	var parsed struct {
		JobArn string `json:"jobArn"`
		Text   string `json:"text"`
	}
	if err := json.Unmarshal(respBytes, &parsed); err != nil {
		return InvokeResponse{}, fmt.Errorf("bedrock batch job decode response: %w", err)
	}
	return InvokeResponse{
		Text:        parsed.Text,
		ModelID:     decision.ModelID,
		Tier:        TierBatch,
		BatchJobARN: parsed.JobArn,
	}, nil
}

func sanitizeJobToken(s string) string {
	var b strings.Builder
	for i := 0; i < len(s) && b.Len() < 24; i++ {
		c := s[i]
		if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '-' {
			b.WriteByte(c)
		}
	}
	if b.Len() == 0 {
		return "review"
	}
	return b.String()
}
