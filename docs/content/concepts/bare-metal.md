---
title: "Bare Metal Provisioning"
weight: 3
description: "How metalman PXE-boots bare-metal servers and joins them to your cluster."
---

## When to Use Bare Metal Provisioning

Use metalman when you have physical servers that need to be:

- **Netbooted** from bare metal (no pre-installed OS).
- **Reimaged** on demand without physical access.
- **Power-managed** remotely via Redfish BMC APIs.
- **Securely bootstrapped** using TPM 2.0 hardware attestation.

If your machines already have Linux installed and are reachable via SSH, use the
[SSH provisioning path]({{< relref "guides/ssh" >}}) instead.

## How PXE Boot Works

PXE (Preboot Execution Environment) is a firmware feature that lets a machine
boot from the network instead of a local disk. metalman acts as the PXE
infrastructure:

![PXE boot flow: Bare-Metal Machine boots via DHCP, TFTP, and HTTP from metalman, then joins the Kubernetes API with a bootstrap token](../../img/bare-metal-pxe-boot.svg)

The boot flow in detail:

1. **DHCP Discovery** -- The machine's PXE firmware broadcasts a DHCP request.
   metalman responds with an IP address and the location of the bootloader.

2. **TFTP Boot** -- The firmware downloads the bootloader via TFTP.

3. **HTTP Artifacts** -- The bootloader fetches the kernel, initramfs, and
   configuration files from metalman's HTTP server. These are sourced from
   the Machine's `spec.host.netboot.netbootImage`, or from Metalman's default
   netboot image when that field is omitted.

4. **Kernel Boot** -- The machine boots into the downloaded kernel and
   initramfs.

5. **Token Retrieval** -- The init process contacts metalman's attestation
   endpoint to retrieve a bootstrap token. Metalman encrypts it to the
   machine's TPM only after an administrator has trusted the TPM endorsement
   key.

6. **Cluster Join** -- kubelet uses the bootstrap token to join the Kubernetes
   cluster, just like an SSH-provisioned node.

7. **Node Ready** -- machina detects the new Node object and transitions the
   Machine to the **Ready** phase.

## Key Concepts

### DHCP Modes

metalman supports two DHCP modes depending on your network topology:

- **Interface mode** (`--dhcp-interface eth0`) -- metalman listens for
  broadcast DHCP on a specific NIC. Use this when metalman runs on the same
  L2 segment as the bare-metal machines.

- **Relay mode** (default, no `--dhcp-interface`) -- metalman listens for
  unicast DHCP forwarded by a DHCP relay agent. Use this when metalman and
  the machines are on different subnets.

### OCI Images

Metalman uses two OCI images during PXE provisioning:

- The machine image, referenced by `spec.host.netboot.image`, contains
  `/disk/disk.img.gz`.
- The netboot image, referenced by `spec.host.netboot.netbootImage` or by
  Metalman's default, contains the reusable PXE boot environment.

Netboot images are built `FROM scratch` and contain all files needed for PXE
booting a machine under `/disk/`. Files with a `.tmpl` suffix are Go templates
rendered per-machine at serve time; other files are served verbatim. A
`metadata.yaml` file provides image-level configuration such as
`dhcpBootImageName`.

| Aspect | Description |
|--------|-------------|
| **Binary artifacts** | Kernel, initramfs, bootloader - served verbatim from the OCI image |
| **Templates** | Files with `.tmpl` suffix - rendered from Go templates with per-machine context (e.g., kernel command line) |
| **Configuration** | `metadata.yaml` - image-level settings such as the DHCP boot filename |

Machine and netboot images are pulled and cached locally by the OCI reconciler.

### Machine CRD (PXE Fields)

For PXE-provisioned machines, the `Machine` resource includes the following
fields under `spec.host.netboot`. The top-level `spec.pxe` shape is a deprecated
fallback for existing Machines.

- **`image`** -- OCI machine image reference containing `/disk/disk.img.gz`
  (e.g. `"ghcr.io/azure/host-ubuntu2404:v1"`).
- **`architecture`** -- Optional target CPU architecture for PXE boot
  artifacts and machine images. Defaults to `amd64`; allowed values are `amd64`
  and `arm64`.
- **`netbootImage`** -- Optional OCI netboot image reference containing PXE
  boot artifacts. When omitted, Metalman uses its configured default `netboot`
  image.
- **`dhcpLeases`** -- NIC specifications: MAC address and IP assignment for
  each interface. During install, the default netboot template passes the
  matching lease MAC to the initrd so it can select the provisioning NIC
  without relying on names such as `eth0`.
- **`targetDisk`** -- Optional block device path for the disk that receives the
  machine image. Set this on hosts with multiple disks; when omitted, the
  installer selects a disk automatically.
- **`redfish`** -- Optional BMC connection details (endpoint, username,
  password secret) for remote power management. Its `certFingerprint` is the
  trusted BMC certificate fingerprint.
- **`tpm.ekPublicKey`** -- PEM-encoded TPM endorsement key trusted for node
  attestation.
- **`cloudInit`** -- Optional cloud-init customization. References a ConfigMap
  containing user-data that is merged with the vendor-data managed by
  Unbounded.

### Virtual Media

Set `spec.host.netboot.bootProtocol: VirtualMedia` to use an operation-owned
bootstrap ISO for `HostReplace` instead of PXE or UEFI HTTP boot.

Standard Redfish BMCs fetch the ISO over HTTP from Metalman's `--serve-url`.
The BMC must expose a CD/DVD virtual-media device on its ComputerSystem or
linked Manager, support `InsertMedia`, and allow one-time `UsbCd` or `Cd` boot.
Metalman prefers `UsbCd` when advertised, otherwise uses `Cd` if allowed or if
the BMC omits the allowed targets. Some BMCs require a license for virtual media.
Rack managers keep their TFTP staging and
remote-drive flow; `--media-tftp-server` is only needed for that flow and
defaults to the server IP.

Both the BMC and the host must reach `--serve-url`. The ISO URL contains an
unguessable operation capability, so keep it private on the management network.
HTTP ISO downloads support range requests and `HEAD`; new requests recheck
ownership at least every 10 seconds. Host configuration and callbacks still
require the host's frozen provisioning IP.

### Site Isolation

In environments with multiple metalman instances (e.g., different racks or
sites), the `--site` flag scopes each instance to machines labeled with
`unbounded-cloud.io/site=<name>`. This prevents one metalman from interfering
with another's machines.

### TPM 2.0 Attestation

metalman uses TPM 2.0 for secure bootstrap token delivery. It does not trust a
key on first use:

1. **EK observation** -- On first boot, the machine presents its TPM
   Endorsement Key. metalman records the PEM-encoded key in
   `status.tpm.observedEKPublicKey`, with `status.tpm.observedAt` and
   `status.tpm.observedFrom`, and rejects the attestation request with HTTP
   403 until an administrator trusts it.

2. **Explicit trust** -- Verify the observed EK out of band, then run
   `kubectl unbounded machine trust NAME`. The command copies the observed key
   to `spec.host.netboot.tpm.ekPublicKey`. Use `--ek-public-key-file` to supply
   a key directly, or `--redfish`/`--tpm` with `--replace` to replace an existing pin. The command does
   not reboot the machine; the next attestation uses the trusted key.

3. **MakeCredential / ActivateCredential** -- metalman encrypts the bootstrap
   token using the trusted TPM EK. Only the machine with the matching TPM can
   decrypt it via `ActivateCredential`.

4. **AES-256-GCM** -- The actual token payload is encrypted with AES-256-GCM,
   with the key wrapped by the TPM credential.

This ensures that bootstrap tokens cannot be intercepted by other machines on
the network.

### Redfish Certificate Trust

Metalman also requires an explicit trust anchor for each BMC:

- When `spec.host.netboot.redfish.certFingerprint` is empty, metalman observes
  the BMC certificate, records it in `status.redfish.observedCertFingerprint`,
  and sets `RedfishReachable=False` with reason `CertificateNotTrusted`.
- Verify the fingerprint out of band, then run
  `kubectl unbounded machine trust NAME` to pin it into
  `spec.host.netboot.redfish.certFingerprint`. The command waits for
  `RedfishReachable=True`. Use `--redfish --replace` after a legitimate BMC certificate
  rotation.

The deprecated `status.redfish.certFingerprint` and `status.tpm.ekPublicKey`
fields are migrated into spec automatically and cleared.

### MachineOperation-Based Operations

metalman supports day-2 host operations through `MachineOperation` resources:

- **HostHardReboot** -- Restarts the machine through Redfish.
- **HostReplace** -- Sets the PXE or HTTP boot override, force-restarts the
  machine, writes the selected image, and waits for first-boot cloud-init and
  the Kubernetes Node object.

Progress is recorded on the `MachineOperation` target state and conditions such
as `BootImageWritten` and `CloudInitDone`.

## Next Steps

- **[PXE Guide]({{< relref "guides/pxe" >}})** -- Step-by-step walkthrough
  for deploying metalman and booting your first bare-metal node.
- **[CRD Reference]({{< relref "reference/machina-crd" >}})** -- Full API
  specification for the Machine resource.
- **[Architecture Reference]({{< relref "reference/architecture" >}})** --
  How metalman fits into the broader system.
