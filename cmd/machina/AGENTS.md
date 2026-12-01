# machina

Machina provisions remote Linux machines over SSH. For each `Machine` with SSH details, it checks that the host is
reachable, connects directly or through a bastion, and runs an install script that installs the unbounded agent and
joins the node with a bootstrap token. It then waits for the Machine's `Node` and moves the Machine through its
phases. Machina also keeps versioned snapshots of
`MachineConfiguration`s, resolves each Machine's configuration to a version, approves the agent daemons' certificate
requests, and reports the `IsolationDrift` condition. `docs/content/concepts/overview.md` and
`docs/content/guides/ssh.md` cover usage.

## Layout

- `main.go` - the `machina` binary. `internal/machina` builds its root command, with the `controller` and `version`
  subcommands.
- `internal/controller/` - the config file, the controller manager, the reconcilers and the daemon CSR approver.
- `api/machina/v1alpha3/` - the API types. `make generate` writes their CRDs into `deploy/machina/crd/`.
- `deploy/machina/` - manifests. The operator embeds the rendered manifests and runs machina as a cluster singleton
  whenever any Site exists. It manages `apiServerEndpoint` in the `machina-config` ConfigMap.
- `images/machina/` - the container image.

## Things to know

- Machina's RBAC is written by hand in `deploy/machina/02-rbac.yaml.tmpl`. Nothing generates RBAC from the
  `+kubebuilder:rbac` markers in `internal/controller`.
- Machina reads ConfigMaps only in `kube-public`, through the uncached clientset. The operator's
  `TestMachinaControllerRoleGrantsNoConfigMapAccess` fails if the `machina-controller` Role grants ConfigMaps.
- The manager caches Secrets only in `kube-system` and machina's own namespace, so reading a Secret in any other
  namespace through the manager's client fails. Use the API reader or the clientset there.

## Building and testing

- `go test ./cmd/machina/...` runs the tests.
- `make machina` builds the binary after lint and tests, and `make machina-build` builds it without them.
- `make machina-manifests` renders the manifests, and `make image-machina-local` builds the image.
- `make machina-run` replaces the in-cluster machina with a locally built binary, using the cluster's `machina-config`.
