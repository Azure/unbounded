# Unbounded Certification deployment

Unbounded Certification is a Kubernetes-native GPU certification control plane built on
two CRDs (`CertificationSuite` and `CertificationRun`) and direct Argo Workflows
orchestration. The controller reserves and cordons target Nodes, snapshots the
`CertificationSuite` into an immutable `CertificationRun`, creates a script
`ConfigMap` and Argo `Workflow` DAG directly, evaluates stage measurements and
typed assertions from Argo output parameters, stamps Node certification labels
(`certification.unbounded-cloud.io/certified`), and releases Nodes cleanly.

Unbounded Certification optionally integrates with Kueue via `CertificationSuite.spec.kueue`
(`localQueue` and optional `workloadPriorityClass`), attaching Kueue queue,
priority-class, and multi-participant pod-group metadata to stage Pods so Kueue
gating works alongside Node pinning (`nodeSelector` + tolerations).

## Components

- `CertificationSuite` (`csuite`, cluster-scoped): declares node selector,
  participant count, optional Kueue config, optional retention TTL, embedded
  scripts (`spec.scripts`), and ordered/DAG stages (`spec.stages`) with
  resources, security settings, metric schemas, and typed assertions.
- `CertificationRun` (`crun`, namespaced): immutable execution snapshot created
  per admitted run, recording pinned participants (Node name + UID), the
  snapshotted `CertificationSuiteSpec`, Workflow status, per-stage verdicts,
  measurements, assertion results, and `Released` condition. Supports monotonic
  `spec.cancel` and `spec.release` controls.
- `certification-controller`: watches Nodes, `CertificationSuite`s,
  `CertificationRun`s, and owned Argo `Workflow`s; handles on-demand,
  first-entry auto-certification, and recurring scheduling; enforces Run
  retention TTL; and serves Prometheus metrics on `:8080/metrics` via
  `Service/certification-controller-metrics`.
- `certification-prometheus` (optional, enabled when `prometheusImage` is set):
  namespace-local Prometheus scraper targeting
  `certification-controller-metrics` every 15 seconds with ephemeral storage
  (24 hours / 768 MB in 1 GiB).

## Prerequisites

Argo Workflows (`Workflow.argoproj.io/v1alpha1`) must be installed in the
cluster before starting `certification-controller`. Use the pinned Helm values
in `deploy/certification/argo-values.yaml`:

```bash
helm repo add argo https://argoproj.github.io/argo-helm
helm upgrade --install argo-workflows argo/argo-workflows \
  --namespace certification --create-namespace \
  -f deploy/certification/argo-values.yaml
```

## First deployment

Create a starter manifest config:

```bash
go run ./cmd/certification/cli manifests init --output certification-manifests.yaml
```

Set a digest-pinned `controllerImage` (and optional `mode` (`burn` | `continuous`),
`prometheusImage`, `imagePullSecret`, `autoCertifySuite`, `fabricCertifySuite`,
`recurringCertifySuite`, `recurringCertifyInterval`, `holdOnFailure`) in
`certification-manifests.yaml`, then render:

```bash
go run ./cmd/certification/cli manifests render \
  --config certification-manifests.yaml
```

The Make wrapper exposes the same workflow:

```bash
make help
make certification-manifests-init CERTIFICATION_MANIFEST_INIT_CONFIG=certification-manifests.yaml
make certification-manifests CERTIFICATION_MANIFEST_CONFIG=certification-manifests.yaml
```

Environment-variable mode is also supported when `CERTIFICATION_MANIFEST_CONFIG` is
omitted:

```bash
CERTIFICATION_CONTROLLER_IMAGE=<registry>/controller@sha256:<digest> \
CERTIFICATION_MODE=burn \
CERTIFICATION_AUTO_SUITE=unbounded-gpu-certification-v1 \
CERTIFICATION_FABRIC_SUITE=unbounded-gpu-fabric-v1 \
CERTIFICATION_RECURRING_SUITE=unbounded-gpu-recurring-v1 \
CERTIFICATION_RECURRING_INTERVAL=24h \
make certification-manifests
```

Set `CERTIFICATION_IMAGE_PULL_SECRET=<secret-name>` if your cluster requires an
`imagePullSecret` for private registry pulls.

Apply the rendered CRDs and namespaced manifests:

```bash
kubectl apply -f deploy/certification/rendered/crd/
kubectl apply -f deploy/certification/rendered/
```

The install creates:

- the `CertificationSuite` and `CertificationRun` CRDs;
- the `certification` namespace (or configured `namespace`);
- `certification-controller` and `certification-workflow` ServiceAccounts and
  RBAC (including Argo `workflows` and `workflowtaskresults` permissions);
- the `certification-controller` Deployment;
- the `certification-controller-metrics` Service (unconditional); and
- optionally the `certification-prometheus` scraper when `prometheusImage` is
  configured.

## Authoring and applying suites

Author a declarative `suite.yaml` with scripts, stages or phases, matrix sweeps,
metrics, and assertions, then preview or reconcile:

```bash
certification apply -f deploy/certification/examples/suite.yaml
certification apply -f deploy/certification/examples/suite.yaml --apply
```

Export a live `CertificationSuite` back to `suite.yaml` (writing embedded
scripts into `--scripts-dir` for full round-trip fidelity), inspect runs, or
print the JSON Schema:

```bash
certification export <suite-name> --scripts-dir ./exported-scripts > suite.yaml
certification status -n certification
certification schema > suite.schema.json
```

### Stage script result contract

Stage pods mount `/results` (exposed via `CERTIFICATION_RESULTS_DIR=/results`)
and `/certification/scripts` (read-only ConfigMap). Scripts communicate structured
results through Argo output parameters read from `/results`:

- `$CERTIFICATION_RESULTS_DIR/verdict`: `Pass`, `Fail`, or `Inconclusive`
  (optional; falls back to container exit status).
- `$CERTIFICATION_RESULTS_DIR/reason`: short bounded reason string.
- `$CERTIFICATION_RESULTS_DIR/measurements.json`: JSON object of typed metric
  values (`boolean`, `integer`, `decimal`, `string`) evaluated against
  `stage.assertions`.

## Triggering runs

- **On-demand:** label any Ready, schedulable Node:

```bash
kubectl label node <node-name> \
  certification.unbounded-cloud.io/certification-request=<suite-name> --overwrite
```

- **First-entry single-node burn-in (Tier 1):** when `--auto-certify-suite=<suite-name>`
  is set on the controller, Ready schedulable Nodes matching that suite's
  selector without `certification.unbounded-cloud.io/node-certified` are admitted
  automatically.
- **Multi-node fabric qualification (Tier 2, `--mode=burn`):** when
  `--fabric-certify-suite=<suite-name>` is set, Tier-1-certified Nodes sharing a
  topology label (`topology.labelKey`) batch per group and run multi-node fabric
  qualification on every group expansion (with headless-Service rendezvous and
  optional binary bisection). In `--mode=continuous`, automatic full-group
  re-qualification is disabled (follows `continuousFabricPolicy`: `Manual` or
  `IdleAnchor`).
- **Recurring single-node checks (`--mode=continuous`):** when
  `--recurring-certify-suite=<suite-name>` and
  `--recurring-certify-interval=<duration>` are set, certified Nodes
  (`certification.unbounded-cloud.io/certified=true`) matching the suite's selector are
  re-certified with deterministic per-node UID stagger once the interval has
  elapsed since `certification.unbounded-cloud.io/last-node-run-at`.

## Terminal behavior, cancellation, and release

- `Succeeded`: stamps `certification.unbounded-cloud.io/certified=true` and
  `certification.unbounded-cloud.io/state=passed`, records `last-run` and
  `last-successful-run` annotations, uncordons participants, and removes the
  `certification.unbounded-cloud.io/run-cleanup` finalizer.
- `Failed`, `Error`, or `Canceled`: stamps
  `certification.unbounded-cloud.io/certified=false` and the corresponding `state`
  label (`failed`, `error`, or `canceled`). By default (`--hold-on-failure=false`)
  participants are released immediately; with `--hold-on-failure=true`,
  participants stay cordoned until `spec.release: true` is patched.
- Release verifies exact participant Node UID and
  `certification.unbounded-cloud.io/reservation` / `certification.unbounded-cloud.io/reservation-node-uid`
  ownership before uncordoning.

Cancel an active Run:

```bash
kubectl patch certificationrun -n certification <run-name> \
  --type=merge -p '{"spec":{"cancel":true}}'
```

Release a held terminal Run:

```bash
kubectl patch certificationrun -n certification <run-name> \
  --type=merge -p '{"spec":{"release":true}}'
```

## Observability

The controller exports Prometheus metrics on `Service/certification-controller-metrics`
(`:8080/metrics`):

- `unbounded_certification_node_status`
- `unbounded_certification_run_finished_timestamp_seconds`
- `unbounded_certification_stage_verdict`
- `unbounded_certification_measurement`
- `unbounded_certification_participant_measurement`
- `unbounded_certification_topology_waiting_nodes`


## Verification

```bash
kubectl get crd \
  certificationsuites.certification.unbounded-cloud.io \
  certificationruns.certification.unbounded-cloud.io

kubectl -n certification rollout status deployment/certification-controller
kubectl -n certification get svc certification-controller-metrics
```
