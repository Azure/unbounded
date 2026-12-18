// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"cmp"
	"context"
	"fmt"
	"io"
	"slices"
	"strings"
	"text/tabwriter"
	"time"

	"github.com/spf13/cobra"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/util/duration"
	"k8s.io/cli-runtime/pkg/genericclioptions"
	"k8s.io/client-go/dynamic"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

var certificationRunResource = certv1.GroupVersion.WithResource("certificationruns")

func newStatusCommand(configFlags *genericclioptions.ConfigFlags) *cobra.Command {
	return &cobra.Command{Use: "status", Short: "Show active and recent CertificationRuns", Args: cobra.NoArgs, RunE: func(cmd *cobra.Command, _ []string) error {
		client, err := dynamicClientFor(configFlags)
		if err != nil {
			return err
		}

		return runStatus(cmd.Context(), client, resolveStatusNamespace(configFlags), cmd.OutOrStdout())
	}}
}

func resolveStatusNamespace(configFlags *genericclioptions.ConfigFlags) string {
	if configFlags != nil {
		if configFlags.Namespace != nil {
			if ns := strings.TrimSpace(*configFlags.Namespace); ns != "" {
				return ns
			}
		}

		if ns, _, err := configFlags.ToRawKubeConfigLoader().Namespace(); err == nil && ns != "" && ns != "default" {
			return ns
		}
	}

	return "certification"
}

func runStatus(ctx context.Context, client dynamic.Interface, namespace string, out io.Writer) error {
	list, err := client.Resource(certificationRunResource).Namespace(namespace).List(ctx, metav1.ListOptions{})
	if err != nil {
		return fmt.Errorf("list CertificationRuns in %s: %w", namespace, err)
	}

	runs := make([]certv1.CertificationRun, len(list.Items))
	for i := range list.Items {
		if err := runtime.DefaultUnstructuredConverter.FromUnstructured(list.Items[i].Object, &runs[i]); err != nil {
			return err
		}
	}

	slices.SortFunc(runs, func(a, b certv1.CertificationRun) int {
		return cmp.Or(b.CreationTimestamp.Compare(a.CreationTimestamp.Time), cmp.Compare(a.Name, b.Name))
	})

	tw := tabwriter.NewWriter(out, 0, 2, 2, ' ', 0)
	if _, err := fmt.Fprintln(tw, "RUN\tSUITE\tTYPE\tGROUP\tNODE\tPHASE\tSTAGES\tAGE"); err != nil {
		return err
	}

	for i := range runs {
		r := &runs[i]

		node, age, passed := "-", "-", 0
		if p := r.Spec.Participants; len(p) > 0 {
			node = p[0].NodeName
			if len(p) > 1 {
				node += fmt.Sprintf("+%d", len(p)-1)
			}
		}

		certType := string(r.Spec.CertificationType)
		if certType == "" {
			if r.Spec.Suite.Topology != nil || len(r.Spec.Participants) > 1 {
				certType = string(certv1.CertificationTypeMultiNode)
			} else {
				certType = string(certv1.CertificationTypeSingleNode)
			}
		}

		if r.Spec.BisectDepth > 0 {
			certType += fmt.Sprintf("(b%d)", r.Spec.BisectDepth)
		}

		group := cmp.Or(r.Spec.TopologyGroup, "-")
		for _, st := range r.Status.Stages {
			if st.Verdict == certv1.StageVerdictPass || (st.Verdict == "" && st.Phase == certv1.StagePhaseSucceeded) {
				passed++
			}
		}

		if !r.CreationTimestamp.IsZero() {
			age = duration.HumanDuration(max(0, time.Since(r.CreationTimestamp.Time)))
		}

		if _, err := fmt.Fprintf(tw, "%s\t%s\t%s\t%s\t%s\t%s\t%d/%d\t%s\n", r.Name, r.Spec.SuiteName, certType, group, node, cmp.Or(r.Status.Phase, certv1.RunPhasePending), passed, len(r.Spec.Suite.Stages), age); err != nil {
			return err
		}
	}

	return tw.Flush()
}
