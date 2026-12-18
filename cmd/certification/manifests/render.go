// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package manifests

import (
	"cmp"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"text/template"
)

type Config struct {
	TemplatesDir, CRDDir, OutputDir string
	Data                            map[string]string
}

var (
	renamePath    = os.Rename
	templateFuncs = template.FuncMap{
		"default":    func(fb, v string) string { return cmp.Or(strings.TrimSpace(v), fb) },
		"empty":      func(v string) bool { return strings.TrimSpace(v) == "" },
		"regexMatch": regexp.MatchString,
		"fail":       func(msg string) (string, error) { return "", errors.New(msg) },
	}
)

func resolveRealPath(p string) (string, error) {
	abs, err := filepath.Abs(p)
	if err != nil {
		return "", err
	}

	var tail []string

	for cur := abs; ; {
		if resolved, err := filepath.EvalSymlinks(cur); err == nil {
			for i := len(tail) - 1; i >= 0; i-- {
				resolved = filepath.Join(resolved, tail[i])
			}

			return resolved, nil
		} else if !errors.Is(err, os.ErrNotExist) {
			return "", err
		}

		parent := filepath.Dir(cur)
		if parent == cur {
			return abs, nil
		}

		tail, cur = append(tail, filepath.Base(cur)), parent
	}
}

func validateOutputDir(outputDir, templatesDir, crdDir string) (string, error) {
	clean := filepath.Clean(outputDir)
	if clean == "." || clean == ".." || strings.HasPrefix(clean, ".."+string(filepath.Separator)) {
		return "", fmt.Errorf("refusing to render into unsafe output directory %q", outputDir)
	}

	absOut, err := resolveRealPath(outputDir)
	if err != nil || absOut == filepath.Dir(absOut) {
		return "", fmt.Errorf("refusing to render into unsafe output directory %q", outputDir)
	}

	within := func(a, b string) bool {
		rel, err := filepath.Rel(a, b)
		return err == nil && rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator))
	}

	for _, c := range [2]struct {
		dir, label string
		both       bool
	}{{templatesDir, "templates", false}, {crdDir, "CRD", true}} {
		if c.dir == "" {
			continue
		}

		absDir, err := resolveRealPath(c.dir)
		if err != nil {
			return "", fmt.Errorf("resolve %s directory %s: %w", c.label, c.dir, err)
		}

		if within(absOut, absDir) || (c.both && within(absDir, absOut)) {
			return "", fmt.Errorf("output directory %q overlaps %s directory %q", outputDir, c.label, c.dir)
		}
	}

	return absOut, nil
}

func Render(cfg Config) ([]string, error) {
	if cfg.TemplatesDir == "" || cfg.OutputDir == "" {
		return nil, errors.New("templates directory and output directory are required")
	}

	absOut, err := validateOutputDir(cfg.OutputDir, cfg.TemplatesDir, cfg.CRDDir)
	if err != nil {
		return nil, err
	}

	if err := os.MkdirAll(filepath.Dir(absOut), 0o755); err != nil {
		return nil, fmt.Errorf("create parent directory %s: %w", filepath.Dir(absOut), err)
	}

	stageDir, err := os.MkdirTemp(filepath.Dir(absOut), ".signal-manifests-render-*")
	if err != nil {
		return nil, fmt.Errorf("create staging directory: %w", err)
	}

	defer func() { _ = os.RemoveAll(stageDir) }() //nolint:errcheck // best-effort cleanup of staging temp dir

	rendered, err := RenderTemplates(cfg.TemplatesDir, stageDir, cfg.Data)
	if err != nil {
		return nil, err
	}

	if cfg.CRDDir != "" {
		crds, err := renderDir(cfg.CRDDir, filepath.Join(stageDir, "crd"), ".yaml", "crd", func(n string, b []byte) (string, []byte, error) { return n, b, nil })
		if err != nil {
			return nil, err
		}

		rendered = append(rendered, crds...)
	}

	if err := os.Chmod(stageDir, 0o755); err != nil {
		return nil, err
	}

	var backupDir string
	if _, err := os.Lstat(absOut); err == nil {
		backupDir = filepath.Join(filepath.Dir(absOut), ".signal-manifests-backup-"+filepath.Base(stageDir))
		if err := renamePath(absOut, backupDir); err != nil {
			return nil, fmt.Errorf("backup output directory %s: %w", cfg.OutputDir, err)
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, fmt.Errorf("stat output directory %s: %w", cfg.OutputDir, err)
	}

	if err := renamePath(stageDir, absOut); err != nil {
		if backupDir != "" {
			if restoreErr := renamePath(backupDir, absOut); restoreErr != nil {
				return nil, fmt.Errorf("replace output directory %s: %w (rollback failed: %v)", cfg.OutputDir, err, restoreErr)
			}
		}

		return nil, fmt.Errorf("replace output directory %s: %w", cfg.OutputDir, err)
	}

	if backupDir != "" {
		if rmErr := os.RemoveAll(backupDir); rmErr != nil {
			return nil, fmt.Errorf("remove backup output dir %s: %w", backupDir, rmErr)
		}
	}

	slices.Sort(rendered)

	return rendered, nil
}

func RenderTemplates(templatesDir, outputDir string, data map[string]string) ([]string, error) {
	return renderDir(templatesDir, outputDir, ".yaml.tmpl", "", func(name string, raw []byte) (string, []byte, error) {
		tmpl, err := template.New(name).Funcs(templateFuncs).Option("missingkey=zero").Parse(string(raw))
		if err != nil {
			return "", nil, fmt.Errorf("parse template %s: %w", name, err)
		}

		var buf strings.Builder
		if err := tmpl.Execute(&buf, data); err != nil {
			return "", nil, fmt.Errorf("render template %s: %w", name, err)
		}

		if strings.TrimSpace(buf.String()) == "" {
			return "", nil, nil
		}

		return strings.TrimSuffix(name, ".tmpl"), []byte(buf.String()), nil
	})
}

func renderDir(srcDir, dstDir, suffix, prefix string, fn func(string, []byte) (string, []byte, error)) ([]string, error) {
	entries, err := os.ReadDir(srcDir)
	if err != nil {
		return nil, fmt.Errorf("read directory %s: %w", srcDir, err)
	}

	if err := os.MkdirAll(dstDir, 0o755); err != nil {
		return nil, err
	}

	var names []string

	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), suffix) {
			continue
		}

		raw, err := os.ReadFile(filepath.Join(srcDir, e.Name()))
		if err != nil {
			return nil, err
		}

		outName, out, err := fn(e.Name(), raw)
		if err != nil {
			return nil, err
		}

		if out == nil {
			continue
		}

		if err := os.WriteFile(filepath.Join(dstDir, outName), out, 0o644); err != nil {
			return nil, err
		}

		names = append(names, filepath.Join(prefix, outName))
	}

	slices.Sort(names)

	return names, nil
}
