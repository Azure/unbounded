---
title: "Agent Reference"
weight: 2
description: "Reference documentation for the unbounded-agent."
---

The agent reference covers host-side `unbounded-agent` configuration and
bootstrap behavior. The agent always runs on the host; an
[isolation mode](https://unbounded-cloud.io/reference/agent/isolation/) decides where the
node stack (containerd, kubelet, CNI, CoreDNS) runs: in a systemd-nspawn machine
(the default), directly on the host, or in a privileged OCI container
(experimental).

- [Configuration](https://unbounded-cloud.io/reference/agent/configuration/)
- [Preflight](https://unbounded-cloud.io/reference/agent/preflight/)
- [Isolation Modes](https://unbounded-cloud.io/reference/agent/isolation/): [nspawn](https://unbounded-cloud.io/reference/agent/nspawn/), [none](https://unbounded-cloud.io/reference/agent/isolation-none/) and [container](https://unbounded-cloud.io/reference/agent/isolation-container/)
