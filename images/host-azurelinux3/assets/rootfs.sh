#!/bin/sh
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

# Builds the Azure Linux 3.0 root file system for a Metalman machine image.
# It runs inside an Azure Linux container for the target architecture and
# writes /rootfs.tar for the disk assembly stage.
#
# Usage: rootfs.sh install|finish
# The install step installs packages. The finish step configures the system
# and writes the archive. Separate steps let the build cache the slow step.
#
# Environment:
#   KERNEL_PACKAGE  non-NVIDIA kernel package to install (default: kernel)
#   NVIDIA          set to 1 to install the NVIDIA open GPU driver and its
#                   matching HWE kernel
#   MSHV            set to 1 to install the Microsoft Hypervisor and its
#                   loaders so Linux boots as the root partition (amd64 only)
set -eu

KERNEL_PACKAGE="${KERNEL_PACKAGE:-kernel}"
NVIDIA="${NVIDIA:-0}"
MSHV="${MSHV:-0}"

retry() {
  n=1
  until "$@"; do
    if [ "$n" -ge 5 ]; then
      return 1
    fi
    echo "command failed (attempt $n/5), retrying in 30s: $*" >&2
    n=$((n + 1))
    sleep 30
  done
}

install_packages() {
if [ "$NVIDIA" = 1 ]; then
  cat > /etc/yum.repos.d/azurelinux-nvidia.repo <<'EOF'
[azurelinux-official-nvidia]
name=Azure Linux Official NVIDIA $releasever $basearch
baseurl=https://packages.microsoft.com/azurelinux/$releasever/prod/nvidia/$basearch
gpgkey=file:///etc/pki/rpm-gpg/MICROSOFT-RPM-GPG-KEY
gpgcheck=1
repo_gpgcheck=1
enabled=1
skip_if_unavailable=False
sslverify=1
EOF
fi

# Let the NVIDIA package select its matching kernel. Installing the newest
# kernel separately can leave two versions when the driver repository lags.
if [ "$NVIDIA" = 1 ]; then
  retry tdnf install -y cuda-open-hwe
else
  retry tdnf install -y "$KERNEL_PACKAGE"
fi

# shim 16 conflicts with mshv-bootloader-lx, so the hypervisor variant keeps
# the newest shim 15 release.
SHIM_PACKAGE=shim
if [ "$MSHV" = 1 ]; then
  SHIM_PACKAGE="shim < 16"
  # The hypervisor (hvix64.exe, hvax64.exe), its Linux loader
  # (lxhvloader.dll), and the UEFI application that starts them
  # (HvLoader.efi) all install under /boot/efi.
  retry tdnf install -y mshv mshv-bootloader-lx edk2-hvloader
fi

retry tdnf install -y \
  "$SHIM_PACKAGE" grub2-efi-binary dracut \
  systemd systemd-udev systemd-networkd systemd-resolved systemd-container dbus \
  cloud-init cloud-utils-growpart gptfdisk e2fsprogs \
  openssh-server sudo shadow-utils \
  ca-certificates curl tar gzip \
  iproute iputils nftables util-linux kmod procps-ng \
  efibootmgr chrony less

tdnf clean all
}

finish() {
KVER=$(ls /usr/lib/modules)
case "$KVER" in
  *" "*|"") echo "expected one kernel, found: $KVER" >&2; exit 1 ;;
esac

# Build a generic initramfs. The image must boot on any machine, so do not
# limit it to the build host's hardware. The GPU driver loads after boot.
dracut --force --no-hostonly --no-hostonly-cmdline \
  --omit-drivers "nvidia nvidia_modeset nvidia_uvm nvidia_drm nvidia_peermem" \
  --kver "$KVER" "/boot/initramfs-$KVER.img"
chmod 0644 "/boot/vmlinuz-$KVER" "/boot/initramfs-$KVER.img"

if [ "$MSHV" = 1 ]; then
  for file in HvLoader.efi lxhvloader.dll Windows/System32/hvix64.exe \
    Windows/System32/hvax64.exe; do
    if [ ! -f "/boot/efi/$file" ]; then
      echo "missing hypervisor component: /boot/efi/$file" >&2
      exit 1
    fi
  done
fi

if [ "$NVIDIA" = 1 ]; then
  cat > /etc/modules-load.d/nvidia.conf <<'EOF'
nvidia
nvidia_modeset
nvidia_uvm
nvidia_drm
EOF
  # The unbounded agent checks for this unit. It creates the device nodes
  # and keeps the driver loaded between GPU jobs. It is skipped on machines
  # without a GPU bound to the driver.
  cat > /etc/systemd/system/nvidia-persistence-mode.service <<'EOF'
[Unit]
Description=Enable NVIDIA persistence mode
After=systemd-modules-load.service
ConditionPathExistsGlob=/sys/bus/pci/drivers/nvidia/0*

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStartPre=/usr/bin/nvidia-modprobe -u -c=0
ExecStart=/usr/bin/nvidia-smi -pm 1

[Install]
WantedBy=multi-user.target
EOF
  systemctl enable nvidia-persistence-mode.service
fi

# Use DHCP on wired interfaces by default. The Metalman installer replaces
# this file with a static configuration for the machine's lease.
cat > /etc/systemd/network/90-unbounded-dhcp.network <<'EOF'
[Match]
Name=en* eth*

[Network]
DHCP=yes
EOF

# Wait for any one link, not every link. Machines often have unused ports.
mkdir -p /etc/systemd/system/systemd-networkd-wait-online.service.d
cat > /etc/systemd/system/systemd-networkd-wait-online.service.d/any.conf <<'EOF'
[Service]
ExecStart=
ExecStart=/usr/lib/systemd/systemd-networkd-wait-online --any --timeout=120
EOF

systemctl enable systemd-networkd.service systemd-resolved.service \
  sshd.service chronyd.service
systemctl disable systemd-homed.service || true
for unit in cloud-init-local.service cloud-init.service cloud-init-network.service \
  cloud-config.service cloud-final.service; do
  if [ -f "/usr/lib/systemd/system/$unit" ]; then
    systemctl enable "$unit"
  fi
done

# Azure Linux firewall services default to DROP policies. Kubernetes and the
# unbounded agent own the node's firewall rules.
systemctl mask iptables.service ip6tables.service nftables.service

# Each machine generates its own machine ID and SSH host keys on first boot.
: > /etc/machine-id
rm -f /etc/ssh/ssh_host_*

tar --create --file=/rootfs.tar --numeric-owner --xattrs \
  --one-file-system \
  --exclude=./rootfs.tar --exclude=./proc --exclude=./sys --exclude=./dev \
  --exclude=./run --exclude=./tmp --exclude=./var/cache/tdnf \
  --exclude=./etc/resolv.conf --exclude=./etc/hostname --exclude=./etc/hosts \
  --exclude=./.dockerenv --exclude=./usr/local/bin/build-rootfs \
  -C / .
echo "$KVER" > /rootfs.kver
}

case "${1:-}" in
  install) install_packages ;;
  finish) finish ;;
  *) echo "usage: $0 install|finish" >&2; exit 2 ;;
esac
