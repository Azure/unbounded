# unbounded-operator

The operator installs and runs the other components in a cluster. It reconciles each Site into the components that Site
needs: cluster singletons such as net, machina, gantry, token-refresher and racer, and metalman per Site. At startup it
installs the CRDs it owns. Its legacy reaper migrates state from the namespaces earlier releases used into
`unbounded-system`, then deletes them. kubectl-unbounded's `install` command deploys it.

## Layout

- `main.go` - the `unbounded-operator` binary. It bootstraps the CRDs, then starts the CRD controller, gantry's
  registry auth reconciler, the Site reconciler, the legacy reaper and the Racer object sidecar admission webhook.
  Controllers run on the leader only; every replica serves the webhook. `--reap-legacy-resources=false`, or
  `UNBOUNDED_REAP_LEGACY_RESOURCES=false` without the flag, turns the reaper off.
- `internal/operator/` - the Site reconciler and its component registry, the CRD bootstrap and controller, and the
  legacy reaper.
- `internal/component/` - the contract every component implements, `ClusterComponent` or `SiteComponent`, and the
  shared apply, status and watch machinery.
- `internal/components/<name>/` - one package per component it installs. `internal/racer/workload` builds the racer
  dataplane DaemonSet, and `internal/racer/injector` is the Racer object sidecar and client socket admission handler.
- `internal/webhookcert/` - the webhook's serving certificate: a self-signed CA and serving key pair kept in a Secret,
  shared by every replica, and the controller that sets the webhook configuration's caBundle.
- `e2e/` - kind-based tests of the legacy reaper and migration, and of component workload overrides, behind the `e2e`
  build tag.
- `deploy/unbounded-operator/` - the Helm chart. `make unbounded-operator-manifests` renders it into
  `deploy/unbounded-operator/rendered`, which kubectl-unbounded's `install` embeds and the operator's tests read.

Other components and tests import these packages:

- `crds/` - the CRDs the operator installs at startup, and how long that may take. kubectl-unbounded's `install`
  checks them, and the chart's test checks that the startup probe outlasts the bootstrap.
- `legacyns/` - the namespaces the reaper deletes. kubectl-unbounded refuses to install into them.
- `confighash/` - the ConfigMap hash the operator stamps on workloads. `e2e/racer` predicts the stamped value with it.
- `override/` - parses and validates component workload overrides. kubectl-unbounded's `overrides` commands use it.
- `manifesttest/` - stops tests that read embedded manifests from running before `make *-manifests` has rendered them.

## Things to know

- To add a component, implement `component.ClusterComponent` or `component.SiteComponent` under
  `internal/components/`, then add it to `DefaultRegistry`. Add its images to `componentImages` in
  `internal/operator`'s image coverage test. Its rendered-image cross-check must enable the component and seed any
  cluster prerequisites so its plan renders workloads, including conditional images and init containers. Images
  pinned to third-party references are excluded. The verified inventory feeds the deploy workflow and release BOM
  checks. The nightly workflow's `component-images` job and its deploy job's rollout wait need entries too.
- Write access to the overrides ConfigMap is equivalent to cluster-admin; see the `override` package comment.
- The chart's startup probe must outlast `crds.BootstrapTimeout`, because the health server binds only after the CRD
  bootstrap. `deploy/unbounded-operator`'s render test checks it.

## Building and testing

- `go test ./cmd/unbounded-operator/...` runs the unit tests. Packages that read embedded manifests fail at once,
  naming the `make *-manifests` targets to run, until those manifests are rendered. `make test` renders them first.
- `make unbounded-operator` builds the binary after lint and tests, and `make unbounded-operator-build` builds it
  without them.
- `make racer-envtest` runs the racer component's tests against a real API server. Set `KUBEBUILDER_ASSETS` first.
- `go test -tags=e2e ./cmd/unbounded-operator/e2e/...` runs the kind tests. They need `kind`, `kubectl` and Docker.
  The `operator-e2e-kind` workflow runs them.
- `make image-unbounded-operator-local` builds the image.
