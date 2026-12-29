// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package app

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"strings"
	"time"

	"github.com/spf13/cobra"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/wait"
	"sigs.k8s.io/controller-runtime/pkg/client"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

const (
	defaultMachineTrustTimeout = 2 * time.Minute
	machineTrustPollInterval   = 2 * time.Second
)

type machineTrustOptions struct {
	redfishCertFingerprint string
	yes                    bool
	replace                bool
	timeout                time.Duration
	kubeconfig             string
}

func newMachineTrustCommand(rt *machineCommandRuntime) *cobra.Command {
	opts := machineTrustOptions{}

	cmd := &cobra.Command{
		Use:   "trust NAME",
		Short: "Trust the observed Redfish certificate fingerprint",
		Long: `Trust the Redfish certificate fingerprint that metalman observed for a
Machine. The value is written to the Machine spec and becomes the trust anchor
for Redfish connections.

By default only a new or already matching value is trusted. Use --replace to
replace an existing anchor. A manual value must match metalman's observation
when both are available.`,
		Args: cobra.ExactArgs(1),
		RunE: func(cmd *cobra.Command, args []string) error {
			ctx := rt.context(cmd.Context())

			c, err := rt.clientWithKubeconfig(opts.kubeconfig)
			if err != nil {
				return err
			}

			return runMachineTrust(ctx, c, args[0], opts, cmd.InOrStdin(), cmd.OutOrStdout())
		},
	}

	cmd.Flags().StringVar(&opts.redfishCertFingerprint, "redfish-cert-fingerprint", "",
		"Manually verified Redfish certificate SHA-256 fingerprint (hex bytes, optionally colon-separated)")
	cmd.Flags().BoolVar(&opts.yes, "yes", false, "Skip the confirmation prompt")
	cmd.Flags().BoolVar(&opts.replace, "replace", false, "Replace a different trusted fingerprint")
	cmd.Flags().DurationVar(&opts.timeout, "timeout", defaultMachineTrustTimeout,
		"Time to wait for Redfish reachability after updating the fingerprint (0 waits indefinitely)")
	cmd.Flags().StringVar(&opts.kubeconfig, "kubeconfig", "", "Path to kubeconfig file")

	return cmd
}

func runMachineTrust(
	ctx context.Context,
	c client.WithWatch,
	name string,
	opts machineTrustOptions,
	in io.Reader,
	out io.Writer,
) error {
	manualFingerprint, err := normalizeManualRedfishFingerprint(opts.redfishCertFingerprint)
	if err != nil {
		return err
	}

	machine, err := getMachine(ctx, c, name)
	if err != nil {
		return err
	}

	printMachineTrustState(out, machine)

	selected, err := selectRedfishTrust(machine, manualFingerprint)
	if err != nil {
		return err
	}

	if selected == "" && trustedRedfishFingerprint(machine) == "" {
		return fmt.Errorf("machine %q has no observed Redfish certificate fingerprint; "+
			"metalman must observe first, or use --redfish-cert-fingerprint", name)
	}

	desired := machine.DeepCopy()
	netbootPath := machineNetbootPath(machine)

	changed, err := applyRedfishTrust(machine, desired, selected, opts.replace)
	if err != nil {
		return err
	}

	if !changed {
		if trustedRedfishFingerprint(machine) == "" {
			fprintln(out, "The trust anchor is already up to date; no changes are needed.")

			return nil
		}

		fprintln(out, "The trust anchor is already up to date; verifying Redfish reachability.")

		return waitForRedfishTrust(ctx, c, name, machine.Generation, opts.timeout, out)
	}

	printMachineTrustPlan(out, netbootPath, selected)

	if !opts.yes {
		if err := confirmMachineTrust(in, out); err != nil {
			return err
		}
	}

	// The optimistic-lock patch below is the atomic guard against a concurrent
	// write. This read gives the same protection with clients that do not
	// enforce resourceVersion preconditions, and produces a clearer error.
	latest, err := getMachine(ctx, c, name)
	if err != nil {
		return err
	}

	if latest.ResourceVersion != machine.ResourceVersion {
		return fmt.Errorf("machine %s changed since it was read; rerun the trust command", name)
	}

	patch := client.MergeFromWithOptions(machine, client.MergeFromWithOptimisticLock{})
	if err := c.Patch(ctx, desired, patch); err != nil {
		return fmt.Errorf("updating Machine %s trust anchor: %w", name, err)
	}

	printStep(out, fmt.Sprintf("Trusted value written to Machine %s", name))
	printStep(out, "Waiting for metalman to verify the trusted Redfish certificate...")

	return waitForRedfishTrust(ctx, c, name, desired.Generation, opts.timeout, out)
}

func waitForRedfishTrust(
	ctx context.Context,
	c client.WithWatch,
	name string,
	generation int64,
	timeout time.Duration,
	out io.Writer,
) error {
	waitCtx, cancel := contextWithOptionalTimeout(ctx, timeout)
	defer cancel()

	if err := waitForMachineRedfishReachable(waitCtx, c, name, generation, out); err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return fmt.Errorf("timed out waiting for Machine %s RedfishReachable condition: %w", name, err)
		}

		return err
	}

	return nil
}

func selectRedfishTrust(machine *v1alpha3.Machine, manualFingerprint string) (string, error) {
	candidate := ""

	if machine.Status.Redfish != nil {
		observed := strings.TrimSpace(machine.Status.Redfish.ObservedCertFingerprint)
		if observed != "" {
			normalized, err := v1alpha3.NormalizeCertFingerprint(observed)
			if err != nil {
				return "", fmt.Errorf("observed Redfish certificate fingerprint is invalid: %w", err)
			}

			candidate = normalized
		}
	}

	if manualFingerprint != "" {
		if candidate != "" && manualFingerprint != candidate {
			return "", fmt.Errorf("manual Redfish certificate fingerprint %q does not match observed fingerprint %q",
				manualFingerprint, candidate)
		}

		candidate = manualFingerprint
	}

	if candidate == "" {
		return "", nil
	}

	netboot := machine.Spec.Netboot()
	if netboot == nil {
		return "", fmt.Errorf("machine %s has no netboot configuration; cannot trust a Redfish certificate", machine.Name)
	}

	if netboot.Redfish == nil {
		return "", fmt.Errorf("machine %s has no Redfish configuration; cannot trust a Redfish certificate", machine.Name)
	}

	return candidate, nil
}

func trustedRedfishFingerprint(machine *v1alpha3.Machine) string {
	if netboot := machine.Spec.Netboot(); netboot != nil && netboot.Redfish != nil {
		return netboot.Redfish.CertFingerprint
	}

	return ""
}

func applyRedfishTrust(
	original, desired *v1alpha3.Machine,
	fingerprint string,
	replace bool,
) (bool, error) {
	if fingerprint == "" {
		return false, nil
	}

	current := desired.Spec.Netboot().Redfish.CertFingerprint
	if current == "" {
		desired.Spec.Netboot().Redfish.CertFingerprint = fingerprint

		return true, nil
	}

	normalizedCurrent, err := v1alpha3.NormalizeCertFingerprint(current)
	if err == nil && normalizedCurrent == fingerprint {
		return false, nil
	}

	if !replace {
		return false, fmt.Errorf("machine %s already trusts a different Redfish certificate fingerprint %q; "+
			"use --replace to overwrite it", original.Name, current)
	}

	desired.Spec.Netboot().Redfish.CertFingerprint = fingerprint

	return true, nil
}

func normalizeManualRedfishFingerprint(value string) (string, error) {
	if strings.TrimSpace(value) == "" {
		return "", nil
	}

	normalized, err := v1alpha3.NormalizeCertFingerprint(value)
	if err != nil {
		return "", fmt.Errorf("invalid --redfish-cert-fingerprint: %w", err)
	}

	return normalized, nil
}

func machineNetbootPath(machine *v1alpha3.Machine) string {
	if machine.Spec.Host != nil && machine.Spec.Host.Netboot != nil {
		return "spec.host.netboot"
	}

	return "spec.pxe"
}

func printMachineTrustState(out io.Writer, machine *v1alpha3.Machine) {
	netboot := machine.Spec.Netboot()

	redfishURL := ""
	trustedRedfish := ""
	legacyRedfish := ""

	if netboot != nil && netboot.Redfish != nil {
		redfishURL = netboot.Redfish.URL
		trustedRedfish = netboot.Redfish.CertFingerprint
	}

	var observedRedfish, observedRedfishAt string

	if machine.Status.Redfish != nil {
		observedRedfish = machine.Status.Redfish.ObservedCertFingerprint
		observedRedfishAt = formatMachineTrustTime(machine.Status.Redfish.ObservedAt)
		legacyRedfish = machine.Status.Redfish.CertFingerprint
	}

	fprintln(out, "Observed Redfish certificate:")
	printConfig(out, "URL", valueOrNone(redfishURL))

	if observedRedfish == "" {
		fprintln(out, "  No observed certificate fingerprint; metalman must observe first, "+
			"or use --redfish-cert-fingerprint.")
	} else {
		printConfig(out, "Fingerprint", observedRedfish)
		printConfig(out, "Observed at", observedRedfishAt)
	}

	if legacyRedfish != "" {
		printConfig(out, "Legacy status", legacyRedfish+" (legacy, informational only)")
	}

	fprintln(out, "Current trusted value:")
	printConfig(out, "Redfish cert", valueOrNone(trustedRedfish))

	fprintln(out)
}

func printMachineTrustPlan(out io.Writer, netbootPath, fingerprint string) {
	fprintln(out, "The following trust anchor will be written:")
	printConfig(out, netbootPath+".redfish.certFingerprint", fingerprint)

	fprintln(out)
}

func confirmMachineTrust(in io.Reader, out io.Writer) error {
	if _, err := fmt.Fprint(out, "Trust this value? [y/N] "); err != nil {
		return fmt.Errorf("writing trust confirmation prompt: %w", err)
	}

	if in == nil {
		return errors.New("reading trust confirmation: no input available; rerun with --yes to skip confirmation")
	}

	line, err := bufio.NewReader(io.LimitReader(in, 4096)).ReadString('\n')
	if err != nil && line == "" {
		return fmt.Errorf("reading trust confirmation: %w; rerun with --yes to skip confirmation", err)
	}

	switch strings.ToLower(strings.TrimSpace(line)) {
	case "y", "yes":
		return nil
	default:
		return errors.New("trust operation aborted")
	}
}

func waitForMachineRedfishReachable(
	ctx context.Context,
	c client.WithWatch,
	name string,
	generation int64,
	out io.Writer,
) error {
	return wait.PollUntilContextCancel(ctx, machineTrustPollInterval, true,
		func(ctx context.Context) (bool, error) {
			machine, err := getMachine(ctx, c, name)
			if err != nil {
				// Transient API errors should not defeat --timeout. Permanent
				// authorization and not-found errors are returned immediately.
				if apierrors.IsUnauthorized(err) || apierrors.IsForbidden(err) || apierrors.IsNotFound(err) {
					return false, err
				}

				return false, nil
			}

			condition := meta.FindStatusCondition(machine.Status.Conditions, v1alpha3.MachineConditionRedfishReachable)
			if condition == nil || condition.ObservedGeneration < generation {
				return false, nil
			}

			switch condition.Status {
			case metav1.ConditionTrue:
				printStep(out, "Redfish is reachable with the trusted certificate")

				return true, nil
			case metav1.ConditionFalse:
				message := condition.Reason
				if condition.Message != "" {
					message += ": " + condition.Message
				}

				return false, fmt.Errorf("RedfishReachable is False for generation %d: %s",
					condition.ObservedGeneration, message)
			default:
				return false, nil
			}
		})
}

func formatMachineTrustTime(t *metav1.Time) string {
	if t == nil || t.IsZero() {
		return "(not reported)"
	}

	return t.Time.UTC().Format(time.RFC3339)
}

func valueOrNone(value string) string {
	if value == "" {
		return "(none)"
	}

	return value
}
