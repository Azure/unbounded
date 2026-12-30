// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Command render produces one independent installation, with admission and
// controller settings derived from the same validated rollout policy.
package main

import (
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"

	"k8s.io/apimachinery/pkg/util/validation"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/operatorapi"
	"github.com/Azure/unbounded/hack/cmd/render-manifests/render"
)

type options struct {
	previous                           string
	namespace, image, prefix, selector string
	operations                         bool
}

func main() {
	var (
		opts         options
		file, output string
	)
	flag.StringVar(&file, "policies", "", "rollout policy document (required)")
	flag.StringVar(&opts.previous, "retain-sources-from", "", "previous control.json while updates are still outstanding")
	flag.StringVar(&output, "output-dir", "bin/centerpivot-direct", "directory for direct installation manifests")
	flag.StringVar(&opts.namespace, "namespace", "unbounded-system", "controller namespace")
	flag.StringVar(&opts.image, "image", "", "controller image (required)")
	flag.StringVar(&opts.prefix, "trident-prefix", names.Prefix, "Trident annotation prefix")
	flag.StringVar(&opts.selector, "node-info-selector", names.ManagedLabel+"=true", "one key=value selecting workers for node-info")
	flag.BoolVar(&opts.operations, "machine-operations", false, "coordinate with the MachineOperation API")
	flag.Parse()

	data, err := os.ReadFile(file)
	if err == nil {
		err = opts.render("deploy/centerpivot", output, data)
	}

	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func (o options) render(templates, output string, data []byte) error {
	key, value, found := strings.Cut(o.selector, "=")
	if !found || len(validation.IsQualifiedName(key)) > 0 || len(validation.IsValidLabelValue(value)) > 0 {
		return errors.New("expected one node-info selector key=value")
	}

	if len(validation.IsDNS1123Label(o.namespace)) > 0 || len(validation.IsDNS1123Subdomain(o.prefix)) > 0 {
		return errors.New("invalid namespace or Trident prefix")
	}

	if o.image == "" || strings.ContainsAny(o.image, " \n\r\t") {
		return errors.New("a controller image is required")
	}

	sources, err := operatorapi.PolicySources(data)
	if err != nil {
		return err
	}

	control := operatorapi.Control{Enabled: true, Allowed: sources}

	if o.previous != "" {
		data, err := os.ReadFile(o.previous)
		if err != nil {
			return err
		}

		old, err := operatorapi.ReadControl(string(data))
		if err != nil {
			return err
		}

		for _, source := range old.AdmissionSources() {
			if !slices.Contains(sources, source) {
				control.Retained = append(control.Retained, source)
			}
		}
	}

	if len(control.AdmissionSources()) == 0 {
		return errors.New("at least one rollout policy is required")
	}

	expr, err := operatorapi.AllowedSourcesExpression(control.AdmissionSources())
	if err != nil {
		return err
	}

	raw, err := json.Marshal(control)
	if err != nil {
		return err
	}

	out, err := filepath.Abs(output)
	if err != nil {
		return err
	}

	root, err := filepath.Abs(templates)
	if err != nil {
		return err
	}

	if out == root || strings.HasPrefix(out, root+string(filepath.Separator)) {
		return errors.New("choose an output directory outside the template tree")
	}

	if entries, err := os.ReadDir(out); err != nil && !os.IsNotExist(err) {
		return err
	} else if len(entries) > 0 {
		return errors.New("choose an empty directory for the installation")
	}

	values := map[string]string{
		"Namespace": o.namespace, "Image": strconv.Quote(o.image), "TridentAnnotationPrefix": o.prefix,
		"Control": string(raw), "AllowedSources": expr, "MachineOperations": strconv.FormatBool(o.operations),
		"SelectorKey": key, "SelectorValue": value,
	}
	if err := render.Render(templates, out, values); err != nil {
		return err
	}
	// Directory installs must put the restrictions in place before RBAC and workloads.
	return os.Rename(filepath.Join(out, "05-admission.yaml"), filepath.Join(out, "00-admission.yaml"))
}
