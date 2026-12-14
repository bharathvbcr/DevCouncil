// Command gen generates Go wire types for package dcgrep from the canonical
// JSON Schema exported by rust/dc-grep at backend/contracts/dcgrep.schema.json.
//
// Usage:
//
//	go run ./gen          # regenerate ../wire_gen.go
//	go run ./gen --check  # fail if ../wire_gen.go differs from fresh output
package main

import (
	"bytes"
	"encoding/json"
	"flag"
	"fmt"
	"go/format"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
)

type schemaDoc struct {
	SchemaVersion int                    `json:"x-dcgrep-schema-version"`
	Defs          map[string]*schemaNode `json:"$defs"`
}

type schemaNode struct {
	Type                 any                    `json:"type"`
	Format               string                 `json:"format"`
	Ref                  string                 `json:"$ref"`
	Description          string                 `json:"description"`
	Properties           map[string]*schemaNode `json:"properties"`
	Required             []string               `json:"required"`
	Items                *schemaNode            `json:"items"`
	AdditionalProperties json.RawMessage        `json:"additionalProperties"`
}

// goTypeName maps canonical JSON Schema $defs names to package dcgrep's Go names.
var goTypeName = map[string]string{
	"ErrorResponse":      "ErrorResponse",
	"HealthCapabilities": "HealthCapabilities",
	"HealthLimits":       "HealthLimits",
	"HealthResponse":     "HealthResult",
	"Hit":                "Match",
	"IndexRequest":       "IndexRequest",
	"IndexResponse":      "IndexResult",
	"LeftOut":            "LeftOut",
	"ListRequest":        "ListRequest",
	"ListResponse":       "ListResult",
	"RankedHit":          "RankedFile",
	"RankedRequest":      "RankedRequest",
	"RankedResponse":     "RankedResult",
	"Request":            "Request",
	"Response":           "Result",
	"SearchIndex":        "SearchIndex",
	"Skipped":            "Skipped",
}

// responseEnvelopeDefs receive a synthesized `Error string` field so a single
// json.Unmarshal decodes both success responses and `{"ok":false,"error":...}`.
var responseEnvelopeDefs = map[string]bool{
	"HealthResponse": true,
	"IndexResponse":  true,
	"ListResponse":   true,
	"RankedResponse": true,
	"Response":       true,
}

var requestDefs = map[string]bool{
	"IndexRequest":  true,
	"ListRequest":   true,
	"RankedRequest": true,
	"Request":       true,
}

func main() {
	check := flag.Bool("check", false, "verify wire_gen.go matches fresh generator output without writing")
	schemaFlag := flag.String("schema", "", "path to dcgrep.schema.json (defaults to repo backend/contracts/dcgrep.schema.json)")
	outFlag := flag.String("out", "", "path to wire_gen.go (defaults to ../wire_gen.go)")
	flag.Parse()

	_, thisFile, _, ok := runtime.Caller(0)
	if !ok {
		fatalf("could not locate generator source path")
	}
	genDir := filepath.Dir(thisFile)
	pkgDir := filepath.Dir(genDir)
	schemaPath := *schemaFlag
	if schemaPath == "" {
		schemaPath = filepath.Clean(filepath.Join(pkgDir, "..", "..", "..", "contracts", "dcgrep.schema.json"))
	}
	outPath := *outFlag
	if outPath == "" {
		outPath = filepath.Join(pkgDir, "wire_gen.go")
	}

	raw, err := os.ReadFile(schemaPath)
	if err != nil {
		fatalf("reading schema %s: %v", schemaPath, err)
	}
	generated, err := generate(raw)
	if err != nil {
		fatalf("generating Go wire types: %v", err)
	}

	if *check {
		existing, err := os.ReadFile(outPath)
		if err != nil {
			fatalf("reading %s: %v\nRegenerate with: go -C backend/go_orchestrator generate ./dc/dcgrep", outPath, err)
		}
		normalized := bytes.ReplaceAll(existing, []byte("\r\n"), []byte("\n"))
		if !bytes.Equal(normalized, generated) {
			fatalf("%s is stale relative to %s\nRegenerate with: go -C backend/go_orchestrator generate ./dc/dcgrep", outPath, schemaPath)
		}
		return
	}

	if err := os.WriteFile(outPath, generated, 0o644); err != nil {
		fatalf("writing %s: %v", outPath, err)
	}
}

func generate(schemaBytes []byte) ([]byte, error) {
	var doc schemaDoc
	if err := json.Unmarshal(schemaBytes, &doc); err != nil {
		return nil, fmt.Errorf("parse schema JSON: %w", err)
	}
	if len(doc.Defs) == 0 {
		return nil, fmt.Errorf("schema contains no $defs")
	}

	defNames := make([]string, 0, len(doc.Defs))
	for name := range doc.Defs {
		defNames = append(defNames, name)
	}
	sort.Strings(defNames)

	var buf bytes.Buffer
	buf.WriteString("// Code generated from backend/contracts/dcgrep.schema.json by dc/dcgrep/gen; DO NOT EDIT.\n\n")
	buf.WriteString("package dcgrep\n\n")

	if doc.SchemaVersion > 0 {
		fmt.Fprintf(&buf, "// SchemaVersion must match dcgrep's. A mismatch is refused rather than decoded\n")
		fmt.Fprintf(&buf, "// through the wrong shape.\n")
		fmt.Fprintf(&buf, "const SchemaVersion = %d\n\n", doc.SchemaVersion)
	}

	for _, defName := range defNames {
		def := doc.Defs[defName]
		goName, ok := goTypeName[defName]
		if !ok {
			goName = defName
		}

		if desc := firstLine(def.Description); desc != "" {
			fmt.Fprintf(&buf, "// %s: %s\n", goName, desc)
		} else {
			fmt.Fprintf(&buf, "// %s is generated from $defs.%s.\n", goName, defName)
		}
		fmt.Fprintf(&buf, "type %s struct {\n", goName)

		required := make(map[string]bool, len(def.Required))
		for _, r := range def.Required {
			required[r] = true
		}

		propNames := make([]string, 0, len(def.Properties))
		for propName := range def.Properties {
			propNames = append(propNames, propName)
		}
		sort.Strings(propNames)

		wroteError := false
		for _, propName := range propNames {
			prop := def.Properties[propName]
			fieldName := goFieldName(propName)
			goType, err := resolveGoType(propName, prop)
			if err != nil {
				return nil, fmt.Errorf("%s.%s: %w", defName, propName, err)
			}
			tag := propName
			if (requestDefs[defName] && !required[propName]) || (defName == "Hit" && propName == "line_truncated") {
				tag += ",omitempty"
			}
			fmt.Fprintf(&buf, "\t%s %s `json:\"%s\"`\n", fieldName, goType, tag)
			if propName == "ok" && responseEnvelopeDefs[defName] {
				fmt.Fprintf(&buf, "\tError string `json:\"error,omitempty\"`\n")
				wroteError = true
			}
		}
		if responseEnvelopeDefs[defName] && !wroteError {
			fmt.Fprintf(&buf, "\tError string `json:\"error,omitempty\"`\n")
		}
		buf.WriteString("}\n\n")
	}

	formatted, err := format.Source(buf.Bytes())
	if err != nil {
		return nil, fmt.Errorf("gofmt generated source: %w\n%s", err, buf.String())
	}
	return bytes.ReplaceAll(formatted, []byte("\r\n"), []byte("\n")), nil
}

func resolveGoType(propName string, node *schemaNode) (string, error) {
	if node.Ref != "" {
		refName := strings.TrimPrefix(node.Ref, "#/$defs/")
		if mapped, ok := goTypeName[refName]; ok {
			return mapped, nil
		}
		return refName, nil
	}
	primary := primaryType(node.Type)
	switch primary {
	case "string":
		return "string", nil
	case "boolean":
		return "bool", nil
	case "number":
		return "float64", nil
	case "integer":
		switch propName {
		case "input_bytes":
			return "int64", nil
		case "max_file_bytes":
			return "uint64", nil
		default:
			return "int", nil
		}
	case "array":
		if node.Items == nil {
			return "[]any", nil
		}
		elem, err := resolveGoType(propName, node.Items)
		if err != nil {
			return "", err
		}
		return "[]" + elem, nil
	case "object":
		if len(node.AdditionalProperties) > 0 {
			var valNode schemaNode
			if err := json.Unmarshal(node.AdditionalProperties, &valNode); err == nil && (valNode.Ref != "" || valNode.Type != nil) {
				valType, err := resolveGoType(propName, &valNode)
				if err != nil {
					return "", err
				}
				return "map[string]" + valType, nil
			}
		}
		return "map[string]any", nil
	default:
		return "", fmt.Errorf("unsupported schema type %v", node.Type)
	}
}

func primaryType(t any) string {
	switch v := t.(type) {
	case string:
		return v
	case []any:
		for _, item := range v {
			if s, ok := item.(string); ok && s != "null" {
				return s
			}
		}
	}
	return ""
}

func goFieldName(snake string) string {
	parts := strings.Split(snake, "_")
	var b strings.Builder
	for _, p := range parts {
		switch p {
		case "":
			continue
		case "ok":
			b.WriteString("OK")
		case "id":
			b.WriteString("ID")
		default:
			b.WriteString(strings.ToUpper(p[:1]) + p[1:])
		}
	}
	return b.String()
}

func firstLine(s string) string {
	s = strings.TrimSpace(s)
	if idx := strings.IndexByte(s, '\n'); idx >= 0 {
		s = s[:idx]
	}
	return strings.TrimSpace(s)
}

func fatalf(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "dcgrep-gen: "+format+"\n", args...)
	os.Exit(1)
}
