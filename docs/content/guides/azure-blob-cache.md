---
title: "Cache Azure Blob Storage with Racer"
weight: 10
description: "Read blobs from an Azure Blob container through the Racer cache."
---

{{< callout type="warning" >}}
Racer is pre-release. Its APIs, flags, and on-disk formats may change without a
migration path. Cached data is disposable; Racer is not durable storage. See the
[Racer reference](https://unbounded-cloud.io/reference/racer/) for upgrade notes.
{{< /callout >}}

This guide sets up a Racer cache in front of an Azure Blob container. Your pods
then read blobs from a local endpoint at `http://127.0.0.1:8080`. The first read
of a blob fetches it from Azure. Later reads come from the cache.

The cache runs on your existing nodes, so you need no extra cache servers. The
Racer dataplane reads Azure itself, so there is no separate origin process.
Racer splits each blob into 16 MiB pages. Each page is read from Azure only
by its few owner nodes, even when every node reads it. Apps keep using the Azure Blob or S3 SDK they already use and change only
settings: the endpoint, plus
[path-style addressing and checksum settings](https://unbounded-cloud.io/reference/racer-object/#s3-api)
for S3.

## Before You Start

- A cluster with the Unbounded operator. Install the `kubectl unbounded` plugin
  (see the [CLI reference](https://unbounded-cloud.io/reference/cli/)), then run
  `kubectl unbounded install --timeout=5m`.
- Kubernetes 1.30 or later.
- Linux nodes that meet the Racer
  [node requirements](https://unbounded-cloud.io/reference/racer/#node-requirements).
- An Azure storage account with a container of block blobs. The example below
  reads a public container, so you can skip this to try it out.
- Permission to create ClusterCaches.
- An application namespace that allows hostPath volumes. Pod Security Admission
  at the `baseline` or `restricted` level rejects the pods in this guide.

Examples use the default operator namespace, `unbounded-system`. Use your own
installation namespace if different.

## 1. Create the Cache

This example reads the public `mnist` container from Azure Open Datasets:

```bash
kubectl apply -f - <<'EOF'
apiVersion: racer.unbounded-cloud.io/v1alpha1
kind: ClusterCache
metadata:
  name: racer-object
spec:
  origin:
    azure:
      containerURL: https://azureopendatastorage.blob.core.windows.net/mnist
EOF
```

| Field | Set it to |
|-------|-----------|
| `metadata.name` | Any name. Pods name it in the `racer.unbounded-cloud.io/object-cache` annotation. This guide uses `racer-object`. |
| `spec.origin.azure.containerURL` | The one container pods may read, such as `https://ACCOUNT.blob.core.windows.net/CONTAINER`. You cannot change it later. |

You also cannot remove `spec.origin` later. To read another container or
account, create another ClusterCache.

Wait for the cache to start:

```bash
kubectl -n unbounded-system rollout status daemonset/racer --timeout=5m
```

If the command reports that the DaemonSet does not exist, wait a few seconds
and run it again.

Racer elects its control seats from the dataplane pods. There is no separate
controller Deployment to wait for. To inspect the election, run:

```bash
kubectl -n unbounded-system get leases -l racer.unbounded-cloud.io/control=true
```

### Private Containers

For a private container, give an Azure identity the **Storage Blob Data Reader**
role on the account or container. Then add a `credential` to
`spec.origin.azure`. Pick one of the options below. SAS tokens and shared keys
are not supported.

All caches on a node share one Racer pod, so the identity is set per cache but
runs as that pod.

**Managed identity on the nodes.** Racer gets a token from the node's Azure
Instance Metadata Service (IMDS). Attach the identity to every Racer node. With
one identity, `default: {}` is enough. With several user-assigned identities,
pick one by client ID:

```yaml
    azure:
      containerURL: https://ACCOUNT.blob.core.windows.net/CONTAINER
      credential:
        default:
          clientID: 00000000-0000-0000-0000-000000000000
```

**Workload identity.** Racer exchanges a token for its own ServiceAccount,
`racer` in the operator namespace, for a Microsoft Entra token. No webhook is
needed.

```yaml
    azure:
      containerURL: https://ACCOUNT.blob.core.windows.net/CONTAINER
      credential:
        workloadIdentity:
          clientID: 00000000-0000-0000-0000-000000000000
          tenantID: 00000000-0000-0000-0000-000000000000
```

`tenantID` is required. A ClusterCache created by an older release may omit
it; until you add it, the operator reports `RacerReady=False` with reason
`MissingTenantID` and the dataplane leaves that cache out of the catalog while
other caches keep working.

Then let the identity trust the Racer ServiceAccount. Do this once per identity,
not once per cache:

```bash
az identity federated-credential create \
  --name racer \
  --identity-name "$IDENTITY_NAME" \
  --resource-group "$RESOURCE_GROUP" \
  --issuer "$CLUSTER_OIDC_ISSUER" \
  --subject system:serviceaccount:unbounded-system:racer \
  --audience api://AzureADTokenExchange
```

If you upgrade from a version that ran a `racer-origin-<cache>` DaemonSet per
cache, add this credential before you upgrade. See
[Upgrading from per-cache origin DaemonSets](https://unbounded-cloud.io/reference/racer/#upgrading-from-per-cache-origin-daemonsets).

Any cache that names this identity can read what the identity can read.
Limit who can create ClusterCaches accordingly.

For all fields, see
[Azure origin](https://unbounded-cloud.io/reference/racer/#azure-origin).

## 2. Deploy an Application

To use the cache, add one label and two annotations to your pod:

```bash
kubectl create namespace racer-object-example
kubectl -n racer-object-example apply -f - <<'EOF'
apiVersion: v1
kind: Pod
metadata:
  name: racer-object-example
  labels:
    racer.unbounded-cloud.io/object-sidecar: enabled
  annotations:
    racer.unbounded-cloud.io/object-cache: racer-object
    racer.unbounded-cloud.io/object-api: azure
spec:
  containers:
    - name: app
      image: curlimages/curl:8.20.0
      command: ["sleep", "infinity"]
EOF
```

| Annotation | Set it to |
|------------|-----------|
| `object-cache` | The ClusterCache name from step 1. Required. |
| `object-api` | `azure`, so pods use the Azure Blob API. |

For a Deployment, StatefulSet, or Job, put the label and annotations on the pod
template. Changes apply only to new pods, so restart existing workloads after you
add them. Do not use the `unbounded-system` namespace.

## 3. Read a Blob

Read a blob from the example container:

```bash
kubectl -n racer-object-example wait --for=condition=Ready pod/racer-object-example --timeout=5m
kubectl -n racer-object-example exec racer-object-example -c app -- sh -c \
  'curl --fail --show-error --path-as-is --max-time 300 -o /tmp/obj \
    http://127.0.0.1:8080/mnist/t10k-labels-idx1-ubyte.gz && sha256sum /tmp/obj'
```

The output starts with `f7ae60f92e00ec6debd23a6088c31dbd2371eca3ffa0defaefb259924204aec6`.
Run it again. The second read comes from the cache. If the first read returns
`503`, the cache is still starting on that node. Wait a few seconds and retry.

The URL form is `http://127.0.0.1:8080/CONTAINER/BLOB`, with no account name.

{{< callout type="warning" >}}
The local endpoint does not check credentials. Any process in the pod can read
any blob in the cache's container. Do not expose it outside the pod.
{{< /callout >}}

## Using the Azure SDK

Create an anonymous client with `http://127.0.0.1:8080` as the service URL. Do
not give it real credentials. In Go:

```go
client, err := azblob.NewClientWithNoCredential("http://127.0.0.1:8080", nil)
if err != nil {
    return err
}
response, err := client.DownloadStream(ctx, "mnist", "t10k-labels-idx1-ubyte.gz", nil)
if err != nil {
    return err
}
defer response.Body.Close()
```

Only reads of single blobs work. Listing and writes do not. See
[Client APIs](https://unbounded-cloud.io/reference/racer-object/#client-apis) for details.

## If Something Fails

**The pod is not created.** The error from `kubectl apply` gives the reason. For
a workload, run `kubectl describe` on the ReplicaSet, StatefulSet, or Job.

**A read fails.** Check the logs:

```bash
kubectl -n racer-object-example logs racer-object-example -c racer-object
kubectl -n unbounded-system logs daemonset/racer
```

Common errors:

- `403`: the container in the URL is not the one in
  `spec.origin.azure.containerURL`, or the identity
  cannot read the blob.
- `404`: the blob does not exist.
- `501`: the client sent a header or option that is not supported.
- `503`: the cache is not ready on that node.

## Clean Up

```bash
kubectl delete namespace racer-object-example
kubectl delete clustercache racer-object
```

If you recreate the ClusterCache, it starts empty.

## Next Steps

- [racer-object reference](https://unbounded-cloud.io/reference/racer-object/): all
  options, including S3 support.
- [Racer reference](https://unbounded-cloud.io/reference/racer/): ClusterCache fields, cache
  sizing, and metrics.
