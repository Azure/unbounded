# Public Hugging Face origin for Racer

This example serves **one public model and revision per cache**. It is not a
new `spec.origin` type. The adapter follows redirects upstream and returns
only Racer metadata or a validated page on the origin socket. No token is
needed or forwarded. Private and gated models are out of scope.

Use Linux, Python 3.11 or newer, the matching Racer Python client and system
CA certificates. Run these examples from the checkout root. Use a dedicated
ClusterCache named `hf-models` created **without** `spec.origin`. Do not
repurpose an Azure or Gantry cache. Configure the same model and revision on
every eligible owner. Prefer a commit hash over `main` for repeatable loads.

1. Check the adapter offline with pytest. The fixture uses temporary Unix
   sockets and loopback HTTP in place of the external TLS connection.
   `make racer-python-test` also runs these tests on Python 3.11 or newer.

   ```sh
   mkdir -p tmp && TMPDIR="$PWD/tmp" PYTHONPATH=clients/python/racer/src python3 -B -m pytest -q -p no:cacheprovider demo/racer-huggingface
   # Expect: all adapter tests pass without a cluster or access to the Hub.
   ```

2. On each owner, mount just the existing cache origin directory at its
   canonical location. Run as UID/GID 65532. Set `CACHE_UID` to the
   ClusterCache's `metadata.uid` (not its name or the pod UID).

   ```sh
   PYTHONPATH=clients/python/racer/src python3 -B demo/racer-huggingface/origin.py \
     hf-models "${CACHE_UID:?set the cache UID}" \
     deepseek-ai/DeepSeek-V4.1-Flash-1214 1589ebaad349c28fa53ee02584ff0b48c1728522
   # Expect: the process stays in the foreground and binds the private origin socket.
   ```

3. In a reader with the cache's **client** socket mounted, check metadata and
   a pinned range. The bucket is the owner and the key is
   `model/resolve/revision/file`. This also gives the vLLM prefix
   `racer://hf-models/deepseek-ai/DeepSeek-V4.1-Flash-1214/resolve/1589ebaad349c28fa53ee02584ff0b48c1728522`.
   Each path segment may contain ASCII letters, digits, dots, hyphens and underscores, except
   `.` and `..` alone. Do not use a signed URL as a key.

   ```sh
   PYTHONPATH=clients/python/racer/src python3 -B - <<'PY'
   import racer
   client = racer.Client(cache="hf-models")
   req = racer.object_request(
       "deepseek-ai",
       "DeepSeek-V4.1-Flash-1214/resolve/1589ebaad349c28fa53ee02584ff0b48c1728522/model-00046-of-00048.safetensors",
   )
   meta = client.stat(req)
   data = client.read(req, offset=0, length=16, if_match=meta.etag)
   print(meta.size, len(data))
   PY
   # Expect: the file size followed by 16.
   ```

## Limits and troubleshooting

- **Bind failed:** verify the owned `0700` directory, user and cache name.
  Use lowercase DNS labels of at most 63 characters each, 82 characters total.
  The adapter never replaces an existing socket. After a crash, confirm that
  no owner is listening before manually removing a stale socket.
- **403 or 503:** check public access, canonical key, cache UID and placement.
  Never supply a Hub token. The adapter allows 32 connections, with 5 seconds
  to send headers. It admits up to 16 page reads (one 16 MiB page each) and
  4 independent metadata requests. Disconnects cancel upstream work. Overload
  or expiry of the 60-second operation deadline before a response yields 503.
- **412:** the final strong ETag changed or a pinned version disappeared.
  Use an immutable revision. Metadata is fresh for 60 seconds.
- **502:** check system trust roots and HTTPS egress on port 443. The adapter
  allows only these exact hosts: `huggingface.co`, `cas-bridge.xethub.hf.co`,
  `us.aws.cdn.hf.co`, `cdn-lfs.huggingface.co`, `cdn-lfs.hf.co`,
  `cdn-lfs-us-1.hf.co` and `cdn-lfs-eu-1.hf.co`. Redirect URLs cannot include
  user information or an explicit port. Each GET or HEAD allows up to five
  redirects. If an unpinned first-page GET returns 416 with `Content-Range: bytes */0`,
  one HEAD starts at the original URL to confirm the object is empty.
  Any Content-Length must be a canonical decimal, even on redirects and errors.
  Final responses must have a strong ETag and fixed length. Page reads require
  exact single-range 206 responses. Redirect metadata is not a substitute for
  a validated response.
  Do not log signed URLs or relax the origin socket protocol to debug this.
