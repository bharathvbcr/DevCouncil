module github.com/bharathvbcr/DevCouncil/backend/go_orchestrator

go 1.27.4

require (
	github.com/bharathvbcr/DevCouncil/backend/llm v0.0.0
	github.com/bharathvbcr/gusset v0.0.0
)

require golang.org/x/sys v0.51.0 // indirect

replace github.com/bharathvbcr/DevCouncil/backend/llm => ../llm

replace github.com/bharathvbcr/gusset => ../../../gusset
