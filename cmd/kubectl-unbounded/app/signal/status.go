// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package signal

import (
	"context"
	"fmt"
	"io"
	"sort"

	"github.com/spf13/cobra"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/cli-runtime/pkg/genericclioptions"
	"k8s.io/cli-runtime/pkg/printers"
	"k8s.io/client-go/dynamic"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

var certificationRunResource = schema.GroupVersionResource{
	Group:    signalv1.GroupVersion.Group,
	Version:  signalv1.GroupVersion.Version,
	Resource: "certificationruns",
}

func newStatusCommand(configFlags *genericclioptions.ConfigFlags) *cobra.Command {
	cmd := &cobra.Command{
		Use:   "status",
		Short: "Show the controller-owned Signal acceptance lifecycle",
		Long: "Show the persisted acceptance verdict, stage, blocker, closed reason, and evidence digest. " +
			"The command reads only CertificationRun status and does not infer lifecycle state.",
		Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			config, err := configFlags.ToRESTConfig()
			if err != nil {
				return fmt.Errorf("load Kubernetes configuration: %w", err)
			}

			namespace, _, err := configFlags.ToRawKubeConfigLoader().Namespace()
			if err != nil {
				return fmt.Errorf("resolve Kubernetes namespace: %w", err)
			}

			client, err := dynamic.NewForConfig(config)
			if err != nil {
				return fmt.Errorf("create Kubernetes client: %w", err)
			}

			return runStatus(cmd.Context(), client, namespace, cmd.OutOrStdout())
		},
	}

	configFlags.AddFlags(cmd.Flags())

	return cmd
}

func runStatus(
	ctx context.Context,
	client dynamic.Interface,
	namespace string,
	out io.Writer,
) error {
	objects, err := client.Resource(certificationRunResource).Namespace(namespace).
		List(ctx, metav1.ListOptions{})
	if err != nil {
		return fmt.Errorf("list CertificationRuns: %w", err)
	}

	runs := make([]signalv1.CertificationRun, 0, len(objects.Items))
	for index := range objects.Items {
		var run signalv1.CertificationRun
		if err := runtime.DefaultUnstructuredConverter.FromUnstructured(
			objects.Items[index].Object,
			&run,
		); err != nil {
			return fmt.Errorf("decode CertificationRun %q: %w", objects.Items[index].GetName(), err)
		}

		runs = append(runs, run)
	}

	sort.Slice(runs, func(left, right int) bool {
		if runs[left].CreationTimestamp.Equal(&runs[right].CreationTimestamp) {
			return runs[left].Name < runs[right].Name
		}

		return runs[left].CreationTimestamp.Before(&runs[right].CreationTimestamp)
	})

	if len(runs) == 0 {
		_, err := fmt.Fprintln(out, "No CertificationRuns found.")

		return err
	}

	table := &metav1.Table{
		ColumnDefinitions: []metav1.TableColumnDefinition{
			{Name: "Run", Type: "string"},
			{Name: "Purpose", Type: "string"},
			{Name: "Verdict", Type: "string"},
			{Name: "Lifecycle", Type: "string"},
			{Name: "Current Stage", Type: "string"},
			{Name: "Blocker", Type: "string"},
			{Name: "Closed Reason", Type: "string"},
			{Name: "Evidence", Type: "string"},
		},
	}

	for index := range runs {
		run := &runs[index]

		purpose := signalv1.RunPurposeCertification
		if run.Spec.Intent != nil {
			purpose = run.Spec.Intent.Purpose
		}

		currentStage := run.Status.Lifecycle.CurrentStage
		if currentStage == "" {
			currentStage = "-"
		}

		if run.Status.Lifecycle.CurrentStageTotal > 0 {
			currentStage = fmt.Sprintf(
				"%s (%d/%d)",
				currentStage,
				run.Status.Lifecycle.CurrentStageIndex,
				run.Status.Lifecycle.CurrentStageTotal,
			)
		}

		digest := run.Status.Evidence.Digest
		if digest == "" {
			digest = "-"
		}

		table.Rows = append(table.Rows, metav1.TableRow{Cells: []any{
			run.Name,
			purpose,
			run.Status.Lifecycle.Verdict,
			run.Status.Lifecycle.Stage,
			currentStage,
			run.Status.Lifecycle.Blocker,
			run.Status.Lifecycle.ClosedReason,
			digest,
		}})
	}

	if err := printers.NewTablePrinter(printers.PrintOptions{}).PrintObj(table, out); err != nil {
		return fmt.Errorf("print Signal status: %w", err)
	}

	return nil
}
