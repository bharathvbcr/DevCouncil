package modelrouter

import (
	"context"
	"strings"
)

// InferenceTier selects the AWS Bedrock cost/latency execution tier.
type InferenceTier string

const (
	// TierFlex routes latency-sensitive interactive commands and small PRs to
	// AWS Bedrock flex inference.
	TierFlex InferenceTier = "flex"
	// TierBatch routes large automated reviews to AWS Bedrock batch inference.
	TierBatch InferenceTier = "batch"
)

// TriggerKind classifies how a review request was initiated.
type TriggerKind string

const (
	TriggerAutomatedPR   TriggerKind = "pull_request"
	TriggerSlashReview   TriggerKind = "slash_review"
	TriggerSlashDescribe TriggerKind = "slash_describe"
	TriggerSlashImprove  TriggerKind = "slash_improve"
	TriggerSlashAsk      TriggerKind = "slash_ask"
)

// IsInteractive reports whether the trigger came from a human slash command.
func (t TriggerKind) IsInteractive() bool {
	switch t {
	case TriggerSlashReview, TriggerSlashDescribe, TriggerSlashImprove, TriggerSlashAsk:
		return true
	default:
		return false
	}
}

const (
	// DefaultFlexModelID is the default AWS Bedrock model for flex inference.
	DefaultFlexModelID = "anthropic.claude-sonnet-4-20250514-v1:0"
	// DefaultBatchModelID is the default AWS Bedrock model for batch inference.
	DefaultBatchModelID = "anthropic.claude-sonnet-4-20250514-v1:0"
	// DefaultEnterpriseModelID is used when an enterprise plan requests higher-capacity models.
	DefaultEnterpriseModelID = "anthropic.claude-opus-4-20250514-v1:0"
	// DefaultBatchDiffBytesThreshold switches automated PR reviews to batch tier
	// once the diff reaches 64 KiB.
	DefaultBatchDiffBytesThreshold = 64 * 1024
	// DefaultBatchChangedFilesThreshold switches automated PR reviews to batch
	// tier once the PR touches 20 or more files.
	DefaultBatchChangedFilesThreshold = 20
)

// RouteInput provides the signals used to choose an AWS Bedrock tier and model.
type RouteInput struct {
	Trigger      TriggerKind
	DiffBytes    int
	ChangedFiles int
	Plan         string // free | public | pro | team | enterprise
	Persona      string
}

// RouteDecision is the concrete model and Bedrock inference tier selected.
type RouteDecision struct {
	Tier        InferenceTier `json:"tier"`
	ModelID     string        `json:"model_id"`
	ServiceTier string        `json:"service_tier"`
	Reason      string        `json:"reason"`
}

// InvokeRequest carries a prompt and routing context for Bedrock inference.
type InvokeRequest struct {
	Route        RouteInput
	SystemPrompt string
	UserPrompt   string
	MaxTokens    int
	Temperature  float64
}

// InvokeResponse holds the model output and metadata returned by Bedrock.
type InvokeResponse struct {
	Text         string        `json:"text"`
	ModelID      string        `json:"model_id"`
	Tier         InferenceTier `json:"tier"`
	BatchJobARN  string        `json:"batch_job_arn,omitempty"`
	InputTokens  int           `json:"input_tokens,omitempty"`
	OutputTokens int           `json:"output_tokens,omitempty"`
}

// Router selects a Bedrock inference tier/model and dispatches requests.
type Router interface {
	Route(in RouteInput) RouteDecision
	Invoke(ctx context.Context, req InvokeRequest) (InvokeResponse, error)
}

// RoutingPolicy configures tier thresholds and model IDs.
type RoutingPolicy struct {
	FlexModelID                string
	BatchModelID               string
	EnterpriseFlexModelID      string
	BatchDiffBytesThreshold    int
	BatchChangedFilesThreshold int
}

// Decide deterministically selects flex or batch inference based on trigger
// type, diff size, and repository plan.
func (p RoutingPolicy) Decide(in RouteInput) RouteDecision {
	flexModel := strings.TrimSpace(p.FlexModelID)
	if flexModel == "" {
		flexModel = DefaultFlexModelID
	}
	batchModel := strings.TrimSpace(p.BatchModelID)
	if batchModel == "" {
		batchModel = DefaultBatchModelID
	}
	enterpriseModel := strings.TrimSpace(p.EnterpriseFlexModelID)
	if enterpriseModel == "" {
		enterpriseModel = DefaultEnterpriseModelID
	}
	diffThreshold := p.BatchDiffBytesThreshold
	if diffThreshold <= 0 {
		diffThreshold = DefaultBatchDiffBytesThreshold
	}
	filesThreshold := p.BatchChangedFilesThreshold
	if filesThreshold <= 0 {
		filesThreshold = DefaultBatchChangedFilesThreshold
	}

	plan := strings.ToLower(strings.TrimSpace(in.Plan))

	// Interactive slash commands ALWAYS route to flex inference for low-latency feedback.
	if in.Trigger.IsInteractive() {
		model := flexModel
		if plan == "enterprise" {
			model = enterpriseModel
		}
		return RouteDecision{
			Tier:        TierFlex,
			ModelID:     model,
			ServiceTier: string(TierFlex),
			Reason:      "interactive_slash_command",
		}
	}

	// Large automated reviews route to Bedrock batch inference to optimize cost.
	if in.DiffBytes >= diffThreshold || in.ChangedFiles >= filesThreshold {
		return RouteDecision{
			Tier:        TierBatch,
			ModelID:     batchModel,
			ServiceTier: string(TierBatch),
			Reason:      "large_automated_review",
		}
	}

	model := flexModel
	if plan == "enterprise" {
		model = enterpriseModel
	}
	return RouteDecision{
		Tier:        TierFlex,
		ModelID:     model,
		ServiceTier: string(TierFlex),
		Reason:      "small_automated_review",
	}
}
