// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"cmp"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"maps"
	"strconv"
	"time"

	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/util/validation"
	"sigs.k8s.io/controller-runtime/pkg/client"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

const (
	CertifiedLabel              = "certification.unbounded-cloud.io/certified"
	NodeCertifiedLabel          = "certification.unbounded-cloud.io/node-certified"
	FabricCertifiedLabel        = "certification.unbounded-cloud.io/fabric-certified"
	CertificationTypeLabel      = "certification.unbounded-cloud.io/certification-type"
	StateLabel                  = "certification.unbounded-cloud.io/state"
	SuiteLabel                  = "certification.unbounded-cloud.io/suite"
	SuiteNameAnnotation         = "certification.unbounded-cloud.io/suite-name"
	SuiteGenerationAnnotation   = "certification.unbounded-cloud.io/suite-generation"
	LastRunAnnotation           = "certification.unbounded-cloud.io/last-run"
	LastRunAtAnnotation         = "certification.unbounded-cloud.io/last-run-at"
	LastSuccessfulRunAnnotation = "certification.unbounded-cloud.io/last-successful-run"
	LastSuccessfulAtAnnotation  = "certification.unbounded-cloud.io/last-successful-at"
	LastNodeRunAnnotation       = "certification.unbounded-cloud.io/last-node-run"
	LastNodeRunAtAnnotation     = "certification.unbounded-cloud.io/last-node-run-at"
	LastFabricRunAnnotation     = "certification.unbounded-cloud.io/last-fabric-run"
	LastFabricRunAtAnnotation   = "certification.unbounded-cloud.io/last-fabric-run-at"
	FabricGroupAnnotation       = "certification.unbounded-cloud.io/fabric-group"
	FabricCohortSizeAnnotation  = "certification.unbounded-cloud.io/fabric-cohort-size"

	StateWaitingForPeers = "waiting-for-peers"

	maxAnnotationLength = 1024
)

func nodeCertified(node *corev1.Node) bool { return node.Labels[CertifiedLabel] == "true" }
func nodeCertificationAttempted(node *corev1.Node) bool {
	return node.Labels[NodeCertifiedLabel] != "" || node.Labels[CertifiedLabel] != ""
}

func nodeTier1Certified(node *corev1.Node) bool {
	if v := node.Labels[NodeCertifiedLabel]; v != "" {
		return v == "true"
	}

	return node.Labels[CertifiedLabel] == "true"
}

func nodeFabricValidForGroup(node *corev1.Node, labelKey string) bool {
	if labelKey == "" {
		return false
	}

	group := node.Labels[labelKey]

	return group != "" && node.Labels[FabricCertifiedLabel] == "true" && node.Annotations[FabricGroupAnnotation] == group
}

func effectiveCertificationType(run *certv1.CertificationRun) certv1.CertificationType {
	if run.Spec.CertificationType != "" {
		return run.Spec.CertificationType
	}

	if run.Spec.Suite.Topology != nil || len(run.Spec.Participants) > 1 {
		return certv1.CertificationTypeMultiNode
	}

	return certv1.CertificationTypeSingleNode
}

// applyCertificationTruthTable derives CertifiedLabel and resting StateLabel from
// (hasFabric, node-certified, fabric-certified, fabric-group == currentGroup).
func applyCertificationTruthTable(n *corev1.Node, fabricLabelKey, failureState string) {
	lbls := ensureMap(&n.Labels)
	annots := ensureMap(&n.Annotations)

	currentGroup := ""
	if fabricLabelKey != "" {
		currentGroup = lbls[fabricLabelKey]
	}

	hasFabric := currentGroup != ""
	if hasFabric && annots[FabricGroupAnnotation] != "" && annots[FabricGroupAnnotation] != currentGroup {
		delete(lbls, FabricCertifiedLabel)
	}

	nodeCert := lbls[NodeCertifiedLabel]
	if nodeCert == "" && lbls[CertifiedLabel] != "" {
		nodeCert = lbls[CertifiedLabel]
	}

	switch nodeCert {
	case "false":
		lbls[CertifiedLabel] = "false"
		lbls[StateLabel] = cmp.Or(failureState, "failed")
	case "true":
		if !hasFabric {
			lbls[CertifiedLabel] = "true"
			lbls[StateLabel] = "passed"

			return
		}

		switch lbls[FabricCertifiedLabel] {
		case "true":
			if annots[FabricGroupAnnotation] == "" || annots[FabricGroupAnnotation] == currentGroup {
				lbls[CertifiedLabel] = "true"
				lbls[StateLabel] = "passed"
			} else {
				delete(lbls, FabricCertifiedLabel)
				delete(lbls, CertifiedLabel)
				lbls[StateLabel] = StateWaitingForPeers
			}
		case "false":
			lbls[CertifiedLabel] = "false"
			lbls[StateLabel] = cmp.Or(failureState, "failed")
		default:
			delete(lbls, CertifiedLabel)
			lbls[StateLabel] = StateWaitingForPeers
		}
	}
}

func projectTesting(ctx context.Context, reader client.Reader, kube client.Client, run *certv1.CertificationRun) error {
	return projectState(ctx, reader, kube, run, "testing")
}

func projectState(ctx context.Context, reader client.Reader, kube client.Client, run *certv1.CertificationRun, state string) error {
	return projectParticipants(ctx, reader, kube, run, func(_ certv1.Participant, n *corev1.Node) bool {
		n.Labels[StateLabel] = state
		return true
	})
}

func projectTerminal(ctx context.Context, reader client.Reader, kube client.Client, run *certv1.CertificationRun, fabricLabelKey string, completedAt time.Time) error {
	finishedAt, runName := completedAt.UTC().Format(time.RFC3339), boundedText(run.Name, maxAnnotationLength)
	passed := run.Status.Phase == certv1.RunPhaseSucceeded

	state := "error"
	if run.Status.Phase.Terminal() {
		state = dashboardStatus[run.Status.Phase]
	}

	isFabricRun := run.Spec.Suite.Topology != nil

	effectiveFabricKey := fabricLabelKey
	if run.Spec.Suite.Topology != nil && run.Spec.Suite.Topology.LabelKey != "" {
		effectiveFabricKey = run.Spec.Suite.Topology.LabelKey
	}

	cohortSize := strconv.Itoa(len(run.Spec.Participants))

	return projectParticipants(ctx, reader, kube, run, func(p certv1.Participant, n *corev1.Node) bool {
		if isFabricRun {
			groupVal := cmp.Or(run.Spec.TopologyGroup, n.Labels[effectiveFabricKey])
			if p.EffectiveRole() == certv1.ParticipantRoleAnchor {
				if !parseRFC3339(n.Annotations[LastFabricRunAtAnnotation]).After(completedAt) {
					n.Annotations[LastFabricRunAnnotation], n.Annotations[LastFabricRunAtAnnotation] = runName, finishedAt
				}

				if !parseRFC3339(n.Annotations[LastRunAtAnnotation]).After(completedAt) {
					n.Annotations[LastRunAnnotation], n.Annotations[LastRunAtAnnotation] = runName, finishedAt
				}

				if passed {
					if groupVal != "" {
						n.Annotations[FabricGroupAnnotation] = boundedText(groupVal, maxAnnotationLength)
					}

					n.Annotations[FabricCohortSizeAnnotation] = cohortSize

					n.Labels[FabricCertifiedLabel] = "true"
					if !parseRFC3339(n.Annotations[LastSuccessfulAtAnnotation]).After(completedAt) {
						n.Annotations[LastSuccessfulRunAnnotation], n.Annotations[LastSuccessfulAtAnnotation] = runName, finishedAt
					}
				}
				// Always restore resting Anchor state from truth table (never leave at "testing" or mark failed).
				applyCertificationTruthTable(n, effectiveFabricKey, "")

				return true
			}

			if parseRFC3339(n.Annotations[LastFabricRunAtAnnotation]).After(completedAt) {
				return false
			}

			n.Annotations[LastFabricRunAnnotation], n.Annotations[LastFabricRunAtAnnotation] = runName, finishedAt
			if !parseRFC3339(n.Annotations[LastRunAtAnnotation]).After(completedAt) {
				n.Annotations[LastRunAnnotation], n.Annotations[LastRunAtAnnotation] = runName, finishedAt
			}

			n.Labels[FabricCertifiedLabel] = strconv.FormatBool(passed)
			if passed {
				if groupVal != "" {
					n.Annotations[FabricGroupAnnotation] = boundedText(groupVal, maxAnnotationLength)
				}

				n.Annotations[FabricCohortSizeAnnotation] = cohortSize
				if !parseRFC3339(n.Annotations[LastSuccessfulAtAnnotation]).After(completedAt) {
					n.Annotations[LastSuccessfulRunAnnotation], n.Annotations[LastSuccessfulAtAnnotation] = runName, finishedAt
				}
			}

			if n.Labels[NodeCertifiedLabel] == "" && passed {
				n.Labels[NodeCertifiedLabel] = "true"
			}

			applyCertificationTruthTable(n, effectiveFabricKey, state)

			return true
		}

		// Single-node (Tier 1) or recurring single-node run.
		if parseRFC3339(n.Annotations[LastNodeRunAtAnnotation]).After(completedAt) || parseRFC3339(n.Annotations[LastRunAtAnnotation]).After(completedAt) {
			return false
		}

		n.Annotations[LastNodeRunAnnotation], n.Annotations[LastNodeRunAtAnnotation] = runName, finishedAt
		n.Annotations[LastRunAnnotation], n.Annotations[LastRunAtAnnotation] = runName, finishedAt

		n.Labels[NodeCertifiedLabel] = strconv.FormatBool(passed)
		if passed && !parseRFC3339(n.Annotations[LastSuccessfulAtAnnotation]).After(completedAt) {
			n.Annotations[LastSuccessfulRunAnnotation], n.Annotations[LastSuccessfulAtAnnotation] = runName, finishedAt
		}

		applyCertificationTruthTable(n, effectiveFabricKey, state)

		return true
	})
}

func projectParticipants(ctx context.Context, reader client.Reader, kube client.Client, run *certv1.CertificationRun, mutate func(certv1.Participant, *corev1.Node) bool) error {
	suiteLabel, suiteName, suiteGen := labelSafeValue(run.Spec.SuiteName), boundedText(run.Spec.SuiteName, maxAnnotationLength), strconv.FormatInt(run.Spec.SuiteGeneration, 10)

	certType := string(effectiveCertificationType(run))
	for _, p := range run.Spec.Participants {
		if err := patchNode(ctx, reader, kube, p.NodeName, func(before, n *corev1.Node) bool {
			if (p.NodeUID != "" && n.UID != p.NodeUID) || n.Annotations[ReservationLabel] != run.Name {
				return false
			}

			lbls := ensureMap(&n.Labels)
			lbls[SuiteLabel] = suiteLabel
			lbls[CertificationTypeLabel] = certType
			annots := ensureMap(&n.Annotations)
			annots[SuiteNameAnnotation], annots[SuiteGenerationAnnotation] = suiteName, suiteGen

			return mutate(p, n) && (!maps.Equal(before.Labels, n.Labels) || !maps.Equal(before.Annotations, n.Annotations))
		}); err != nil {
			return fmt.Errorf("project node %s status: %w", p.NodeName, err)
		}
	}

	return nil
}

func labelSafeValue(value string) string {
	if len(validation.IsValidLabelValue(value)) == 0 {
		return value
	}

	sum := sha256.Sum256([]byte(value))

	return "sha256-" + hex.EncodeToString(sum[:8])
}
