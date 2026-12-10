package testsupport

import "testing"

func TestJSONSchemaValidatorCoreDraft202012(t *testing.T) {
	raw := []byte(`{
		"$schema": "https://json-schema.org/draft/2020-12/schema",
		"$defs": {
			"Item": {
				"type": "object",
				"required": ["id", "count"],
				"properties": {
					"id": {"type": "string"},
					"count": {"type": "integer", "minimum": 0},
					"note": {"type": ["string", "null"]}
				}
			}
		},
		"type": "object",
		"properties": {
			"commands": {
				"type": "object",
				"properties": {
					"list": {
						"type": "object",
						"required": ["ok", "items"],
						"properties": {
							"ok": {"type": "boolean"},
							"items": {"type": "array", "items": {"$ref": "#/$defs/Item"}}
						}
					}
				}
			}
		}
	}`)
	schema, err := ParseJSONSchema(raw)
	if err != nil {
		t.Fatalf("ParseJSONSchema: %v", err)
	}

	// Valid document with an additive extra field (additive-only v1 contract).
	if errs := schema.ValidateBytes("#/properties/commands/properties/list",
		[]byte(`{"ok":true,"items":[{"id":"a","count":1,"note":null}],"extra_v1_field":123}`)); len(errs) > 0 {
		t.Fatalf("expected valid document to pass, got: %v", errs)
	}

	// Missing required field must fail.
	if errs := schema.ValidateBytes("#/properties/commands/properties/list",
		[]byte(`{"ok":true}`)); len(errs) == 0 {
		t.Fatal("expected missing required property 'items' to fail")
	}

	// Wrong type in nested $ref must fail.
	if errs := schema.ValidateBytes("#/properties/commands/properties/list",
		[]byte(`{"ok":true,"items":[{"id":"a","count":-1}]}`)); len(errs) == 0 {
		t.Fatal("expected count=-1 (< minimum 0) to fail")
	}
}
