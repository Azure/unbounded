# pkg/agent

The agent's public library. The unbounded agent (`cmd/agent`) and the AKS Flex Node agent (Azure/AKSFlexNode) both build
on it: the bootstrap phases, the isolation backends, goal states, the agent configuration and the daemon's building
blocks. `cmd/agent/AGENTS.md` describes the agent as a whole.

## Rules

- The exported API is a contract with AKS Flex Node, which requires a released version of this module. Before you
  remove, rename or change an export, search AKS Flex Node for it.
- Add code here only when AKS Flex Node or another `pkg/agent` package needs it. Code that only the unbounded agent
  uses goes in `cmd/agent/internal/`. A package here may move there once neither AKS Flex Node nor another `pkg/agent`
  package imports it.
- `pkg/agent/internal/` holds helpers private to this library.
- Nothing here may import `cmd/`. `make lint` checks it.

## Testing

- `go test ./pkg/agent/...` runs the tests. The kind e2e suites in `hack/agent/e2e-kind` exercise the library through
  the unbounded agent.
