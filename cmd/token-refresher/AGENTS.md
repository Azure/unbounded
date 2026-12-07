# token-refresher

Keeps a valid bootstrap token for every Site except `cluster`. It creates a site-scoped token when the Site has none,
rotates it once 80% of `bootstraptoken.DefaultTTL` has passed, and points the Site's Machines at the current token
through `spec.kubernetes.bootstrapTokenRef`.

## Layout

- `main.go` - the `token-refresher` binary. `internal/tokenrefresher` holds its commands.
- `internal/tokenrefresher/controller/` - the config file, the controller manager and the token controller.
- `deploy/token-refresher/` - manifests. The operator embeds the rendered manifests and runs token-refresher as a
  cluster singleton while any Site enables it. It is on unless a Site sets `spec.components.tokenRefresher.enabled`
  to `false`.
- `images/token-refresher/` - the container image.

## Things to know

- The token format comes from `internal/bootstraptoken`. Do not build token Secrets here.
- Machines without a `spec.kubernetes.bootstrapTokenRef` are left alone.

## Building and testing

- `go test ./cmd/token-refresher/...` runs the tests.
- `make token-refresher` builds the binary after lint and tests, and `make token-refresher-build` builds it without
  them.
- `make token-refresher-manifests` renders the manifests, and `make image-token-refresher-local` builds the image.
