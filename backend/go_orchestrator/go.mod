module github.com/bharathvbcr/DevCouncil/backend/go_orchestrator

go 1.27.5

require (
	github.com/bharathvbcr/flagreg v0.0.0
	github.com/bharathvbcr/gusset v0.0.0
)

replace github.com/bharathvbcr/flagreg => ../../pkg/flagreg

replace github.com/bharathvbcr/gusset => ../../../gusset
