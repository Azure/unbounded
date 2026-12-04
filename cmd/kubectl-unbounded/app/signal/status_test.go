// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package signal

import (
	"bytes"
	"strings"
	"testing"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/client-go/dynamic/fake"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func TestRunStatusPrintsPersistedLifecycleWithoutInference(t *testing.T) {
	t.Parallel()

	scheme := runtime.NewScheme()
	if err := signalv1.AddToScheme(scheme); err != nil {
		t.Fatal(err)
	}

	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "smoke-run",
			Namespace: "project-signal",
		},
		Spec: signalv1.CertificationRunSpec{
			Intent: &signalv1.RunIntent{
				Purpose:               signalv1.RunPurposeSmoke,
				ExecutionPath:         signalv1.RunExecutionPathExact,
				QualificationEligible: false,
			},
		},
		Status: signalv1.CertificationRunStatus{
			Phase: signalv1.RunPhaseFailed,
			Lifecycle: signalv1.RunLifecycleStatus{
				Verdict:           signalv1.AcceptanceVerdictFailed,
				Stage:             signalv1.AcceptanceLifecycleStageReleased,
				Blocker:           signalv1.AcceptanceBlockerNone,
				ClosedReason:      signalv1.AcceptanceClosedReasonRequiredStageFailed,
				CurrentStage:      "gpu-smoke",
				CurrentStageIndex: 2,
				CurrentStageTotal: 3,
			},
			Evidence: signalv1.EvidenceStatus{
				Digest: "sha256:" + strings.Repeat("a", 64),
			},
		},
	}

	client := fake.NewSimpleDynamicClient(scheme, run)

	var output bytes.Buffer
	if err := runStatus(t.Context(), client, run.Namespace, &output); err != nil {
		t.Fatalf("runStatus() error = %v", err)
	}

	text := output.String()
	for _, expected := range []string{
		"smoke-run",
		"Smoke",
		"Failed",
		"Released",
		"gpu-smoke (2/3)",
		"RequiredStageFailed",
		run.Status.Evidence.Digest,
	} {
		if !strings.Contains(text, expected) {
			t.Fatalf("status output does not contain %q:\n%s", expected, text)
		}
	}
}
