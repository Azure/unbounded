// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package app

import (
	"bufio"
	"bytes"
	"context"
	"crypto/x509"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"os"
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
	redfish                bool
	tpm                    bool
	redfishCertFingerprint string
	ekPublicKeyFile        string
	yes                    bool
	replace                bool
	timeout                time.Duration
	kubeconfig             string
}

type machineTrustEKPublicKey struct {
	pem         string
	der         []byte
	fingerprint string
}

func newMachineTrustCommand(rt *machineCommandRuntime) *cobra.Command {
	opts := machineTrustOptions{}

	cmd := &cobra.Command{
		Use:   "trust NAME",
		Short: "Trust observed Redfish certificate and TPM endorsement key pins",
		Long: `Trust the Redfish certificate fingerprint and TPM endorsement key that
metalman observed for a Machine. The values are written to the Machine spec
and become the trust anchors for Redfish connections and TPM attestation.

By default only new or already matching values are trusted. Use --redfish or
--tpm with --replace to replace one existing anchor without touching the
other. Manual values must match metalman's observations when both are
available.`,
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

	cmd.Flags().BoolVar(&opts.redfish, "redfish", false, "Trust only the Redfish certificate (required to replace it)")
	cmd.Flags().BoolVar(&opts.tpm, "tpm", false, "Trust only the TPM endorsement key (required to replace it)")
	cmd.Flags().StringVar(&opts.redfishCertFingerprint, "redfish-cert-fingerprint", "",
		"Manually verified Redfish certificate SHA-256 fingerprint (hex bytes, optionally colon-separated)")
	cmd.Flags().StringVar(&opts.ekPublicKeyFile, "ek-public-key-file", "",
		"Path to a PEM-encoded PKIX TPM endorsement public key to trust")
	cmd.Flags().BoolVar(&opts.yes, "yes", false, "Skip the confirmation prompt")
	cmd.Flags().BoolVar(&opts.replace, "replace", false, "Replace a different trusted value")
	cmd.Flags().DurationVar(&opts.timeout, "timeout", defaultMachineTrustTimeout,
		"Time to wait for Redfish reachability after updating a Redfish pin (0 waits indefinitely)")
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
	manualRedfish, err := normalizeManualRedfishFingerprint(opts.redfishCertFingerprint)
	if err != nil {
		return err
	}

	manualEK, err := readManualEKPublicKey(opts.ekPublicKeyFile)
	if err != nil {
		return err
	}

	machine, err := getMachine(ctx, c, name)
	if err != nil {
		return err
	}

	printMachineTrustState(out, machine)

	observed := observedMachineTrust(machine)

	selectedRedfish, selectedEK, err := selectMachineTrust(machine, observed, manualRedfish, manualEK, opts)
	if err != nil {
		return err
	}

	if selectedRedfish == "" && selectedEK == nil && !hasTrustedAnchor(machine) {
		return fmt.Errorf("machine %q has no observed Redfish certificate fingerprint or TPM EK public key; "+
			"metalman must observe first, or use --redfish-cert-fingerprint or --ek-public-key-file",
			name)
	}

	desired := machine.DeepCopy()
	netbootPath := machineNetbootPath(machine)

	redfishChanged, err := applyRedfishTrust(machine, desired, selectedRedfish, opts.replace)
	if err != nil {
		return err
	}

	tpmChanged, err := applyTPMEKTrust(machine, desired, selectedEK, opts.replace)
	if err != nil {
		return err
	}

	if !redfishChanged && !tpmChanged {
		if trustedRedfishFingerprint(machine) == "" {
			fprintln(out, "Trust anchors are already up to date; no changes are needed.")

			return nil
		}

		fprintln(out, "Trust anchors are already up to date; verifying Redfish reachability.")

		return waitForRedfishTrust(ctx, c, name, machine.Generation, opts.timeout, out)
	}

	printMachineTrustPlan(out, netbootPath, selectedRedfish, selectedEK, redfishChanged, tpmChanged)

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
		return fmt.Errorf("updating Machine %s trust anchors: %w", name, err)
	}

	printStep(out, fmt.Sprintf("Trusted values written to Machine %s", name))

	if redfishChanged {
		printStep(out, "Waiting for metalman to verify the trusted Redfish certificate...")

		if err := waitForRedfishTrust(ctx, c, name, desired.Generation, opts.timeout, out); err != nil {
			return err
		}
	}

	if tpmChanged && !redfishChanged {
		fprintln(out, "The next TPM attestation will use the trusted EK public key.")
	}

	return nil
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

type observedMachineTrustValues struct {
	redfishFingerprint string
	tpmEK              *machineTrustEKPublicKey
	tpmEKPEM           string
}

func observedMachineTrust(machine *v1alpha3.Machine) observedMachineTrustValues {
	var observed observedMachineTrustValues

	if machine.Status.Redfish != nil {
		observed.redfishFingerprint = strings.TrimSpace(machine.Status.Redfish.ObservedCertFingerprint)
	}

	if machine.Status.TPM == nil {
		return observed
	}

	observed.tpmEKPEM = strings.TrimSpace(machine.Status.TPM.ObservedEKPublicKey)

	if observed.tpmEKPEM == "" {
		return observed
	}

	parsed, err := parseMachineTrustEKPublicKey([]byte(observed.tpmEKPEM))
	if err == nil {
		observed.tpmEK = &parsed
	}

	return observed
}

func selectMachineTrust(
	machine *v1alpha3.Machine,
	observed observedMachineTrustValues,
	manualRedfish string,
	manualEK *machineTrustEKPublicKey,
	opts machineTrustOptions,
) (string, *machineTrustEKPublicKey, error) {
	candidateRedfish := ""

	if observed.redfishFingerprint != "" {
		normalized, err := v1alpha3.NormalizeCertFingerprint(observed.redfishFingerprint)
		if err != nil {
			return "", nil, fmt.Errorf("observed Redfish certificate fingerprint is invalid: %w", err)
		}

		candidateRedfish = normalized
	}

	if manualRedfish != "" {
		if candidateRedfish != "" && manualRedfish != candidateRedfish {
			return "", nil, fmt.Errorf("manual Redfish certificate fingerprint %q does not match observed fingerprint %q",
				manualRedfish, candidateRedfish)
		}

		candidateRedfish = manualRedfish
	}

	var candidateEK *machineTrustEKPublicKey

	if observed.tpmEKPEM != "" {
		if observed.tpmEK == nil {
			return "", nil, errors.New("observed TPM EK public key is not a valid PEM-encoded PKIX public key")
		}

		candidateEK = observed.tpmEK
	}

	if manualEK != nil {
		if candidateEK != nil && !bytes.Equal(manualEK.der, candidateEK.der) {
			return "", nil, fmt.Errorf("manual TPM EK public key does not match observed TPM EK public key "+
				"(manual SHA-256 %s, observed SHA-256 %s)", manualEK.fingerprint, candidateEK.fingerprint)
		}

		candidateEK = manualEK
	}

	explicitRedfish := opts.redfish || manualRedfish != ""
	explicitTPM := opts.tpm || manualEK != nil

	var (
		selectedRedfish string
		selectedEK      *machineTrustEKPublicKey
	)

	if explicitRedfish || explicitTPM {
		if explicitRedfish {
			if candidateRedfish == "" {
				return "", nil, fmt.Errorf("machine %s has no observed or manual Redfish certificate fingerprint", machine.Name)
			}

			selectedRedfish = candidateRedfish
		}

		if explicitTPM {
			if candidateEK == nil {
				return "", nil, fmt.Errorf("machine %s has no observed or manual TPM EK public key", machine.Name)
			}

			selectedEK = candidateEK
		}
	} else {
		var conflicts []string

		if candidateRedfish != "" {
			current := trustedRedfishFingerprint(machine)
			switch {
			case current == "":
				selectedRedfish = candidateRedfish
			case redfishFingerprintsEqual(current, candidateRedfish):
			default:
				conflicts = append(conflicts, "Redfish certificate")
			}
		}

		if candidateEK != nil {
			current := trustedEKPublicKey(machine)
			currentParsed, err := parseMachineTrustEKPublicKey([]byte(current))

			switch {
			case current == "":
				selectedEK = candidateEK
			case err == nil && bytes.Equal(currentParsed.der, candidateEK.der):
			default:
				conflicts = append(conflicts, "TPM endorsement key")
			}
		}

		if len(conflicts) > 0 {
			return "", nil, fmt.Errorf("machine %s already trusts a different %s; "+
				"rerun with --redfish or --tpm plus --replace to replace only the intended value",
				machine.Name, strings.Join(conflicts, " and "))
		}
	}

	if selectedRedfish != "" {
		netboot := machine.Spec.Netboot()
		if netboot == nil {
			return "", nil, fmt.Errorf("machine %s has no netboot configuration; cannot trust a Redfish certificate", machine.Name)
		}

		if netboot.Redfish == nil {
			return "", nil, fmt.Errorf("machine %s has no Redfish configuration; cannot trust a Redfish certificate", machine.Name)
		}
	}

	if selectedEK != nil && machine.Spec.Netboot() == nil {
		return "", nil, fmt.Errorf("machine %s has no netboot configuration; cannot trust a TPM EK public key", machine.Name)
	}

	return selectedRedfish, selectedEK, nil
}

func trustedRedfishFingerprint(machine *v1alpha3.Machine) string {
	if netboot := machine.Spec.Netboot(); netboot != nil && netboot.Redfish != nil {
		return netboot.Redfish.CertFingerprint
	}

	return ""
}

func trustedEKPublicKey(machine *v1alpha3.Machine) string {
	if netboot := machine.Spec.Netboot(); netboot != nil && netboot.TPM != nil {
		return netboot.TPM.EKPublicKey
	}

	return ""
}

func redfishFingerprintsEqual(a, b string) bool {
	normalizedA, errA := v1alpha3.NormalizeCertFingerprint(a)
	normalizedB, errB := v1alpha3.NormalizeCertFingerprint(b)

	return errA == nil && errB == nil && normalizedA == normalizedB
}

func hasTrustedAnchor(machine *v1alpha3.Machine) bool {
	return trustedRedfishFingerprint(machine) != "" || trustedEKPublicKey(machine) != ""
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

func applyTPMEKTrust(
	original, desired *v1alpha3.Machine,
	ek *machineTrustEKPublicKey,
	replace bool,
) (bool, error) {
	if ek == nil {
		return false, nil
	}

	netboot := desired.Spec.Netboot()
	if netboot.TPM == nil {
		netboot.TPM = &v1alpha3.TPMSpec{}
	}

	current := netboot.TPM.EKPublicKey
	if current == "" {
		netboot.TPM.EKPublicKey = ek.pem

		return true, nil
	}

	currentParsed, err := parseMachineTrustEKPublicKey([]byte(current))
	if err == nil && bytes.Equal(currentParsed.der, ek.der) {
		return false, nil
	}

	if !replace {
		return false, fmt.Errorf("machine %s already trusts a different TPM EK public key; "+
			"use --replace to overwrite it", original.Name)
	}

	netboot.TPM.EKPublicKey = ek.pem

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

func readManualEKPublicKey(path string) (*machineTrustEKPublicKey, error) {
	if strings.TrimSpace(path) == "" {
		return nil, nil
	}

	data, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("reading --ek-public-key-file %s: %w", path, err)
	}

	parsed, err := parseMachineTrustEKPublicKey(data)
	if err != nil {
		return nil, fmt.Errorf("invalid --ek-public-key-file %s: %w", path, err)
	}

	return &parsed, nil
}

func parseMachineTrustEKPublicKey(data []byte) (machineTrustEKPublicKey, error) {
	block, _ := pem.Decode(data)
	if block == nil {
		return machineTrustEKPublicKey{}, errors.New("no PEM block found")
	}

	key, err := x509.ParsePKIXPublicKey(block.Bytes)
	if err != nil {
		return machineTrustEKPublicKey{}, fmt.Errorf("parsing PKIX public key: %w", err)
	}

	der, err := x509.MarshalPKIXPublicKey(key)
	if err != nil {
		return machineTrustEKPublicKey{}, fmt.Errorf("marshaling PKIX public key: %w", err)
	}

	return machineTrustEKPublicKey{
		pem:         string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: der})),
		der:         der,
		fingerprint: v1alpha3.SHA256Fingerprint(der),
	}, nil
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

	var (
		observedEKPEM     string
		observedEKAt      string
		observedEKFrom    string
		legacyEKPublicKey string
	)

	if machine.Status.TPM != nil {
		observedEKPEM = strings.TrimSpace(machine.Status.TPM.ObservedEKPublicKey)
		observedEKAt = formatMachineTrustTime(machine.Status.TPM.ObservedAt)
		observedEKFrom = machine.Status.TPM.ObservedFrom
		legacyEKPublicKey = machine.Status.TPM.EKPublicKey
	}

	fprintln(out, "Observed TPM endorsement key:")

	if observedEKPEM == "" {
		fprintln(out, "  No observed EK public key; metalman must observe it during TPM attestation first, "+
			"or use --ek-public-key-file.")
	} else {
		if parsed, err := parseMachineTrustEKPublicKey([]byte(observedEKPEM)); err != nil {
			printConfig(out, "Fingerprint", "(invalid PKIX public key)")
		} else {
			printConfig(out, "Fingerprint", parsed.fingerprint)
		}

		printConfig(out, "Observed at", observedEKAt)
		printConfig(out, "Source IP", valueOrNone(observedEKFrom))
	}

	if legacyEKPublicKey != "" {
		legacy := "(legacy, informational only)"
		if block, _ := pem.Decode([]byte(legacyEKPublicKey)); block != nil {
			legacy = v1alpha3.SHA256Fingerprint(block.Bytes) + " (legacy, informational only)"
		}

		printConfig(out, "Legacy status", legacy)
	}

	fprintln(out, "Current trusted values:")
	printConfig(out, "Redfish cert", valueOrNone(trustedRedfish))

	if netboot == nil || netboot.TPM == nil || netboot.TPM.EKPublicKey == "" {
		printConfig(out, "TPM EK key", "(none)")
	} else {
		trustedEK := netboot.TPM.EKPublicKey
		if parsed, err := parseMachineTrustEKPublicKey([]byte(trustedEK)); err == nil {
			printConfig(out, "TPM EK key", "SHA-256 "+parsed.fingerprint)
			fprintf(out, "%s\n", indentMachineTrustPEM(parsed.pem))
		} else {
			fprintf(out, "  %s\n", trustedEK)
		}
	}

	fprintln(out)
}

func printMachineTrustPlan(
	out io.Writer,
	netbootPath string,
	redfish string,
	ek *machineTrustEKPublicKey,
	redfishChanged bool,
	tpmChanged bool,
) {
	fprintln(out, "The following trust anchors will be written:")

	if redfishChanged {
		printConfig(out, netbootPath+".redfish.certFingerprint", redfish)
	}

	if tpmChanged {
		printConfig(out, netbootPath+".tpm.ekPublicKey", "SHA-256 "+ek.fingerprint)
		fprintf(out, "%s\n", indentMachineTrustPEM(ek.pem))
	}

	fprintln(out)
}

func confirmMachineTrust(in io.Reader, out io.Writer) error {
	if _, err := fmt.Fprint(out, "Trust these values? [y/N] "); err != nil {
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

func indentMachineTrustPEM(value string) string {
	lines := strings.Split(strings.TrimSuffix(value, "\n"), "\n")
	for i := range lines {
		lines[i] = "    " + lines[i]
	}

	return strings.Join(lines, "\n")
}
