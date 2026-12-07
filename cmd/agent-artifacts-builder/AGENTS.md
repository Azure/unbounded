# agent-artifacts-builder

Builds the offline bootstrap bundles that the unbounded agent installs air-gapped hosts from: `kubelet`, `kubectl` and
`kube-proxy`, containerd, runc, the CNI plugins, crictl, CoreDNS and container images, plus the rootfs images. It
packs them as upload-ready archives and can push them as OCI bundles. `build` makes them, `validate-oci` checks a
pushed bundle, and `resolve-publish-inputs` resolves the `agent-artifacts` workflow's inputs.

## Relationship to the agent

The agent consumes these bundles. Their format is defined in `pkg/agent/bootstrapartifacts`, and the agent's offline
install reads them through `pkg/agent/goalstates`. A change to the format usually touches this tool and the agent
together, so read `cmd/agent/AGENTS.md` and `pkg/agent/AGENTS.md` too. The agent's kind e2e builds this tool to test
offline bootstrap.

## Layout

- `main.go` - the binary and its commands.
- `internal/artifacts/` - downloads, verifies and packs the artifacts.
- `kubernetes-versions.txt` and `rootfs-images.txt` - the Kubernetes versions and rootfs images to publish when the
  workflow's inputs name none. The binary embeds them.

## Building and testing

- `go test ./cmd/agent-artifacts-builder/...` runs the tests.
- `make agent-artifacts-builder` builds it after lint and tests, and `make agent-artifacts-builder-build` builds it
  without them.
- Releases ship it with GoReleaser, and the `agent-artifacts` workflow uses it to publish bundles.
