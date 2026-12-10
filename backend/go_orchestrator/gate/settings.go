package gate

import (
	"fmt"
	"os"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/configfile"
)

// Modes shared by the policy gates, mirroring DevCouncil's gates.mode vocabulary.
const (
	ModeEnforce  = "enforce"
	ModeAdvisory = "advisory"
	ModeOff      = "off"
)

// Postures are the three development postures the gate recognises.
const (
	PostureDev    = "dev"
	PostureStrict = "strict"
	PostureYolo   = "yolo"
)

// Origins record which configuration layer supplied the value in force.
const (
	OriginDefault  = "default"
	OriginConfig   = "config"
	OriginEnv      = "env"
	OriginOverride = "override"
)

// The 12 configuration keys read by Gate.
const (
	KeyHarnessPosture = "harness.posture"

	KeyPolicyFileMode      = "policy.file.mode"
	KeyPolicyCommandMode   = "policy.command.mode"
	KeyPolicyHardRules     = "policy.hard_rules.enabled"
	KeyPolicyNeighborScope = "policy.scope.allow_neighbors"
	KeyPolicyScopeSameDir  = "policy.scope.allow_same_dir"

	KeyGrantsEnabled       = "grants.enabled"
	KeyGrantsAgentEnabled  = "grants.agent.enabled"
	KeyGrantsAgentMaxTTL   = "grants.agent.max_ttl"
	KeyGrantsHumanMaxTTL   = "grants.human.max_ttl"
	KeyGrantsRequireReason = "grants.require_reason"
	KeyGrantsAgentCommands = "grants.agent.allow_commands"
)

const envPrefix = "DEVCOUNCIL_"

// EnvKey returns the standalone devcouncil environment variable for one of the
// 12 gate keys (for example policy.file.mode -> DEVCOUNCIL_POLICY_FILE_MODE).
func EnvKey(key string) string {
	return envPrefix + strings.ToUpper(strings.NewReplacer(".", "_", "-", "_").Replace(key))
}

type settingKind string

const (
	kindBool     settingKind = "bool"
	kindDuration settingKind = "duration"
	kindEnum     settingKind = "enum"
)

type settingDef struct {
	key         string
	kind        settingKind
	def         string
	safest      string
	values      []string
	ladder      []string
	minDuration time.Duration
	safety      bool
}

var (
	gateModes = []string{ModeEnforce, ModeAdvisory, ModeOff}
	gateDefs  = map[string]settingDef{
		KeyHarnessPosture: {
			key:    KeyHarnessPosture,
			kind:   kindEnum,
			values: []string{PostureDev, PostureStrict, PostureYolo},
			ladder: []string{PostureStrict, PostureDev, PostureYolo},
			def:    PostureDev,
			safest: PostureStrict,
			safety: true,
		},
		KeyPolicyFileMode: {
			key:    KeyPolicyFileMode,
			kind:   kindEnum,
			values: gateModes,
			ladder: gateModes,
			def:    ModeEnforce,
			safety: true,
		},
		KeyPolicyCommandMode: {
			key:    KeyPolicyCommandMode,
			kind:   kindEnum,
			values: gateModes,
			ladder: gateModes,
			def:    ModeEnforce,
			safety: true,
		},
		KeyPolicyHardRules: {
			key:    KeyPolicyHardRules,
			kind:   kindBool,
			def:    "true",
			safety: true,
		},
		KeyPolicyNeighborScope: {
			key:  KeyPolicyNeighborScope,
			kind: kindBool,
			def:  "true",
		},
		KeyPolicyScopeSameDir: {
			key:  KeyPolicyScopeSameDir,
			kind: kindBool,
			def:  "true",
		},
		KeyGrantsEnabled: {
			key:  KeyGrantsEnabled,
			kind: kindBool,
			def:  "true",
		},
		KeyGrantsAgentEnabled: {
			key:    KeyGrantsAgentEnabled,
			kind:   kindBool,
			def:    "true",
			ladder: []string{"false", "true"},
			safety: true,
		},
		KeyGrantsAgentMaxTTL: {
			key:         KeyGrantsAgentMaxTTL,
			kind:        kindDuration,
			def:         "15m",
			minDuration: time.Second,
			safety:      true,
		},
		KeyGrantsHumanMaxTTL: {
			key:         KeyGrantsHumanMaxTTL,
			kind:        kindDuration,
			def:         "8h",
			minDuration: time.Second,
		},
		KeyGrantsRequireReason: {
			key:    KeyGrantsRequireReason,
			kind:   kindBool,
			def:    "true",
			safety: true,
		},
		KeyGrantsAgentCommands: {
			key:    KeyGrantsAgentCommands,
			kind:   kindBool,
			def:    "false",
			safety: true,
		},
	}
	gateKeys = []string{
		KeyGrantsAgentCommands,
		KeyGrantsAgentEnabled,
		KeyGrantsAgentMaxTTL,
		KeyGrantsEnabled,
		KeyGrantsHumanMaxTTL,
		KeyGrantsRequireReason,
		KeyHarnessPosture,
		KeyPolicyCommandMode,
		KeyPolicyFileMode,
		KeyPolicyHardRules,
		KeyPolicyNeighborScope,
		KeyPolicyScopeSameDir,
	}
)

// Settings is DevCouncil's lightweight 12-key implementation of PolicySettings.
// It layers runtime overrides, DEVCOUNCIL_* environment variables, repository
// config (.devcouncil/config.yaml), and built-in defaults while enforcing the
// repository-scope safety ladder on config files.
type Settings struct {
	mu        sync.RWMutex
	config    map[string]string
	env       map[string]string
	overrides map[string]string
	envLookup func(string) (string, bool)
}

// NewSettings returns a 12-key Settings initialized to built-in defaults.
func NewSettings() *Settings {
	return &Settings{
		config:    map[string]string{},
		env:       map[string]string{},
		overrides: map[string]string{},
		envLookup: os.LookupEnv,
	}
}

// LoadSettings builds a 12-key Settings from a repository config file (read at
// repository scope, where safety flags may only be tightened) and then overlays
// DEVCOUNCIL_* environment variables (operator scope).
func LoadSettings(configPath string) (*Settings, error) {
	s := NewSettings()
	if _, err := s.LoadConfigFile(configPath); err != nil {
		return nil, err
	}
	if err := s.LoadEnv(); err != nil {
		return nil, err
	}
	return s, nil
}

// LoadConfig applies operator-scope settings handed over in code.
func (s *Settings) LoadConfig(values map[string]string) error {
	return s.loadLayer(configfile.ConfigLayer{Values: values}, false)
}

// LoadConfigFile reads path at repository scope, refusing non-regular files,
// duplicate keys, unknown policy.*/grants.* keys, block lists under scalar
// settings, and any safety-flag value looser than the current value or default.
func (s *Settings) LoadConfigFile(path string) (bool, error) {
	if strings.TrimSpace(path) == "" {
		return false, nil
	}
	f, err := configfile.OpenRegular(path)
	if err != nil {
		if os.IsNotExist(err) {
			return false, nil
		}
		return false, fmt.Errorf("gate: reading %s: %w", path, err)
	}
	defer func() { _ = f.Close() }()

	layer, err := configfile.ParseConfigLayer(f)
	if err != nil {
		return true, fmt.Errorf("%s: %w", path, err)
	}
	if err := s.loadLayer(layer, true); err != nil {
		return true, fmt.Errorf("%s: %w", path, err)
	}
	return true, nil
}

// isGateOwnedNamespace reports whether key belongs to a namespace owned by the
// 12-key gate contract. policy.* and grants.* are exclusively gate-owned, while
// harness.* may carry host-specific keys outside harness.posture; bare "harness"
// with a scalar/flow value (e.g. `harness: {posture: yolo}`) and malformed
// descendants under `harness.posture.*` are still refused.
func isGateOwnedNamespace(key string) bool {
	if key == "policy" || strings.HasPrefix(key, "policy.") {
		return true
	}
	if key == "grants" || strings.HasPrefix(key, "grants.") {
		return true
	}
	return key == "harness" || strings.HasPrefix(key, KeyHarnessPosture+".")
}

func (s *Settings) loadLayer(layer configfile.ConfigLayer, repositoryScope bool) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	var unknown, loosened []string
	toSet := map[string]string{}
	at := func(k string) string {
		if line, ok := layer.Lines[k]; ok {
			return fmt.Sprintf("%s (line %d)", k, line)
		}
		return k
	}

	for k, v := range layer.Values {
		d, ok := gateDefs[k]
		if !ok {
			if isGateOwnedNamespace(k) && (strings.Contains(k, ".") || v != "") {
				unknown = append(unknown, at(k))
			}
			continue
		}
		raw := strings.TrimSpace(v)
		if err := validateSetting(d, raw); err != nil {
			return fmt.Errorf("gate: config %s: %w", at(k), err)
		}
		if repositoryScope && d.safety {
			current, set := s.config[k]
			if !set {
				current = d.def
			}
			if !atLeastAsStrict(d, raw, current) {
				loosened = append(loosened, fmt.Sprintf("%s: %q is looser than %q (set it with %s instead)",
					at(k), raw, current, EnvKey(k)))
			}
		}
		toSet[k] = raw
	}

	for k, line := range layer.Lists {
		if _, ok := gateDefs[k]; ok {
			return fmt.Errorf("gate: config %q (line %d): %q is a single setting; a block list is not a legal value", k, line, k)
		}
		if isGateOwnedNamespace(k) {
			unknown = append(unknown, fmt.Sprintf("%s (line %d, a block list)", k, line))
		}
	}

	if len(unknown) > 0 {
		sort.Strings(unknown)
		return fmt.Errorf("gate: unknown key(s) in config: %s", strings.Join(unknown, ", "))
	}
	if len(loosened) > 0 {
		sort.Strings(loosened)
		return fmt.Errorf("gate: repository config may only tighten safety flags, and it loosens: %s. "+
			"This file ships with the repository and an agent can write it, so it cannot lower its own gate; "+
			"remove those lines, and set a looser value from operator scope instead",
			strings.Join(loosened, "; "))
	}

	for k, v := range toSet {
		s.config[k] = v
	}
	return nil
}

// LoadEnv reads DEVCOUNCIL_* environment variables for all 12 gate keys.
func (s *Settings) LoadEnv() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, key := range gateKeys {
		d := gateDefs[key]
		raw, ok := s.envLookup(EnvKey(key))
		if !ok {
			continue
		}
		raw = strings.TrimSpace(raw)
		if err := validateSetting(d, raw); err != nil {
			return fmt.Errorf("gate: %s: %w", EnvKey(key), err)
		}
		s.env[key] = raw
	}
	return nil
}

// Set updates one of the 12 gate keys at runtime as an override.
func (s *Settings) Set(key, raw string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	d, ok := gateDefs[key]
	if !ok {
		return fmt.Errorf("gate: unknown key %q", key)
	}
	raw = strings.TrimSpace(raw)
	if err := validateSetting(d, raw); err != nil {
		return fmt.Errorf("gate: %q: %w", key, err)
	}
	s.overrides[key] = raw
	return nil
}

func (s *Settings) lookup(key string) (raw, origin string, err error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	d, ok := gateDefs[key]
	if !ok {
		return "", "", fmt.Errorf("gate: unknown key %q", key)
	}
	for _, layer := range []struct {
		src    map[string]string
		origin string
	}{
		{s.overrides, OriginOverride},
		{s.env, OriginEnv},
		{s.config, OriginConfig},
	} {
		if v, ok := layer.src[key]; ok {
			return v, layer.origin, nil
		}
	}
	return d.def, OriginDefault, nil
}

func (s *Settings) lookupBool(key string) (bool, string, error) {
	raw, origin, err := s.lookup(key)
	if err != nil {
		return false, OriginDefault, err
	}
	b, err := parseBool(raw)
	if err != nil {
		return false, origin, fmt.Errorf("gate: %q is not a bool: %q", key, raw)
	}
	return b, origin, nil
}

func (s *Settings) lookupDuration(key string) (time.Duration, error) {
	raw, _, err := s.lookup(key)
	if err != nil {
		return 0, err
	}
	d, err := time.ParseDuration(raw)
	if err != nil {
		return 0, fmt.Errorf("gate: %q is not a duration: %q", key, raw)
	}
	return d, nil
}

func postureOriginOf(posture, origin string) string {
	return fmt.Sprintf("%s=%s/%s", KeyHarnessPosture, posture, origin)
}

func (s *Settings) effectiveGateMode(modeKey string) (mode, origin string, err error) {
	raw, origin, err := s.lookup(modeKey)
	if err != nil {
		return "", "", err
	}
	if origin != OriginDefault {
		return raw, origin, nil
	}
	posture, postureOrigin, err := s.lookup(KeyHarnessPosture)
	if err != nil {
		return "", "", err
	}
	switch posture {
	case PostureDev:
		return ModeAdvisory, postureOriginOf(PostureDev, postureOrigin), nil
	case PostureYolo:
		return ModeOff, postureOriginOf(PostureYolo, postureOrigin), nil
	default:
		return ModeEnforce, postureOrigin, nil
	}
}

// Posture returns the effective harness.posture value.
func (s *Settings) Posture() (string, error) {
	raw, _, err := s.lookup(KeyHarnessPosture)
	return raw, err
}

// FileMode returns the effective file-write gate mode and its origin.
func (s *Settings) FileMode() (string, string, error) {
	return s.effectiveGateMode(KeyPolicyFileMode)
}

// CommandMode returns the effective command gate mode and its origin.
func (s *Settings) CommandMode() (string, string, error) {
	return s.effectiveGateMode(KeyPolicyCommandMode)
}

// HardRules returns whether hard rules are enabled and the origin responsible.
func (s *Settings) HardRules() (bool, string, error) {
	_, origin, err := s.lookup(KeyPolicyHardRules)
	if err != nil {
		return false, "", err
	}
	if origin != OriginDefault {
		return s.lookupBool(KeyPolicyHardRules)
	}
	posture, postureOrigin, err := s.lookup(KeyHarnessPosture)
	if err != nil {
		return false, "", err
	}
	if posture == PostureYolo {
		return false, postureOriginOf(PostureYolo, postureOrigin), nil
	}
	return s.lookupBool(KeyPolicyHardRules)
}

// AllowNeighbors returns policy.scope.allow_neighbors.
func (s *Settings) AllowNeighbors() (bool, error) {
	b, _, err := s.lookupBool(KeyPolicyNeighborScope)
	return b, err
}

// AllowSameDir returns policy.scope.allow_same_dir.
func (s *Settings) AllowSameDir() (bool, error) {
	b, _, err := s.lookupBool(KeyPolicyScopeSameDir)
	return b, err
}

// GrantsEnabled returns grants.enabled.
func (s *Settings) GrantsEnabled() (bool, error) {
	b, _, err := s.lookupBool(KeyGrantsEnabled)
	return b, err
}

// GrantsAgentEnabled returns grants.agent.enabled.
func (s *Settings) GrantsAgentEnabled() (bool, error) {
	b, _, err := s.lookupBool(KeyGrantsAgentEnabled)
	return b, err
}

// GrantsRequireReason returns grants.require_reason.
func (s *Settings) GrantsRequireReason() (bool, error) {
	b, _, err := s.lookupBool(KeyGrantsRequireReason)
	return b, err
}

// GrantsAgentMaxTTL returns grants.agent.max_ttl.
func (s *Settings) GrantsAgentMaxTTL() (time.Duration, error) {
	return s.lookupDuration(KeyGrantsAgentMaxTTL)
}

// GrantsHumanMaxTTL returns grants.human.max_ttl.
func (s *Settings) GrantsHumanMaxTTL() (time.Duration, error) {
	return s.lookupDuration(KeyGrantsHumanMaxTTL)
}

// GrantsAgentCommands returns grants.agent.allow_commands.
func (s *Settings) GrantsAgentCommands() (bool, error) {
	b, _, err := s.lookupBool(KeyGrantsAgentCommands)
	return b, err
}

// Weakened lists every safety setting that is not at its safest value.
func (s *Settings) Weakened() []WeakenedSetting {
	var out []WeakenedSetting
	for _, k := range gateKeys {
		d := gateDefs[k]
		if !d.safety {
			continue
		}
		safest := d.safest
		if safest == "" {
			safest = d.def
		}
		raw, origin, err := s.lookup(k)
		if err != nil || raw == safest {
			continue
		}
		out = append(out, WeakenedSetting{Key: k, Value: raw, Origin: origin})
	}
	return out
}

func parseBool(s string) (bool, error) {
	switch strings.ToLower(strings.TrimSpace(s)) {
	case "1", "t", "true", "yes", "on", "y":
		return true, nil
	case "0", "f", "false", "no", "off", "n":
		return false, nil
	default:
		return strconv.ParseBool(s)
	}
}

func validateSetting(d settingDef, raw string) error {
	switch d.kind {
	case kindBool:
		if _, err := parseBool(raw); err != nil {
			return fmt.Errorf("expected a bool, got %q", raw)
		}
	case kindDuration:
		v, err := time.ParseDuration(raw)
		if err != nil {
			return fmt.Errorf("expected a duration, got %q", raw)
		}
		if d.minDuration > 0 && v < d.minDuration {
			return fmt.Errorf("expected a duration of at least %s, got %q", d.minDuration, raw)
		}
	case kindEnum:
		if slices.Contains(d.values, raw) {
			return nil
		}
		return fmt.Errorf("expected one of [%s], got %q", strings.Join(d.values, ", "), raw)
	default:
		return fmt.Errorf("unknown kind %q", d.kind)
	}
	return nil
}

func atLeastAsStrict(d settingDef, candidate, current string) bool {
	switch d.kind {
	case kindEnum:
		ci, ri := slices.Index(d.ladder, candidate), slices.Index(d.ladder, current)
		return ci >= 0 && ri >= 0 && ci <= ri
	case kindBool:
		c, cerr := parseBool(candidate)
		cur, rerr := parseBool(current)
		if cerr != nil || rerr != nil {
			return false
		}
		ladder := d.ladder
		if len(ladder) == 0 {
			safest := d.safest
			if safest == "" {
				safest = d.def
			}
			s, err := parseBool(safest)
			if err != nil {
				return false
			}
			ladder = []string{strconv.FormatBool(s), strconv.FormatBool(!s)}
		}
		ci := slices.Index(ladder, strconv.FormatBool(c))
		ri := slices.Index(ladder, strconv.FormatBool(cur))
		return ci >= 0 && ri >= 0 && ci <= ri
	case kindDuration:
		c, cerr := time.ParseDuration(candidate)
		cur, rerr := time.ParseDuration(current)
		return cerr == nil && rerr == nil && c <= cur
	default:
		return candidate == current
	}
}
