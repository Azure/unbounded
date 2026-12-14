# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

from types import SimpleNamespace
import unittest
from unittest.mock import patch

import e2e


class VMNetworkTests(unittest.TestCase):
    def test_bridge_tap_is_owned_by_the_unprivileged_qemu_user(self):
        with patch.object(e2e.os, "getuid", return_value=1001), \
                patch.object(e2e, "run") as run, \
                patch.object(e2e, "run_quiet"), \
                patch.object(e2e, "_nm_unmanage"), \
                patch.object(e2e, "TAP_NAME", "tap-e2e"):
            e2e.create_vm_bridge()

        run.assert_any_call([
            "sudo", "ip", "tuntap", "add", "dev", "tap-e2e",
            "mode", "tap", "user", "1001",
        ])

    def test_each_launch_grants_the_qemu_user_access_to_its_tap(self):
        for tap, provisioning in (("tap-e2e", "cloud-init"), ("tap-e2e-1", "cloud-init"),
                                  ("tap-e2e-1", "ignition")):
            with self.subTest(tap=tap, provisioning=provisioning), \
                    patch.object(e2e.os, "getuid", return_value=1001), \
                    patch.object(e2e, "TAP_NAME", tap), \
                    patch.object(e2e, "_check_vm_prereqs"), \
                    patch.object(e2e, "_ensure_vm_ssh_key", return_value="ssh-test"), \
                    patch.object(e2e, "run") as run, \
                    patch.object(e2e, "run_quiet"), \
                    patch.object(e2e, "_nm_unmanage"), \
                    patch.object(e2e, "resolved_host_image", return_value=SimpleNamespace(provisioning=provisioning)), \
                    patch.object(e2e, "acquire_host_image"), \
                    patch.object(e2e, "_launch_vm"):
                e2e.launch_vm()

                run.assert_any_call([
                    "sudo", "ip", "tuntap", "add", "dev", tap,
                    "mode", "tap", "user", "1001",
                ])


if __name__ == "__main__":
    unittest.main()
