package prgateapp

import (
	"errors"
	"fmt"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// ServiceTierDefault uses standard on-demand AWS Bedrock pricing.
	ServiceTierDefault = "default"
	// ServiceTierFlex uses AWS Bedrock flex-tier pricing (75% of standard).
	ServiceTierFlex = "flex"
	// ServiceTierBatch uses AWS Bedrock batch-tier pricing (50% of standard).
	ServiceTierBatch = "batch"

	// DefaultAgenticModel is the default Bedrock model for hosted metered PR reviews.
	DefaultAgenticModel = "us.anthropic.claude-sonnet-4-5-20250929-v1:0"
	// DefaultAgenticMaxOutputTokens caps per-turn output tokens for hosted PR reviews.
	DefaultAgenticMaxOutputTokens = 4096

	maxBudgetRate   int64 = 1_000_000
	maxBudgetTokens int   = 10_000_000

	// Conservative token estimation constants derived from the DevMap call-graph slice.
	baseSystemPromptTokens   = 1200
	tokensPerChangedFile     = 250
	tokensPerBlastSeed       = 120
	tokensPerImpactedSymbol  = 80
	tokensPerAffectedTest    = 60
	tokensPerStaticFinding   = 100
)

// TokenRates mirrors Manvi/manvi/llm/budget.Rates in nano-USD per token
// ($1 per million tokens = 1000 nano-USD/token).
type TokenRates struct {
	Input        int64 `json:"input"`
	Output       int64 `json:"output"`
	CacheWrite   int64 `json:"cache_write"`
	CacheWrite1h int64 `json:"cache_write_1h,omitempty"`
	CacheRead    int64 `json:"cache_read"`
}

// TierTokenRates mirrors Manvi/manvi/llm/budget.TierRates for flex and batch tiers.
type TierTokenRates struct {
	Flex  TokenRates `json:"flex,omitempty"`
	Batch TokenRates `json:"batch,omitempty"`
}

// ModelPrices mirrors Manvi/manvi/llm/budget.Prices so pre-flight cost
// estimation in hosted prgateapp uses identical nano-USD arithmetic.
type ModelPrices struct {
	TokenRates
	LongPromptAbove   int            `json:"long_prompt_above,omitempty"`
	LongRates         TokenRates     `json:"long_rates,omitempty"`
	ReasoningInOutput bool           `json:"reasoning_in_output,omitempty"`
	TierRates         TierTokenRates `json:"tier_rates,omitempty"`
}

func (r TokenRates) validate() error {
	for _, v := range []int64{r.Input, r.Output, r.CacheWrite, r.CacheRead} {
		if v <= 0 || v > maxBudgetRate {
			return fmt.Errorf("prgateapp budget: rate %d nano-USD/token outside (0, %d]", v, maxBudgetRate)
		}
	}
	if r.CacheWrite1h < 0 || r.CacheWrite1h > maxBudgetRate {
		return fmt.Errorf("prgateapp budget: 1h cache write rate %d outside [0, %d]", r.CacheWrite1h, maxBudgetRate)
	}
	return nil
}

// Validate checks that all configured rates are valid and positive.
func (p ModelPrices) Validate() error {
	if err := p.TokenRates.validate(); err != nil {
		return err
	}
	if p.LongPromptAbove < 0 {
		return errors.New("prgateapp budget: negative long-prompt threshold")
	}
	if p.LongPromptAbove > 0 {
		if err := p.LongRates.validate(); err != nil {
			return err
		}
	}
	if p.TierRates.Flex != (TokenRates{}) {
		if err := p.TierRates.Flex.validate(); err != nil {
			return err
		}
	}
	if p.TierRates.Batch != (TokenRates{}) {
		if err := p.TierRates.Batch.validate(); err != nil {
			return err
		}
	}
	return nil
}

// RatesForTier resolves token rates for serviceTier and promptTokens, failing
// closed on unsupported or unpriced tiers.
func (p ModelPrices) RatesForTier(serviceTier string, promptTokens int) (TokenRates, error) {
	switch strings.ToLower(strings.TrimSpace(serviceTier)) {
	case "", ServiceTierDefault:
		if p.LongPromptAbove > 0 && promptTokens > p.LongPromptAbove {
			return p.LongRates, nil
		}
		return p.TokenRates, nil
	case ServiceTierFlex:
		if p.TierRates.Flex == (TokenRates{}) {
			return TokenRates{}, fmt.Errorf("prgateapp budget: unsupported service tier %q", serviceTier)
		}
		return p.TierRates.Flex, nil
	case ServiceTierBatch:
		if p.TierRates.Batch == (TokenRates{}) {
			return TokenRates{}, fmt.Errorf("prgateapp budget: unsupported service tier %q", serviceTier)
		}
		return p.TierRates.Batch, nil
	default:
		return TokenRates{}, fmt.Errorf("prgateapp budget: unsupported service tier %q", serviceTier)
	}
}

// ReserveForTier computes the conservative nano-USD reservation bound for one
// turn on serviceTier: every prompt token at max(Input, CacheWrite) and every
// allowed output token at Output (matching Manvi/manvi/llm/budget/prices.go).
func (p ModelPrices) ReserveForTier(serviceTier string, promptBound, outputBound int) (int64, error) {
	if err := p.Validate(); err != nil {
		return 0, err
	}
	if promptBound <= 0 || promptBound > maxBudgetTokens || outputBound <= 0 || outputBound > maxBudgetTokens {
		return 0, fmt.Errorf("prgateapp budget: token bounds %d/%d outside (0, %d]", promptBound, outputBound, maxBudgetTokens)
	}
	r, err := p.RatesForTier(serviceTier, promptBound)
	if err != nil {
		return 0, err
	}
	in := max(r.Input, r.CacheWrite)
	return int64(promptBound)*in + int64(outputBound)*r.Output, nil
}

func makeBedrockModelPrices(input, output, cacheRead int64) ModelPrices {
	cw := input * 5 / 4
	cw1h := input * 2
	return ModelPrices{
		TokenRates: TokenRates{
			Input:        input,
			Output:       output,
			CacheWrite:   cw,
			CacheWrite1h: cw1h,
			CacheRead:    cacheRead,
		},
		ReasoningInOutput: true,
		TierRates: TierTokenRates{
			Flex: TokenRates{
				Input:        input * 3 / 4,
				Output:       output * 3 / 4,
				CacheWrite:   (cw*3 + 2) / 4,
				CacheWrite1h: cw1h * 3 / 4,
				CacheRead:    cacheRead * 3 / 4,
			},
			Batch: TokenRates{
				Input:        input / 2,
				Output:       output / 2,
				CacheWrite:   cw / 2,
				CacheWrite1h: cw1h / 2,
				CacheRead:    cacheRead / 2,
			},
		},
	}
}

var bedrockModelPrices = map[string]ModelPrices{
	"anthropic.claude-sonnet-4-5-20250929-v1:0": makeBedrockModelPrices(3_000, 15_000, 300),
	"anthropic.claude-sonnet-4-20250514-v1:0":   makeBedrockModelPrices(3_000, 15_000, 300),
	"anthropic.claude-3-7-sonnet-20250219-v1:0": makeBedrockModelPrices(3_000, 15_000, 300),
	"anthropic.claude-3-5-sonnet-20241022-v2:0": makeBedrockModelPrices(3_000, 15_000, 300),
	"anthropic.claude-haiku-4-5-20251001-v1:0":  makeBedrockModelPrices(1_000, 5_000, 100),
	"anthropic.claude-3-5-haiku-20241022-v1:0":  makeBedrockModelPrices(800, 4_000, 80),
	"anthropic.claude-opus-4-5-20251101-v1:0":   makeBedrockModelPrices(5_000, 25_000, 500),
	"anthropic.claude-opus-4-20250514-v1:0":     makeBedrockModelPrices(15_000, 75_000, 1_500),
}

// PriceOfModel returns nano-USD pricing for a Bedrock model (normalizing
// regional prefixes like us., eu., apac., global.). Unknown models fail closed.
func PriceOfModel(model string) (ModelPrices, bool) {
	m := strings.TrimSpace(model)
	for _, prefix := range []string{"us.", "eu.", "apac.", "global."} {
		if strings.HasPrefix(m, prefix) {
			m = strings.TrimPrefix(m, prefix)
			break
		}
	}
	p, ok := bedrockModelPrices[m]
	return p, ok
}

// PreFlightOptions configures pre-flight cost estimation for a DevMap-sliced PR prompt.
type PreFlightOptions struct {
	Model              string
	ServiceTier        string
	MaxOutputTokens    int
	ExtraPromptBytes   int
	MaxTurns           int
}

// PreFlightEstimate holds the conservative token and nano-USD cost estimate
// computed from a PR's DevMap call-graph slice before requesting a broker session.
type PreFlightEstimate struct {
	Model                 string `json:"model"`
	ServiceTier           string `json:"service_tier"`
	EstimatedPromptTokens int    `json:"estimated_prompt_tokens"`
	MaxOutputTokens       int    `json:"max_output_tokens"`
	PerTurnNanoUSD        int64  `json:"per_turn_nano_usd"`
	TotalEstimatedNanoUSD int64  `json:"total_estimated_nano_usd"`
}

// EstimatePromptCost computes a conservative pre-flight nano-USD cost estimate
// for the DevMap-sliced PR prompt using the Bedrock pricing catalog.
func EstimatePromptCost(report prgate.Report, opts PreFlightOptions) (PreFlightEstimate, error) {
	model := strings.TrimSpace(opts.Model)
	if model == "" {
		model = DefaultAgenticModel
	}
	prices, ok := PriceOfModel(model)
	if !ok {
		return PreFlightEstimate{}, fmt.Errorf("prgateapp preflight: unsupported model %q", model)
	}
	tier := strings.ToLower(strings.TrimSpace(opts.ServiceTier))
	if tier == "" {
		tier = ServiceTierFlex
	}
	maxOut := opts.MaxOutputTokens
	if maxOut <= 0 {
		maxOut = DefaultAgenticMaxOutputTokens
	}
	turns := opts.MaxTurns
	if turns <= 0 {
		turns = 1
	}

	changedFiles := max(report.Summary.ChangedFiles, report.Blast.ChangedFilesCount)
	promptTokens := baseSystemPromptTokens +
		changedFiles*tokensPerChangedFile +
		report.Blast.SeedsCount*tokensPerBlastSeed +
		report.Blast.ImpactedCount*tokensPerImpactedSymbol +
		len(report.Blast.AffectedTests)*tokensPerAffectedTest +
		len(report.Findings)*tokensPerStaticFinding
	if opts.ExtraPromptBytes > 0 {
		// Conservative 3 bytes per token bound.
		promptTokens += (opts.ExtraPromptBytes + 2) / 3
	}
	if promptTokens < baseSystemPromptTokens {
		promptTokens = baseSystemPromptTokens
	}

	perTurn, err := prices.ReserveForTier(tier, promptTokens, maxOut)
	if err != nil {
		return PreFlightEstimate{}, err
	}
	total := perTurn * int64(turns)
	if total < perTurn {
		return PreFlightEstimate{}, errors.New("prgateapp preflight: estimated cost overflow")
	}

	return PreFlightEstimate{
		Model:                 model,
		ServiceTier:           tier,
		EstimatedPromptTokens: promptTokens,
		MaxOutputTokens:       maxOut,
		PerTurnNanoUSD:        perTurn,
		TotalEstimatedNanoUSD: total,
	}, nil
}
