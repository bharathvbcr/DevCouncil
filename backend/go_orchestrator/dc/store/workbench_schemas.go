package store

import (
	_ "embed"
	"encoding/json"
	"fmt"
	"sync"
)

//go:embed workbench_schemas.json
var workbenchSchemasJSON []byte

// WorkbenchMethodSchema is the canonical Draft 2020-12 JSON Schema contract
// exported by dc-store for one passthrough workbench method.
type WorkbenchMethodSchema struct {
	Method       string          `json:"method"`
	ParamsSchema json.RawMessage `json:"params_schema"`
	ResultSchema json.RawMessage `json:"result_schema"`
	Errors       []string        `json:"errors"`
}

type workbenchSchemaCatalog struct {
	Schema        string                           `json:"$schema"`
	SchemaVersion int                              `json:"schema_version"`
	Methods       map[string]WorkbenchMethodSchema `json:"methods"`
}

var (
	workbenchSchemasOnce sync.Once
	workbenchSchemasMap  map[string]WorkbenchMethodSchema
	workbenchSchemasErr  error
)

// WorkbenchMethodSchemas returns a copy of the canonical JSON Schema contract
// for every method listed in WorkbenchMethods(). The source of truth lives in
// rust/dc-store/src/workbench/schemas.json and is parity-checked in unit tests.
func WorkbenchMethodSchemas() map[string]WorkbenchMethodSchema {
	workbenchSchemasOnce.Do(func() {
		var cat workbenchSchemaCatalog
		if err := json.Unmarshal(workbenchSchemasJSON, &cat); err != nil {
			workbenchSchemasErr = fmt.Errorf("store: decode embedded workbench_schemas.json: %w", err)
			return
		}
		workbenchSchemasMap = cat.Methods
	})
	if workbenchSchemasErr != nil {
		panic(workbenchSchemasErr)
	}
	out := make(map[string]WorkbenchMethodSchema, len(workbenchSchemasMap))
	for k, v := range workbenchSchemasMap {
		out[k] = WorkbenchMethodSchema{
			Method:       v.Method,
			ParamsSchema: append(json.RawMessage(nil), v.ParamsSchema...),
			ResultSchema: append(json.RawMessage(nil), v.ResultSchema...),
			Errors:       append([]string(nil), v.Errors...),
		}
	}
	return out
}
