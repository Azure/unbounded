// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package rollout

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"slices"
	"strings"

	yamlv3 "gopkg.in/yaml.v3"
	"k8s.io/apimachinery/pkg/util/validation"
	strictjson "sigs.k8s.io/json"
	"sigs.k8s.io/yaml"
)

const (
	PolicyConfigMap = "centerpivot-config"
	PolicyKey       = "policies.yaml"
)

// Source is one exact URL and application pair permitted by the installer.
type Source struct {
	NebraskaURL string `json:"nebraskaURL" yaml:"nebraskaURL"`
	AppID       string `json:"appID"       yaml:"appID"`
}

func validServer(raw string) bool {
	server, err := url.Parse(raw)
	return err == nil && server.Scheme == "https" && server.Hostname() != "" && server.User == nil && server.Fragment == "" && strings.TrimSpace(raw) == raw
}

func validID(id string) bool {
	return id != "" && id == strings.TrimSpace(id) && !strings.ContainsAny(id, "\r\n\t")
}

// ValidateSources rejects installer settings that can't represent a policy.
func ValidateSources(sources []Source) error {
	seen := make(map[Source]bool, len(sources))
	for _, source := range sources {
		if !validServer(source.NebraskaURL) || !validID(source.AppID) || seen[source] {
			return errors.New("allowedSources requires unique HTTPS URL and app ID pairs without credentials")
		}

		seen[source] = true
	}

	return nil
}

type Policy struct {
	Settings Settings
	Revision string
	Invalid  error
}

type Document struct {
	EmergencyStop bool
	Policies      map[string]*Policy
}

// Decode reads the whole document before returning any entry. A structural error or
// ambiguous name invalidates the file; a bad budget blocks just that policy.
func Decode(data []byte) (*Document, error) {
	// UnmarshalStrict alone ignores everything after the first YAML document.
	decoder := yamlv3.NewDecoder(bytes.NewReader(data))

	var document yamlv3.Node
	if err := decoder.Decode(&document); err != nil {
		return nil, fmt.Errorf("read policy document: %w", err)
	}

	if err := decoder.Decode(&document); err != io.EOF {
		return nil, errors.New("expected one policy document")
	}

	var file struct {
		EmergencyStop json.RawMessage `json:"emergencyStop"`
		Policies      []Spec          `json:"policies"`
	}

	raw, err := yaml.YAMLToJSONStrict(data)
	if err != nil {
		return nil, fmt.Errorf("parse rollout policies: %w", err)
	}

	problems, err := strictjson.UnmarshalStrict(raw, &file)
	if err = errors.Join(err, errors.Join(problems...)); err != nil {
		return nil, fmt.Errorf("decode rollout policies: %w", err)
	}

	var stopped bool
	if file.EmergencyStop != nil {
		if string(file.EmergencyStop) == "null" || json.Unmarshal(file.EmergencyStop, &stopped) != nil {
			return nil, errors.New("emergencyStop must be true or false")
		}
	}

	if file.Policies == nil && !stopped {
		return nil, errors.New("policies must be a list")
	}

	result := make(map[string]*Policy, len(file.Policies))
	for _, spec := range file.Policies {
		if len(validation.IsDNS1123Label(spec.Name)) > 0 || result[spec.Name] != nil {
			return nil, fmt.Errorf("invalid or duplicate policy name %q", spec.Name)
		}

		settings := spec.Settings()

		body, err := json.Marshal(settings)
		if err != nil {
			return nil, err
		}

		result[spec.Name] = &Policy{Settings: settings, Revision: fmt.Sprintf("%x", sha256.Sum256(body)), Invalid: spec.validate(settings)}
	}

	return &Document{Policies: result, EmergencyStop: stopped}, nil
}

func (spec Spec) validate(settings Settings) error {
	if spec.CAConfigMap != "" && len(validation.IsDNS1123Subdomain(spec.CAConfigMap)) > 0 {
		return errors.New("invalid caConfigMap name")
	}

	if len(spec.Apps) == 0 || len(spec.Apps) > 32 {
		return errors.New("a policy needs 1 to 32 apps")
	}

	seen := map[string]bool{}
	for _, app := range spec.Apps {
		if len(validation.IsDNS1123Label(app.Name)) > 0 || seen[app.Name] || !validID(app.AppID) {
			return fmt.Errorf("invalid or duplicate app %q: require a unique name and nonempty appID", app.Name)
		}

		seen[app.Name] = true
	}

	return settings.Validate()
}

// Sources only includes settings that passed validation. Report all policy
// errors to the installer without preventing unrelated groups from updating.
func (d *Document) Sources() ([]Source, error) {
	var problems []error

	sources := []Source{}

	names := make([]string, 0, len(d.Policies))
	for name := range d.Policies {
		names = append(names, name)
	}

	slices.Sort(names)

	for _, name := range names {
		p := d.Policies[name]
		if p.Invalid != nil {
			problems = append(problems, fmt.Errorf("policy %s: %w", name, p.Invalid))
			continue
		}

		for _, app := range p.Settings.Apps {
			sources = append(sources, Source{p.Settings.Server, app.AppID})
		}
	}

	slices.SortFunc(sources, func(a, b Source) int {
		if a.NebraskaURL != b.NebraskaURL {
			return strings.Compare(a.NebraskaURL, b.NebraskaURL)
		}

		return strings.Compare(a.AppID, b.AppID)
	})

	return slices.Compact(sources), errors.Join(problems...)
}
