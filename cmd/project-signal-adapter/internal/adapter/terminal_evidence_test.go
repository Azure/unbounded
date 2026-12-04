// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package adapter

import (
	"strings"
	"testing"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func TestTerminalEvidenceIsBoundedHashedAndSanitized(t *testing.T) {
	t.Parallel()

	content := strings.Join([]string{
		"hostname=worker-17",
		"ip=10.12.13.14",
		"interface=ib0",
		"guid=0x248a070300abcdef",
		"gpu=GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
		"temperature=72",
		"token=top-secret",
		strings.Repeat("x", 1200),
	}, "\n")
	exitCode := int32(7)
	envelope := signalv1.InvocationResultEnvelope{
		Artifacts: []signalv1.ResultArtifactReference{{
			Name:   "protected-log",
			URI:    "urn:protected:log",
			Digest: "sha256:" + strings.Repeat("a", 64),
		}},
		Participants: []signalv1.InvocationParticipantResult{{
			Index:          0,
			VisibleDevices: []string{"gpu-index-0"},
			CoveredDevices: []string{"gpu-index-0"},
		}},
	}

	evidence := terminalEvidenceFromOutput(
		"invocation-1",
		[]string{"runner", "--token=top-secret", "--password", "separate-secret"},
		&exitCode,
		content,
		&envelope,
	)

	if evidence.ByteCount != int64(len(content)) ||
		evidence.LineCount != 8 ||
		evidence.ExitCode == nil ||
		*evidence.ExitCode != exitCode ||
		!signalv1.IsSHA256Digest(evidence.RawDigest) ||
		!evidence.Truncated {
		t.Fatalf("terminal evidence metadata = %#v", evidence)
	}

	shared := strings.Join([]string{
		strings.Join(evidence.Command, " "),
		evidence.RedactedHead,
		evidence.RedactedTail,
	}, "\n")
	for _, secret := range []string{
		"worker-17",
		"10.12.13.14",
		"ib0",
		"248a070300abcdef",
		"GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
		"top-secret",
		"separate-secret",
	} {
		if strings.Contains(shared, secret) {
			t.Fatalf("shared evidence exposed %q:\n%s", secret, shared)
		}
	}

	if len(evidence.RedactedHead) > signalv1.MaxTerminalEvidenceTextBytes ||
		len(evidence.RedactedTail) > signalv1.MaxTerminalEvidenceTextBytes {
		t.Fatalf("terminal evidence head/tail are unbounded: %#v", evidence)
	}

	if len(evidence.ParsedRows) == 0 ||
		evidence.ParsedRows[0].Key != "hostname" ||
		evidence.ParsedRows[0].Value != "[REDACTED HOST]" {
		t.Fatalf("parsed rows = %#v", evidence.ParsedRows)
	}

	if len(evidence.DeviceCoverage) != 1 ||
		evidence.DeviceCoverage[0].VisibleDevices[0] != "gpu-index-0" ||
		len(evidence.ProtectedArtifacts) != 1 {
		t.Fatalf("coverage or protected artifacts = %#v", evidence)
	}
}
