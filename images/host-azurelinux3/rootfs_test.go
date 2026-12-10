// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package hostazurelinux3_test

import (
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

func TestRootfsInstallsMatchingKernel(t *testing.T) {
	script := readFile(t, "assets/rootfs.sh")

	for _, test := range []struct {
		name, kernel, nvidia, wantKernel string
		failCUDA                         bool
	}{
		{name: "default kernel", wantKernel: "6.6.0-test"},
		{name: "HWE kernel", kernel: "kernel-hwe", wantKernel: "6.18.0-2-test"},
		{name: "NVIDIA driver lags latest kernel", kernel: "kernel-hwe", nvidia: "1", wantKernel: "6.18.0-1-test"},
		{name: "NVIDIA installation fails", kernel: "kernel-hwe", nvidia: "1", failCUDA: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			dir := t.TempDir()
			bin := filepath.Join(dir, "bin")
			modules := filepath.Join(dir, "modules")

			mustMkdir(t, bin)
			mustMkdir(t, modules)

			// Model a driver repository that has not caught up with kernel-hwe.
			writeFile(t, filepath.Join(bin, "tdnf"), `#!/bin/sh
set -eu
for package do
  version=
  case "$package" in
    kernel) version=6.6.0-test ;;
    kernel-hwe) version=6.18.0-2-test ;;
    cuda-open-hwe)
      if [ "$FAIL_CUDA" = true ]; then
        echo "cannot install cuda-open-hwe" >&2
        exit 1
      fi
      version=6.18.0-1-test
      ;;
  esac
  if [ -n "$version" ]; then
    mkdir -p "$CAPTURE/modules/$version"
  fi
done
`, 0o755)
			writeFile(t, filepath.Join(bin, "sleep"), "#!/bin/sh\nexit 0\n", 0o755)

			installScript := strings.ReplaceAll(script, "/etc/yum.repos.d/azurelinux-nvidia.repo", filepath.Join(dir, "nvidia.repo"))
			command := exec.Command("/bin/sh", "-c", installScript, "rootfs.sh", "install")
			command.Env = []string{
				"PATH=" + bin + ":/usr/bin:/bin", "CAPTURE=" + dir,
				"KERNEL_PACKAGE=" + test.kernel, "NVIDIA=" + test.nvidia,
				"FAIL_CUDA=" + strconv.FormatBool(test.failCUDA),
			}

			output, err := command.CombinedOutput()
			if test.failCUDA {
				if err == nil {
					t.Fatalf("rootfs.sh succeeded after driver installation failed:\n%s", output)
				}

				assertContains(t, string(output), "cannot install cuda-open-hwe")

				return
			}

			if err != nil {
				t.Fatalf("rootfs.sh: %v\n%s", err, output)
			}

			entries, err := os.ReadDir(modules)
			if err != nil {
				t.Fatal(err)
			}

			if len(entries) != 1 || entries[0].Name() != test.wantKernel {
				t.Fatalf("installed kernels = %v, want only %s", entries, test.wantKernel)
			}
		})
	}
}
