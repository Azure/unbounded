# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

import unittest

import e2e


def ready_node():
    return {
        "metadata": {"name": "e2e-agent-e2e", "uid": "node-uid"},
        "status": {"conditions": [{"type": "Ready", "status": "True"}]},
    }


def ready_machine():
    return {
        "spec": {"kubernetes": {"nodeRef": {"name": "e2e-agent-e2e"}}},
        "status": {"phase": "Ready"},
    }


class SSHRegistrationAssertions(unittest.TestCase):
    def test_requires_ready_machine_node_and_persisted_reference(self):
        self.assertEqual(e2e.assert_ssh_registration(
            "e2e-agent-e2e", "ubuntu-host", ready_machine(), [ready_node()]), "node-uid")
        for field in ("machine-phase", "node-ready", "reference", "missing-node", "extra-host-node"):
            machine, nodes = ready_machine(), [ready_node()]
            if field == "machine-phase":
                machine["status"]["phase"] = "Joining"
            elif field == "node-ready":
                nodes[0]["status"]["conditions"][0]["status"] = "False"
            elif field == "reference":
                machine["spec"]["kubernetes"].pop("nodeRef")
            elif field == "missing-node":
                nodes = []
            else:
                nodes.append({"metadata": {"name": "ubuntu-host"}})
            with self.subTest(field=field), self.assertRaises(SystemExit):
                e2e.assert_ssh_registration("e2e-agent-e2e", "ubuntu-host", machine, nodes)


if __name__ == "__main__":
    unittest.main()
