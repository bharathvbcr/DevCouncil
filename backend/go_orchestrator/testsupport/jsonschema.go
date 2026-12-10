package testsupport

import (
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strings"
	"testing"
)

// Draft202012URI is the canonical JSON Schema Draft 2020-12 dialect identifier.
const Draft202012URI = "https://json-schema.org/draft/2020-12/schema"

// JSONSchema represents a parsed Draft 2020-12 JSON Schema document.
type JSONSchema struct {
	root map[string]any
}

// LoadJSONSchema reads and parses a Draft 2020-12 JSON Schema file.
func LoadJSONSchema(t *testing.T, path string) *JSONSchema {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read schema %s: %v", path, err)
	}
	s, err := ParseJSONSchema(raw)
	if err != nil {
		t.Fatalf("parse schema %s: %v", path, err)
	}
	return s
}

// ParseJSONSchema parses raw JSON bytes into a Draft 2020-12 JSONSchema.
func ParseJSONSchema(raw []byte) (*JSONSchema, error) {
	var root map[string]any
	if err := json.Unmarshal(raw, &root); err != nil {
		return nil, fmt.Errorf("invalid JSON: %w", err)
	}
	if dialect, _ := root["$schema"].(string); dialect != Draft202012URI {
		return nil, fmt.Errorf("$schema is %q, want %q", dialect, Draft202012URI)
	}
	return &JSONSchema{root: root}, nil
}

// Subschema resolves a JSON Pointer (e.g. "#/properties/commands/properties/health")
// within the schema document.
func (s *JSONSchema) Subschema(pointer string) (any, error) {
	if pointer == "" || pointer == "#" {
		return s.root, nil
	}
	trimmed := strings.TrimPrefix(pointer, "#/")
	if trimmed == pointer {
		return nil, fmt.Errorf("unsupported $ref/pointer %q (must start with '#/')", pointer)
	}
	var cur any = s.root
	for _, rawToken := range strings.Split(trimmed, "/") {
		token := strings.ReplaceAll(strings.ReplaceAll(rawToken, "~1", "/"), "~0", "~")
		obj, ok := cur.(map[string]any)
		if !ok {
			return nil, fmt.Errorf("pointer %q traversed non-object at %q", pointer, token)
		}
		next, exists := obj[token]
		if !exists {
			return nil, fmt.Errorf("pointer %q not found at %q", pointer, token)
		}
		cur = next
	}
	return cur, nil
}

// ValidatePointer validates a decoded JSON value against the subschema at pointer.
func (s *JSONSchema) ValidatePointer(pointer string, value any) []string {
	sub, err := s.Subschema(pointer)
	if err != nil {
		return []string{err.Error()}
	}
	return s.validateNode(sub, value, "$", 0)
}

// ValidateBytes decodes JSON bytes and validates them against the subschema at pointer.
func (s *JSONSchema) ValidateBytes(pointer string, raw []byte) []string {
	var val any
	if err := json.Unmarshal(raw, &val); err != nil {
		return []string{fmt.Sprintf("invalid JSON document: %v", err)}
	}
	return s.ValidatePointer(pointer, val)
}

// AssertValidPointer fails the test if raw JSON bytes do not conform to the subschema at pointer.
func (s *JSONSchema) AssertValidPointer(t *testing.T, label, pointer string, raw []byte) {
	t.Helper()
	if errs := s.ValidateBytes(pointer, raw); len(errs) > 0 {
		t.Errorf("%s failed schema validation at %s:\n  - %s\ndocument: %s",
			label, pointer, strings.Join(errs, "\n  - "), strings.TrimSpace(string(raw)))
	}
}

func (s *JSONSchema) validateNode(node any, value any, path string, depth int) []string {
	if depth > 64 {
		return []string{fmt.Sprintf("%s: schema recursion depth exceeded", path)}
	}
	switch schema := node.(type) {
	case bool:
		if !schema {
			return []string{fmt.Sprintf("%s: disallowed by false schema", path)}
		}
		return nil
	case map[string]any:
		return s.validateObjectSchema(schema, value, path, depth)
	default:
		return []string{fmt.Sprintf("%s: invalid schema node type %T", path, node)}
	}
}

func (s *JSONSchema) validateObjectSchema(schema map[string]any, value any, path string, depth int) []string {
	var errs []string

	if ref, ok := schema["$ref"].(string); ok {
		target, err := s.Subschema(ref)
		if err != nil {
			errs = append(errs, fmt.Sprintf("%s: %v", path, err))
		} else {
			errs = append(errs, s.validateNode(target, value, path, depth+1)...)
		}
	}

	if typ, exists := schema["type"]; exists {
		if !matchesType(typ, value) {
			errs = append(errs, fmt.Sprintf("%s: got %s, want type %v", path, jsonTypeName(value), typ))
			return errs
		}
	}

	if cVal, exists := schema["const"]; exists {
		if !jsonEqual(cVal, value) {
			errs = append(errs, fmt.Sprintf("%s: got %v, want const %v", path, value, cVal))
		}
	}

	if enumRaw, ok := schema["enum"].([]any); ok {
		matched := false
		for _, candidate := range enumRaw {
			if jsonEqual(candidate, value) {
				matched = true
				break
			}
		}
		if !matched {
			errs = append(errs, fmt.Sprintf("%s: value %v is not in enum %v", path, value, enumRaw))
		}
	}

	if allOf, ok := schema["allOf"].([]any); ok {
		for _, sub := range allOf {
			errs = append(errs, s.validateNode(sub, value, path, depth+1)...)
		}
	}

	if anyOf, ok := schema["anyOf"].([]any); ok {
		matched := false
		for _, sub := range anyOf {
			if len(s.validateNode(sub, value, path, depth+1)) == 0 {
				matched = true
				break
			}
		}
		if !matched {
			errs = append(errs, fmt.Sprintf("%s: value did not match any branch of anyOf", path))
		}
	}

	if oneOf, ok := schema["oneOf"].([]any); ok {
		matches := 0
		for _, sub := range oneOf {
			if len(s.validateNode(sub, value, path, depth+1)) == 0 {
				matches++
			}
		}
		if matches != 1 {
			errs = append(errs, fmt.Sprintf("%s: value matched %d branches of oneOf (want exactly 1)", path, matches))
		}
	}

	switch v := value.(type) {
	case map[string]any:
		if reqRaw, ok := schema["required"].([]any); ok {
			for _, r := range reqRaw {
				name, _ := r.(string)
				if _, present := v[name]; !present {
					errs = append(errs, fmt.Sprintf("%s: missing required property %q", path, name))
				}
			}
		}
		props, _ := schema["properties"].(map[string]any)
		for k, propVal := range v {
			if propSchema, exists := props[k]; exists {
				errs = append(errs, s.validateNode(propSchema, propVal, path+"."+k, depth+1)...)
			} else if addProps, hasAdd := schema["additionalProperties"]; hasAdd {
				errs = append(errs, s.validateNode(addProps, propVal, path+"."+k, depth+1)...)
			}
		}
	case []any:
		if minItems, ok := schema["minItems"].(float64); ok && float64(len(v)) < minItems {
			errs = append(errs, fmt.Sprintf("%s: array length %d < minItems %v", path, len(v), minItems))
		}
		if maxItems, ok := schema["maxItems"].(float64); ok && float64(len(v)) > maxItems {
			errs = append(errs, fmt.Sprintf("%s: array length %d > maxItems %v", path, len(v), maxItems))
		}
		if itemSchema, exists := schema["items"]; exists {
			for i, item := range v {
				errs = append(errs, s.validateNode(itemSchema, item, fmt.Sprintf("%s[%d]", path, i), depth+1)...)
			}
		}
	case float64:
		if minVal, ok := schema["minimum"].(float64); ok && v < minVal {
			errs = append(errs, fmt.Sprintf("%s: value %v < minimum %v", path, v, minVal))
		}
		if maxVal, ok := schema["maximum"].(float64); ok && v > maxVal {
			errs = append(errs, fmt.Sprintf("%s: value %v > maximum %v", path, v, maxVal))
		}
	case string:
		if minLen, ok := schema["minLength"].(float64); ok && float64(len([]rune(v))) < minLen {
			errs = append(errs, fmt.Sprintf("%s: string length < minLength %v", path, minLen))
		}
		if maxLen, ok := schema["maxLength"].(float64); ok && float64(len([]rune(v))) > maxLen {
			errs = append(errs, fmt.Sprintf("%s: string length > maxLength %v", path, maxLen))
		}
	}

	return errs
}

func matchesType(expected any, value any) bool {
	switch t := expected.(type) {
	case string:
		return matchesSingleType(t, value)
	case []any:
		for _, item := range t {
			if name, ok := item.(string); ok && matchesSingleType(name, value) {
				return true
			}
		}
		return false
	default:
		return false
	}
}

func matchesSingleType(typ string, value any) bool {
	switch typ {
	case "null":
		return value == nil
	case "boolean":
		_, ok := value.(bool)
		return ok
	case "string":
		_, ok := value.(string)
		return ok
	case "array":
		_, ok := value.([]any)
		return ok
	case "object":
		_, ok := value.(map[string]any)
		return ok
	case "number":
		_, ok := value.(float64)
		return ok
	case "integer":
		f, ok := value.(float64)
		return ok && !math.IsNaN(f) && !math.IsInf(f, 0) && math.Trunc(f) == f
	default:
		return false
	}
}

func jsonTypeName(value any) string {
	switch v := value.(type) {
	case nil:
		return "null"
	case bool:
		return "boolean"
	case string:
		return "string"
	case []any:
		return "array"
	case map[string]any:
		return "object"
	case float64:
		if math.Trunc(v) == v {
			return "integer"
		}
		return "number"
	default:
		return fmt.Sprintf("%T", value)
	}
}

func jsonEqual(a, b any) bool {
	ab, errA := json.Marshal(a)
	bb, errB := json.Marshal(b)
	return errA == nil && errB == nil && string(ab) == string(bb)
}
