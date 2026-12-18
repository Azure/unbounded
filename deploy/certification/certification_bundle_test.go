// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package certification

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestProviderCertificationScriptsSyntax(t *testing.T) {
	t.Parallel()

	repoRoot, err := filepath.Abs("../..")
	if err != nil {
		t.Fatal(err)
	}

	scripts, err := filepath.Glob(filepath.Join(repoRoot, "deploy/certification/suites/scripts/*.sh"))
	if err != nil || len(scripts) == 0 {
		t.Fatalf("glob suite scripts: len=%d err=%v", len(scripts), err)
	}

	for _, script := range scripts {
		out, err := exec.Command("bash", "-n", script).CombinedOutput()
		if err != nil {
			t.Fatalf("syntax check failed for %s: %v\n%s", script, err, out)
		}
	}
}

func TestMeasurementExampleWritesSignalResultsFiles(t *testing.T) {
	t.Parallel()

	repoRoot, err := filepath.Abs("../..")
	if err != nil {
		t.Fatal(err)
	}

	resultsDir := t.TempDir()
	cmd := exec.Command("python3", filepath.Join(repoRoot, "deploy", "certification", "examples", "measurement-example.py"))

	cmd.Env = append(os.Environ(),
		"CERTIFICATION_RESULTS_DIR="+resultsDir,
		"SAMPLE_COUNT=7",
	)

	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("measurement-example.py failed: %v\n%s", err, out)
	}

	verdict, err := os.ReadFile(filepath.Join(resultsDir, "verdict"))
	if err != nil || strings.TrimSpace(string(verdict)) != "Pass" {
		t.Fatalf("verdict = %q (err=%v), want Pass", verdict, err)
	}

	reason, err := os.ReadFile(filepath.Join(resultsDir, "reason"))
	if err != nil || strings.TrimSpace(string(reason)) == "" {
		t.Fatalf("reason = %q (err=%v), want non-empty", reason, err)
	}

	rawMeas, err := os.ReadFile(filepath.Join(resultsDir, "measurements.json"))
	if err != nil {
		t.Fatalf("read measurements.json: %v", err)
	}

	var meas map[string]any
	if err := json.Unmarshal(rawMeas, &meas); err != nil {
		t.Fatalf("parse measurements.json: %v", err)
	}

	if meas["samples"] != float64(7) {
		t.Fatalf("samples = %v, want 7", meas["samples"])
	}
}

func TestNCCLCollectiveDetectsWrongAndScientificNotation(t *testing.T) {
	t.Parallel()

	repoRoot, err := filepath.Abs("../..")
	if err != nil {
		t.Fatal(err)
	}

	fakeBin := t.TempDir()
	// Stub nvidia-smi reporting 2 GPUs.
	nvidiaStub := filepath.Join(fakeBin, "nvidia-smi")
	if err := os.WriteFile(nvidiaStub, []byte("#!/bin/sh\nprintf '0\\n1\\n'\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	runCase := func(t *testing.T, ncclOutput string) (string, string, map[string]any, error) {
		t.Helper()
		perfBin := filepath.Join(t.TempDir(), "all_reduce_perf")

		script := "#!/bin/sh\ncat <<'EOF'\n" + ncclOutput + "\nEOF\n"
		if err := os.WriteFile(perfBin, []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}

		resultsDir := t.TempDir()
		cmd := exec.Command("bash", filepath.Join(repoRoot, "deploy/certification/suites/scripts/nccl-collective.sh"))

		cmd.Env = append(os.Environ(),
			"PATH="+fakeBin+":"+os.Getenv("PATH"),
			"CERTIFICATION_RESULTS_DIR="+resultsDir,
			"EXPECTED_GPU_COUNT=2",
			"NCCL_PERF_BIN="+perfBin,
		)
		_, runErr := cmd.CombinedOutput()
		v, _ := os.ReadFile(filepath.Join(resultsDir, "verdict"))
		r, _ := os.ReadFile(filepath.Join(resultsDir, "reason"))
		mRaw, _ := os.ReadFile(filepath.Join(resultsDir, "measurements.json"))

		var m map[string]any

		_ = json.Unmarshal(mRaw, &m)

		return strings.TrimSpace(string(v)), strings.TrimSpace(string(r)), m, runErr
	}

	// Scientific notation with zero wrong passes; large-regime min ignores 8-byte latency row.
	v, _, m, err := runCase(t, "          8        2  float  sum  -1  10.0  0.00  0.00  0  10.0  0.00  0.00  0\n   16777216  4194304  float  sum  -1  1.2e+02  1.4e+02  2.5e+02  0  1.1e+02  1.5e+02  2.6e+02  0")
	if err != nil || v != "Pass" || m["peakBusBandwidthGBps"] != float64(260) || m["minimumBusBandwidthGBps"] != float64(250) {
		t.Fatalf("sci notation pass case: err=%v verdict=%q meas=%v", err, v, m)
	}

	// Non-zero #wrong must fail with NCCLDataCorruptionDetected!
	v, r, m, err := runCase(t, "   16777216  4194304  float  sum  -1  120.0  140.0  250.0  3  110.0  150.0  260.0  0")
	if err == nil || v != "Fail" || r != "NCCLDataCorruptionDetected" || m["wrongCount"] != float64(3) {
		t.Fatalf("data corruption case: err=%v verdict=%q reason=%q meas=%v", err, v, r, m)
	}

	// Multi-node mode must invoke torchrun with --nnodes, --node-rank, --rdzv-endpoint and NOT set NCCL_IB_DISABLE=1.
	t.Run("multi-node uses torchrun c10d rendezvous and preserves IB", func(t *testing.T) {
		argsFile := filepath.Join(t.TempDir(), "torchrun.args")
		ibFile := filepath.Join(t.TempDir(), "ib.env")
		torchStub := filepath.Join(fakeBin, "torchrun")

		stub := "#!/bin/sh\nprintf '%s\\n' \"$@\" > " + argsFile + "\nprintf '%s' \"${NCCL_IB_DISABLE:-unset}\" > " + ibFile + "\ncat > \"$SIGNAL_RESULT_PATH\" <<'EOF'\n{\"rows\": [[16777216, 310.5]], \"wrongCount\": 0, \"worldSize\": 4}\nEOF\n"
		if err := os.WriteFile(torchStub, []byte(stub), 0o755); err != nil {
			t.Fatal(err)
		}

		resultsDir := t.TempDir()
		cmd := exec.Command("bash", filepath.Join(repoRoot, "deploy/certification/suites/scripts/nccl-collective.sh"))

		cmd.Env = append(os.Environ(),
			"PATH="+fakeBin+":"+os.Getenv("PATH"),
			"CERTIFICATION_RESULTS_DIR="+resultsDir,
			"EXPECTED_GPU_COUNT=2",
			"CERTIFICATION_PARTICIPANT_COUNT=2",
			"CERTIFICATION_PARTICIPANT_INDEX=1",
			"CERTIFICATION_RUN_NAME=run-mn",
			"CERTIFICATION_STAGE_NAME=nccl-all-reduce",
			"MASTER_ADDR=p0.run-mn-rdzv.certification.svc.cluster.local",
			"MASTER_PORT=29500",
		)

		out, runErr := cmd.CombinedOutput()
		if runErr != nil {
			t.Fatalf("multi-node nccl failed: %v\n%s", runErr, out)
		}

		gotArgs, _ := os.ReadFile(argsFile)
		gotIB, _ := os.ReadFile(ibFile)

		if !strings.Contains(string(gotArgs), "--nnodes=2") || !strings.Contains(string(gotArgs), "--node-rank=1") || !strings.Contains(string(gotArgs), "--rdzv-endpoint=p0.run-mn-rdzv.certification.svc.cluster.local:29500") {
			t.Fatalf("unexpected torchrun args:\n%s", gotArgs)
		}

		if string(gotIB) != "unset" {
			t.Fatalf("expected NCCL_IB_DISABLE unset in multi-node mode, got %q", gotIB)
		}
	})
}

func TestFabricLinkCheckScript(t *testing.T) {
	t.Parallel()

	repoRoot, err := filepath.Abs("../..")
	if err != nil {
		t.Fatal(err)
	}

	scriptPath := filepath.Join(repoRoot, "deploy/certification/suites/scripts/fabric-link-check.sh")

	makeSysfs := func(t *testing.T, state, symErr string) string {
		t.Helper()
		root := t.TempDir()

		counters := filepath.Join(root, "mlx5_0", "ports", "1", "counters")
		if err := os.MkdirAll(counters, 0o755); err != nil {
			t.Fatal(err)
		}

		_ = os.WriteFile(filepath.Join(root, "mlx5_0", "ports", "1", "state"), []byte(state+"\n"), 0o644)
		_ = os.WriteFile(filepath.Join(counters, "symbol_error"), []byte(symErr+"\n"), 0o644)

		return root
	}

	// Healthy active link with 0 errors passes.
	resOK := t.TempDir()
	cmdOK := exec.Command("bash", scriptPath)

	cmdOK.Env = append(os.Environ(), "CERTIFICATION_RESULTS_DIR="+resOK, "CERTIFICATION_IB_SYSFS="+makeSysfs(t, "4: ACTIVE", "0"), "EXPECTED_MIN_ACTIVE_LINKS=1")
	if out, err := cmdOK.CombinedOutput(); err != nil {
		t.Fatalf("expected healthy fabric link pass: %v\n%s", err, out)
	}

	vOK, _ := os.ReadFile(filepath.Join(resOK, "verdict"))
	if strings.TrimSpace(string(vOK)) != "Pass" {
		t.Fatalf("verdict = %q, want Pass", vOK)
	}

	// Non-zero symbol_error fails with FabricLinkErrorsDetected.
	resErr := t.TempDir()
	cmdErr := exec.Command("bash", scriptPath)

	cmdErr.Env = append(os.Environ(), "CERTIFICATION_RESULTS_DIR="+resErr, "CERTIFICATION_IB_SYSFS="+makeSysfs(t, "4: ACTIVE", "7"))
	if _, err := cmdErr.CombinedOutput(); err == nil {
		t.Fatal("expected failure on non-zero symbol_error")
	}

	vErr, _ := os.ReadFile(filepath.Join(resErr, "verdict"))

	rErr, _ := os.ReadFile(filepath.Join(resErr, "reason"))
	if strings.TrimSpace(string(vErr)) != "Fail" || strings.TrimSpace(string(rErr)) != "FabricLinkErrorsDetected" {
		t.Fatalf("got %q/%q, want Fail/FabricLinkErrorsDetected", vErr, rErr)
	}
}

func TestNemotronSanitizesNaNLossAndRejectsNVMLText(t *testing.T) {
	t.Parallel()

	repoRoot, err := filepath.Abs("../..")
	if err != nil {
		t.Fatal(err)
	}

	scriptPath := filepath.Join(repoRoot, "deploy/certification/suites/scripts/nemotron5-8b.sh")

	t.Run("NaN loss writes NonFiniteGradients verdict and valid JSON", func(t *testing.T) {
		fakeBin := t.TempDir()
		if err := os.WriteFile(filepath.Join(fakeBin, "nvidia-smi"), []byte("#!/bin/sh\nprintf '0\\n'\n"), 0o755); err != nil {
			t.Fatal(err)
		}
		// Stub torchrun writing NaN/Inf in result.json to exercise outer sanitization and allow_nan=False finish().
		torchrunStub := `#!/bin/sh
cat > "$NEMOTRON_RESULT_PATH" <<'EOF'
{"finalLoss": NaN, "initialLoss": Infinity, "nonFiniteGradientCount": 2, "steps": 4, "tokensPerSecond": 1234.5, "worldSize": 1}
EOF
`
		if err := os.WriteFile(filepath.Join(fakeBin, "torchrun"), []byte(torchrunStub), 0o755); err != nil {
			t.Fatal(err)
		}

		resultsDir := t.TempDir()
		cmd := exec.Command("bash", scriptPath)

		cmd.Env = append(os.Environ(),
			"PATH="+fakeBin+":"+os.Getenv("PATH"),
			"CERTIFICATION_RESULTS_DIR="+resultsDir,
			"EXPECTED_GPU_COUNT=1",
		)

		out, runErr := cmd.CombinedOutput()
		if runErr == nil {
			t.Fatalf("expected non-zero exit on NonFiniteGradients, output:\n%s", out)
		}

		v, err := os.ReadFile(filepath.Join(resultsDir, "verdict"))
		if err != nil || strings.TrimSpace(string(v)) != "Fail" {
			t.Fatalf("verdict = %q (err=%v), want Fail\noutput:\n%s", v, err, out)
		}

		r, err := os.ReadFile(filepath.Join(resultsDir, "reason"))
		if err != nil || strings.TrimSpace(string(r)) != "NonFiniteGradients" {
			t.Fatalf("reason = %q (err=%v), want NonFiniteGradients", r, err)
		}

		mRaw, err := os.ReadFile(filepath.Join(resultsDir, "measurements.json"))
		if err != nil {
			t.Fatalf("read measurements.json: %v", err)
		}

		var meas map[string]any
		if err := json.Unmarshal(mRaw, &meas); err != nil {
			t.Fatalf("invalid measurements.json %q: %v", mRaw, err)
		}

		if meas["initialLoss"] != float64(0) || meas["finalLoss"] != float64(0) || meas["nonFiniteGradientCount"] != float64(2) {
			t.Fatalf("unexpected sanitized measurements: %v", meas)
		}
	})

	t.Run("nvidia-smi NVML error text on stdout is not counted as GPUs", func(t *testing.T) {
		fakeBin := t.TempDir()
		if err := os.WriteFile(filepath.Join(fakeBin, "nvidia-smi"), []byte("#!/bin/sh\nprintf 'Failed to initialize NVML: Driver/library version mismatch\\n'\nexit 1\n"), 0o755); err != nil {
			t.Fatal(err)
		}

		if err := os.WriteFile(filepath.Join(fakeBin, "torchrun"), []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
			t.Fatal(err)
		}

		resultsDir := t.TempDir()
		cmd := exec.Command("bash", scriptPath)

		cmd.Env = append(os.Environ(),
			"PATH="+fakeBin+":"+os.Getenv("PATH"),
			"CERTIFICATION_RESULTS_DIR="+resultsDir,
		)
		_, _ = cmd.CombinedOutput()
		v, _ := os.ReadFile(filepath.Join(resultsDir, "verdict"))

		r, _ := os.ReadFile(filepath.Join(resultsDir, "reason"))
		if strings.TrimSpace(string(v)) != "Inconclusive" || strings.TrimSpace(string(r)) != "NVIDIAInventoryUnavailable" {
			t.Fatalf("expected Inconclusive/NVIDIAInventoryUnavailable on NVML error, got %q/%q", v, r)
		}
	})
}
