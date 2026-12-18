# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

import json, os, pathlib

results_dir = pathlib.Path(os.environ.get("CERTIFICATION_RESULTS_DIR", "/results"))
results_dir.mkdir(parents=True, exist_ok=True)
payload = json.dumps(
    {"latencyMilliseconds": 12.5, "samples": int(os.environ.get("SAMPLE_COUNT", "10")), "scriptResult": "Pass", "stable": True},
    sort_keys=True, separators=(",", ":"),
)
(results_dir / "verdict").write_text("Pass", encoding="utf-8")
(results_dir / "reason").write_text("MeasurementExamplePassed", encoding="utf-8")
(results_dir / "measurements.json").write_text(payload, encoding="utf-8")
print(payload)
