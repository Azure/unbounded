# internal/

Shared code that no single component owns.

## What can go here

Three kinds of package:

- **Conventions, `internal/<name>`:** something every component must do the same way. The approved conventions are the
  build version (`version`), the log format (`logger`), the system namespace (`systemns`) and the bootstrap-token format
  (`bootstraptoken`). Ask before adding one, and add it to the `conventions` rule in `.golangci.yaml`.
- **Helpers, `internal/helpers/<name>`:** small functions or constants that two or more components use. Read
  `internal/helpers/AGENTS.md` first.
- **Named exceptions:** shared code that would otherwise belong under `cmd/`, but that a public library in `pkg/` needs,
  and `pkg/` may not import `cmd/`. Ask before adding one.
  - `provision`, `hostroot`, `agentartifacts`, `executil` and `fsutil`: the agent uses them, and `pkg/agent` imports
    them. kubectl-unbounded, machina, metalman and `pkg/machineops` also use `provision`.
  - `registryauth`: the registry-auth policy that the operator and kubectl-unbounded write and node agents read through
    `pkg/agent`.
  - `machineconfigs` and `racerobject`: waiting on their owners to decide where they go.

## Where new code goes

Use the first rule that fits:

1. It is part of a CRD or other API type: `api/`.
2. One component uses it: keep it in that component.
3. If one component writes an annotation and another reads it, the writer defines the key. Both use that definition.
   The same rule applies to message formats and shared validation rules: import the owner's definition, not a copy.
4. Every component must agree on it and none owns it: `internal/<name>`.
5. It is a small function or constant that two or more components use and none owns: `internal/helpers/<name>`.

If nothing fits, each component may keep a short private copy.

A component keeps its private code in `cmd/<component>/internal/`. When another component needs some of it, the owner
exports a small package under `cmd/<component>/`, such as `cmd/unbounded-operator/crds`. "Components" in the root
`AGENTS.md` has the layout.

## Rules for conventions

- One convention per package, named for it. Not `util`, `common`, `helpers`, `misc`, `shared`, `types` or `kube`, and
  nothing ending in `util`.
- It may import only `api/`, `internal/helpers/`, the standard library and third-party modules.
- Its package comment says what the convention is and why every component follows it.

Named exceptions may import `pkg/`, but nothing under `internal/` may import `cmd/`. `make lint` checks it.
