# Certification API

The Signal API defines three provider-neutral certification resources:

- `CertificationSuite` describes an ordered set of checks.
- `CertificationProfile` selects participants and a suite.
- `CertificationRun` pins the resolved profile, suite, participants, scripts,
  and runner inputs for one execution.

Install the CRDs:

```sh
kubectl apply -k deploy/signal/crd
```

The generic objects in `deploy/signal/examples/certification.yaml` demonstrate
the schema. A controller is not included, so the example only creates API
objects and does not execute the run.
