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

const maxAWSResponseBytes = 16 << 20 // 16 MiB

// S3Client abstracts reading and writing Bedrock batch manifests and outputs.
type S3Client interface {
	PutObject(ctx context.Context, bucket, key string, body []byte) (string, error)
	GetObject(ctx context.Context, s3URI string) ([]byte, error)
}

// CreateBatchJobRequest is the subset of Bedrock CreateModelInvocationJob inputs.
type CreateBatchJobRequest struct {
	JobName     string
	ModelID     string
	RoleARN     string
	InputS3URI  string
	OutputS3URI string
}

// BedrockBatchClient abstracts the AWS Bedrock Control Plane batch job API.
type BedrockBatchClient interface {
	CreateModelInvocationJob(ctx context.Context, req CreateBatchJobRequest) (string, error)
	GetModelInvocationJob(ctx context.Context, jobARN string) (BatchStatus, error)
}

// FlexInvokeRequest describes a single interactive Bedrock Runtime invocation.
type FlexInvokeRequest struct {
	ModelID      string
	SystemPrompt string
	UserPrompt   string
	MaxTokens    int
}

// BedrockFlexClient abstracts the AWS Bedrock Runtime on-demand/flex lane.
type BedrockFlexClient interface {
	InvokeFlex(ctx context.Context, req FlexInvokeRequest) (string, error)
}

// HTTPS3Client is a pure-stdlib SigV4-authenticated S3 REST client.
type HTTPS3Client struct {
	Region      string
	Endpoint    string // optional custom endpoint for tests / S3-compatible stores
	Credentials AWSCredentials
	HTTPClient  *http.Client
	Now         func() time.Time
}

func (c *HTTPS3Client) httpClient() *http.Client {
	if c.HTTPClient != nil {
		return c.HTTPClient
	}
	return &http.Client{Timeout: 30 * time.Second}
}

func (c *HTTPS3Client) now() time.Time {
	if c.Now != nil {
		return c.Now()
	}
	return time.Now()
}

func (c *HTTPS3Client) objectURL(bucket, key string) string {
	cleanKey := strings.TrimLeft(key, "/")
	if base := strings.TrimRight(strings.TrimSpace(c.Endpoint), "/"); base != "" {
		return fmt.Sprintf("%s/%s/%s", base, url.PathEscape(bucket), cleanKey)
	}
	return fmt.Sprintf("https://%s.s3.%s.amazonaws.com/%s", bucket, c.Region, cleanKey)
}

// PutObject uploads body to s3://bucket/key and returns the canonical S3 URI.
func (c *HTTPS3Client) PutObject(ctx context.Context, bucket, key string, body []byte) (string, error) {
	bucket = strings.TrimSpace(bucket)
	key = strings.TrimLeft(strings.TrimSpace(key), "/")
	if bucket == "" || key == "" {
		return "", errors.New("s3 put: bucket and key are required")
	}
	endpoint := c.objectURL(bucket, key)
	req, err := http.NewRequestWithContext(ctx, http.MethodPut, endpoint, bytes.NewReader(body))
	if err != nil {
		return "", err
	}
	req.Header.Set("Content-Type", "application/jsonl")
	if err := SignV4Request(req, body, c.Credentials, c.Region, "s3", c.now()); err != nil {
		return "", err
	}
	resp, err := c.httpClient().Do(req)
	if err != nil {
		return "", fmt.Errorf("s3 put object: %w", err)
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 64<<10))
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return "", fmt.Errorf("s3 put object failed (HTTP %d)", resp.StatusCode)
	}
	return fmt.Sprintf("s3://%s/%s", bucket, key), nil
}

// GetObject downloads an S3 object addressed by `s3://bucket/key`.
func (c *HTTPS3Client) GetObject(ctx context.Context, s3URI string) ([]byte, error) {
	bucket, key, err := ParseS3URI(s3URI)
	if err != nil {
		return nil, err
	}
	endpoint := c.objectURL(bucket, key)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return nil, err
	}
	if err := SignV4Request(req, nil, c.Credentials, c.Region, "s3", c.now()); err != nil {
		return nil, err
	}
	resp, err := c.httpClient().Do(req)
	if err != nil {
		return nil, fmt.Errorf("s3 get object: %w", err)
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(io.LimitReader(resp.Body, maxAWSResponseBytes))
	if err != nil {
		return nil, fmt.Errorf("s3 read object: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, fmt.Errorf("s3 get object failed (HTTP %d)", resp.StatusCode)
	}
	return data, nil
}

// ParseS3URI splits `s3://bucket/key` into bucket and key.
func ParseS3URI(uri string) (string, string, error) {
	rest, ok := strings.CutPrefix(strings.TrimSpace(uri), "s3://")
	if !ok {
		return "", "", fmt.Errorf("invalid s3 URI %q", uri)
	}
	bucket, key, ok := strings.Cut(rest, "/")
	if !ok || bucket == "" || key == "" {
		return "", "", fmt.Errorf("invalid s3 URI %q: missing bucket or key", uri)
	}
	return bucket, key, nil
}

// HTTPBedrockBatchClient is a pure-stdlib AWS Bedrock Batch Inference client.
type HTTPBedrockBatchClient struct {
	Region      string
	Endpoint    string // optional override for httptest
	Credentials AWSCredentials
	HTTPClient  *http.Client
	Now         func() time.Time
}

func (c *HTTPBedrockBatchClient) baseURL() string {
	if base := strings.TrimRight(strings.TrimSpace(c.Endpoint), "/"); base != "" {
		return base
	}
	return fmt.Sprintf("https://bedrock.%s.amazonaws.com", c.Region)
}

func (c *HTTPBedrockBatchClient) httpClient() *http.Client {
	if c.HTTPClient != nil {
		return c.HTTPClient
	}
	return &http.Client{Timeout: 30 * time.Second}
}

func (c *HTTPBedrockBatchClient) now() time.Time {
	if c.Now != nil {
		return c.Now()
	}
	return time.Now()
}

// CreateModelInvocationJob submits an asynchronous Bedrock batch job.
func (c *HTTPBedrockBatchClient) CreateModelInvocationJob(ctx context.Context, req CreateBatchJobRequest) (string, error) {
	if strings.TrimSpace(req.ModelID) == "" || strings.TrimSpace(req.RoleARN) == "" {
		return "", errors.New("bedrock batch: modelId and roleArn are required")
	}
	if strings.TrimSpace(req.InputS3URI) == "" || strings.TrimSpace(req.OutputS3URI) == "" {
		return "", errors.New("bedrock batch: input and output S3 URIs are required")
	}
	wire := map[string]any{
		"jobName": req.JobName,
		"modelId": req.ModelID,
		"roleArn": req.RoleARN,
		"inputDataConfig": map[string]any{
			"s3InputDataConfig": map[string]string{
				"s3Uri": req.InputS3URI,
			},
		},
		"outputDataConfig": map[string]any{
			"s3OutputDataConfig": map[string]string{
				"s3Uri": req.OutputS3URI,
			},
		},
	}
	payload, err := json.Marshal(wire)
	if err != nil {
		return "", err
	}
	endpoint := c.baseURL() + "/model-invocation-job"
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return "", err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	if err := SignV4Request(httpReq, payload, c.Credentials, c.Region, "bedrock", c.now()); err != nil {
		return "", err
	}
	resp, err := c.httpClient().Do(httpReq)
	if err != nil {
		return "", fmt.Errorf("bedrock create batch job: %w", err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return "", err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return "", fmt.Errorf("bedrock create batch job failed (HTTP %d)", resp.StatusCode)
	}
	var out struct {
		JobARN string `json:"jobArn"`
	}
	if err := json.Unmarshal(body, &out); err != nil {
		return "", fmt.Errorf("decode create batch job response: %w", err)
	}
	if strings.TrimSpace(out.JobARN) == "" {
		return "", errors.New("bedrock create batch job returned empty jobArn")
	}
	return out.JobARN, nil
}

// GetModelInvocationJob polls the status of an existing Bedrock batch job.
func (c *HTTPBedrockBatchClient) GetModelInvocationJob(ctx context.Context, jobARN string) (BatchStatus, error) {
	if strings.TrimSpace(jobARN) == "" {
		return BatchStatus{}, errors.New("bedrock batch: jobARN is required")
	}
	endpoint := c.baseURL() + "/model-invocation-job/" + url.PathEscape(jobARN)
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return BatchStatus{}, err
	}
	if err := SignV4Request(httpReq, nil, c.Credentials, c.Region, "bedrock", c.now()); err != nil {
		return BatchStatus{}, err
	}
	resp, err := c.httpClient().Do(httpReq)
	if err != nil {
		return BatchStatus{}, fmt.Errorf("bedrock get batch job: %w", err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return BatchStatus{}, err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return BatchStatus{}, fmt.Errorf("bedrock get batch job failed (HTTP %d)", resp.StatusCode)
	}
	var parsed struct {
		JobARN           string `json:"jobArn"`
		Status           string `json:"status"`
		Message          string `json:"message"`
		OutputDataConfig struct {
			S3OutputDataConfig struct {
				S3URI string `json:"s3Uri"`
			} `json:"s3OutputDataConfig"`
		} `json:"outputDataConfig"`
	}
	if err := json.Unmarshal(body, &parsed); err != nil {
		return BatchStatus{}, fmt.Errorf("decode get batch job response: %w", err)
	}
	return BatchStatus{
		BatchJobID: jobARN,
		State:      normalizeBatchState(parsed.Status),
		OutputURI:  parsed.OutputDataConfig.S3OutputDataConfig.S3URI,
		Message:    parsed.Message,
	}, nil
}

func normalizeBatchState(raw string) BatchJobState {
	switch strings.TrimSpace(raw) {
	case "Completed":
		return BatchStateCompleted
	case "Failed":
		return BatchStateFailed
	case "Stopped", "Stopping":
		return BatchStateStopped
	case "Expired":
		return BatchStateExpired
	default:
		return BatchStateInProgress
	}
}

// HTTPBedrockFlexClient invokes AWS Bedrock Runtime for interactive slash
// commands bypassing batch accumulation.
type HTTPBedrockFlexClient struct {
	Region      string
	Endpoint    string // optional override for httptest
	Credentials AWSCredentials
	HTTPClient  *http.Client
	Now         func() time.Time
}

func (c *HTTPBedrockFlexClient) baseURL() string {
	if base := strings.TrimRight(strings.TrimSpace(c.Endpoint), "/"); base != "" {
		return base
	}
	return fmt.Sprintf("https://bedrock-runtime.%s.amazonaws.com", c.Region)
}

func (c *HTTPBedrockFlexClient) httpClient() *http.Client {
	if c.HTTPClient != nil {
		return c.HTTPClient
	}
	return &http.Client{Timeout: 60 * time.Second}
}

func (c *HTTPBedrockFlexClient) now() time.Time {
	if c.Now != nil {
		return c.Now()
	}
	return time.Now()
}

// InvokeFlex calls Bedrock Runtime InvokeModel for an immediate response.
func (c *HTTPBedrockFlexClient) InvokeFlex(ctx context.Context, req FlexInvokeRequest) (string, error) {
	modelID := strings.TrimSpace(req.ModelID)
	if modelID == "" {
		modelID = DefaultFlexModelID
	}
	maxTokens := req.MaxTokens
	if maxTokens <= 0 {
		maxTokens = DefaultMaxTokens
	}
	wire := map[string]any{
		"anthropic_version": DefaultAnthropicVersion,
		"max_tokens":        maxTokens,
		"system":            req.SystemPrompt,
		"messages": []map[string]string{
			{"role": "user", "content": req.UserPrompt},
		},
	}
	payload, err := json.Marshal(wire)
	if err != nil {
		return "", err
	}
	endpoint := c.baseURL() + "/model/" + url.PathEscape(modelID) + "/invoke"
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return "", err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	if err := SignV4Request(httpReq, payload, c.Credentials, c.Region, "bedrock", c.now()); err != nil {
		return "", err
	}
	resp, err := c.httpClient().Do(httpReq)
	if err != nil {
		return "", fmt.Errorf("bedrock flex invoke: %w", err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	if err != nil {
		return "", err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return "", fmt.Errorf("bedrock flex invoke failed (HTTP %d)", resp.StatusCode)
	}
	return extractAnthropicText(body)
}

func extractAnthropicText(body []byte) (string, error) {
	var parsed struct {
		Content []struct {
			Type string `json:"type"`
			Text string `json:"text"`
		} `json:"content"`
		OutputText string `json:"output_text"`
	}
	if err := json.Unmarshal(body, &parsed); err != nil {
		return "", fmt.Errorf("decode bedrock response: %w", err)
	}
	var parts []string
	for _, block := range parsed.Content {
		if block.Text != "" {
			parts = append(parts, block.Text)
		}
	}
	if len(parts) > 0 {
		return strings.Join(parts, "\n"), nil
	}
	if parsed.OutputText != "" {
		return parsed.OutputText, nil
	}
	return "", errors.New("bedrock response contained no text content")
}
