// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cargo

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/Azure/unbounded/hack/cmd/notice/internal/notice"
	"github.com/Azure/unbounded/hack/cmd/notice/internal/testutil"
)

func TestCollectorAbsentCargoFiles(t *testing.T) {
	for _, placeholder := range []bool{false, true} {
		name := "missing directory"
		if placeholder {
			name = "placeholder directory"
		}

		t.Run(name, func(t *testing.T) {
			root := t.TempDir()
			if placeholder {
				testutil.WriteTree(t, root, map[string]string{"cmd/racer/README.md": "Placeholder"})
			}

			c := New(filepath.Join(t.TempDir(), "nonexistent-cache"))
			if err := c.Precheck(root); err != nil {
				t.Fatalf("Precheck: %v", err)
			}

			entries, err := c.Collect(root)
			if err != nil || len(entries) != 0 {
				t.Fatalf("Collect = %v, %v; want no entries and no error", entries, err)
			}
		})
	}
}

func TestCollectorRejectsIncompleteCargoFiles(t *testing.T) {
	for _, present := range []string{"Cargo.toml", "Cargo.lock"} {
		t.Run(present, func(t *testing.T) {
			root := t.TempDir()
			testutil.WriteTree(t, root, map[string]string{filepath.Join(cratePath, present): ""})

			c := New(t.TempDir())
			if err := c.Precheck(root); err == nil || !strings.Contains(err.Error(), "missing") {
				t.Fatalf("Precheck error = %v; want missing file error", err)
			}

			if _, err := c.Collect(root); err == nil || !strings.Contains(err.Error(), "missing") {
				t.Fatalf("Collect error = %v; want missing file error", err)
			}
		})
	}
}

func TestCollectorRejectsCargoFilesystemErrors(t *testing.T) {
	for _, name := range []string{"Cargo.toml", "Cargo.lock"} {
		for _, kind := range []string{"directory", "symlink loop", "dangling symlink"} {
			t.Run(name+"/"+kind, func(t *testing.T) {
				root := t.TempDir()
				testutil.WriteTree(t, root, map[string]string{filepath.Join(cratePath, "README.md"): "Placeholder"})
				path := filepath.Join(root, cratePath, name)

				var err error

				switch kind {
				case "directory":
					err = os.Mkdir(path, 0o755)
				case "dangling symlink":
					err = os.Symlink("missing", path)
				default:
					err = os.Symlink(name, path)
				}

				if err != nil {
					t.Fatal(err)
				}

				c := New(t.TempDir())
				if err := c.Precheck(root); err == nil {
					t.Fatal("expected Precheck filesystem error")
				}

				if _, err := c.Collect(root); err == nil {
					t.Fatal("expected Collect filesystem error")
				}
			})
		}
	}
}

func TestCollectorCollectHermetic(t *testing.T) {
	root := t.TempDir()
	cargoHome := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer/Cargo.toml": `[dependencies]
foo = "1"

[build-dependencies]
build-helper = "2"

[target.'cfg(target_os = "linux")'.dependencies]
linux-only = "3"

[dev-dependencies]
test-only = "4"
`,
		"cmd/racer/Cargo.lock": `version = 4

[[package]]
name = "foo"
version = "1.2.3"

[[package]]
name = "build-helper"
version = "2.0.1"

[[package]]
name = "linux-only"
version = "3.4.5"

[[package]]
name = "test-only"
version = "4.0.0"

[[package]]
name = "racer"
version = "0.1.0"
dependencies = [
 "build-helper",
 "foo",
 "linux-only",
 "test-only",
]
`,
	})

	for _, crate := range []string{"foo-1.2.3", "build-helper-2.0.1", "linux-only-3.4.5"} {
		testutil.WriteTree(t, cargoHome, map[string]string{
			"registry/src/index/" + crate + "/Cargo.toml.orig": "[package]\nlicense = \"MIT\"\n",
			"registry/src/index/" + crate + "/LICENSE":         testutil.MITLicense("Copyright (c) 2026 Example"),
		})
	}

	c := New(cargoHome)
	if err := c.Precheck(root); err != nil {
		t.Fatalf("Precheck: %v", err)
	}

	entries, err := c.Collect(root)
	if err != nil {
		t.Fatalf("Collect: %v", err)
	}

	if len(entries) != 3 {
		t.Fatalf("got %d entries, want 3", len(entries))
	}

	byDependency := make(map[string]notice.Entry, len(entries))
	for _, entry := range entries {
		byDependency[entry.Dependency] = entry
	}

	for _, dependency := range []string{"build-helper", "foo", "linux-only"} {
		if _, ok := byDependency[dependency]; !ok {
			t.Errorf("dependency %q not collected", dependency)
		}
	}

	if got := byDependency["foo"].License[0].Link; got != "https://docs.rs/crate/foo/1.2.3/source/LICENSE" {
		t.Errorf("license link = %q", got)
	}
}

func TestCollectorCollectsEveryCrateRoot(t *testing.T) {
	root := t.TempDir()
	cargoHome := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer/Cargo.toml": "[dependencies]\nshared = \"1\"\nonly-racer = \"1\"\n",
		"cmd/racer/Cargo.lock": `version = 4
[[package]]
name = "shared"
version = "1.0.0"
[[package]]
name = "only-racer"
version = "1.0.0"
[[package]]
name = "racer"
version = "0.1.0"
dependencies = ["only-racer", "shared"]
`,
		"cmd/racer-object/Cargo.toml": "[package]\nname = \"racer-object\"\n[workspace]\n[dependencies]\nshared = \"1\"\nskew = \"2\"\n",
		"cmd/racer-object/Cargo.lock": `version = 4
[[package]]
name = "shared"
version = "1.0.0"
[[package]]
name = "skew"
version = "2.0.0"
[[package]]
name = "racer-object"
version = "0.1.0"
dependencies = ["shared", "skew"]
`,
	})

	for _, crate := range []string{"shared-1.0.0", "only-racer-1.0.0", "skew-2.0.0"} {
		testutil.WriteTree(t, cargoHome, map[string]string{
			"registry/src/index/" + crate + "/Cargo.toml.orig": "[package]\nlicense = \"MIT\"\n",
			"registry/src/index/" + crate + "/LICENSE":         testutil.MITLicense("Copyright (c) 2026 Example"),
		})
	}

	c := New(cargoHome)
	if err := c.Precheck(root); err != nil {
		t.Fatalf("Precheck: %v", err)
	}

	entries, err := c.Collect(root)
	if err != nil {
		t.Fatalf("Collect: %v", err)
	}

	got := map[string]int{}
	for _, entry := range entries {
		got[entry.Dependency]++
	}

	want := map[string]int{"shared": 1, "only-racer": 1, "skew": 1}
	if len(got) != len(want) {
		t.Fatalf("entries = %v, want %v", got, want)
	}

	for name, count := range want {
		if got[name] != count {
			t.Errorf("%s collected %d times, want %d", name, got[name], count)
		}
	}
}

func TestCollectorAcceptsCrateSharedWithAnotherRoot(t *testing.T) {
	root := t.TempDir()
	cargoHome := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer/Cargo.toml": "[workspace]\nmembers = [\".\", \"wire\"]\n[dependencies]\nwire = { path = \"wire\" }\n",
		"cmd/racer/Cargo.lock": `version = 4
[[package]]
name = "codec"
version = "1.0.0"
[[package]]
name = "racer"
version = "0.1.0"
dependencies = ["wire"]
[[package]]
name = "wire"
version = "0.1.0"
dependencies = ["codec"]
`,
		"cmd/racer/wire/Cargo.toml":   "[package]\nname = \"wire\"\n[dependencies]\ncodec = \"1\"\n",
		"cmd/racer-object/Cargo.toml": "[package]\nname = \"racer-object\"\n[workspace]\n[dependencies]\nwire = { path = \"../racer/wire\" }\n",
		"cmd/racer-object/Cargo.lock": `version = 4
[[package]]
name = "codec"
version = "1.1.0"
[[package]]
name = "racer-object"
version = "0.1.0"
dependencies = ["wire"]
[[package]]
name = "wire"
version = "0.1.0"
dependencies = ["codec"]
`,
	})

	for _, crate := range []string{"codec-1.0.0", "codec-1.1.0"} {
		testutil.WriteTree(t, cargoHome, map[string]string{
			"registry/src/index/" + crate + "/Cargo.toml.orig": "[package]\nlicense = \"MIT\"\n",
			"registry/src/index/" + crate + "/LICENSE":         testutil.MITLicense("Copyright (c) 2026 Example"),
		})
	}

	c := New(cargoHome)
	if err := c.Precheck(root); err != nil {
		t.Fatalf("Precheck: %v", err)
	}

	entries, err := c.Collect(root)
	if err != nil {
		t.Fatalf("Collect: %v", err)
	}

	// The shared crate's dependency ships at each root's locked version.
	if len(entries) != 2 || entries[0].Dependency != "codec" || entries[1].Dependency != "codec" {
		t.Fatalf("entries = %#v", entries)
	}

	// A local dependency that no root declares is still rejected.
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer-object/Cargo.toml": "[package]\nname = \"racer-object\"\n[workspace]\n[dependencies]\nwire = { path = \"../racer/other\" }\n",
	})

	if _, err := c.Collect(root); err == nil || !strings.Contains(err.Error(), "must be a declared workspace member") {
		t.Fatalf("Collect error = %v; want undeclared local dependency", err)
	}
}

func TestCollectorRejectsIncompleteSecondCrateRoot(t *testing.T) {
	root := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{"cmd/racer-object/Cargo.toml": "[package]\nname = \"racer-object\"\n"})

	if err := New(t.TempDir()).Precheck(root); err == nil || !strings.Contains(err.Error(), "cmd/racer-object/Cargo.lock") {
		t.Fatalf("Precheck error = %v; want missing racer-object lock", err)
	}
}

func TestLockedDirectVersionsUsesQualifiedVersion(t *testing.T) {
	direct := map[string]dependency{"rand": {packageName: "rand"}}
	lock := `[[package]]
name = "rand"
version = "0.8.6"
[[package]]
name = "rand"
version = "0.9.2"
[[package]]
name = "racer"
version = "0.1.0"
dependencies = [
 "rand 0.8.6",
]
`

	versions, err := lockedDirectVersions(lock, direct)
	if err != nil {
		t.Fatalf("lockedDirectVersions: %v", err)
	}

	if versions["rand"] != "0.8.6" {
		t.Errorf("rand version = %q", versions["rand"])
	}
}

func TestDirectDependenciesResolvesPackageAlias(t *testing.T) {
	direct, err := directDependencies("[dependencies]\nrenamed = { package = \"actual-name\", version = \"1\" }\n")
	if err != nil {
		t.Fatalf("directDependencies: %v", err)
	}

	if got := direct["renamed"].packageName; got != "actual-name" {
		t.Errorf("package name = %q", got)
	}
}

func TestCollectorPrecheckAndCollectWithoutDependencies(t *testing.T) {
	root := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer/Cargo.toml": "[dependencies]\n",
		"cmd/racer/Cargo.lock": `version = 4

[[package]]
name = "racer"
version = "0.1.0"
`,
	})

	c := New(filepath.Join(t.TempDir(), "nonexistent-cache"))
	if err := c.Precheck(root); err != nil {
		t.Fatalf("Precheck: %v", err)
	}

	entries, err := c.Collect(root)
	if err != nil || len(entries) != 0 {
		t.Fatalf("Collect = %v, %v; want no entries and no error", entries, err)
	}
}

func TestCollectorPrecheckReportsMissingCache(t *testing.T) {
	root := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer/Cargo.toml": "[dependencies]\nfoo = \"1\"\n",
		"cmd/racer/Cargo.lock": `version = 4

[[package]]
name = "foo"
version = "1.2.3"

[[package]]
name = "racer"
version = "0.1.0"
dependencies = [
 "foo",
]
`,
	})

	err := New(filepath.Join(t.TempDir(), "nonexistent-cache")).Precheck(root)
	if err == nil || !strings.Contains(err.Error(), "cargo fetch") {
		t.Fatalf("Precheck error = %v", err)
	}
}

func TestCollectorRejectsDuplicateRegistrySources(t *testing.T) {
	root := t.TempDir()
	cargoHome := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer/Cargo.toml": "[dependencies]\nfoo = \"1\"\n",
		"cmd/racer/Cargo.lock": `version = 4

[[package]]
name = "foo"
version = "1.2.3"

[[package]]
name = "racer"
version = "0.1.0"
dependencies = [
 "foo",
]
`,
	})

	for _, registry := range []string{"first", "second"} {
		testutil.WriteTree(t, cargoHome, map[string]string{
			"registry/src/" + registry + "/foo-1.2.3/LICENSE": testutil.MITLicense("Copyright (c) 2026 Example"),
		})
	}

	_, err := New(cargoHome).Collect(root)
	if err == nil || !strings.Contains(err.Error(), "multiple registry source directories") {
		t.Fatalf("Collect error = %v", err)
	}
}

func TestCollectorCollectsMultipleLicenseFiles(t *testing.T) {
	root := t.TempDir()
	cargoHome := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer/Cargo.toml": "[dependencies]\nfoo = \"1\"\n",
		"cmd/racer/Cargo.lock": `version = 4

[[package]]
name = "foo"
version = "1.2.3"

[[package]]
name = "racer"
version = "0.1.0"
dependencies = [
 "foo",
]
`,
	})
	testutil.WriteTree(t, cargoHome, map[string]string{
		"registry/src/index/foo-1.2.3/LICENSE-APACHE": testutil.Apache2License(),
		"registry/src/index/foo-1.2.3/LICENSE-MIT":    testutil.MITLicense("Copyright (c) 2026 Example"),
	})

	entries, err := New(cargoHome).Collect(root)
	if err != nil {
		t.Fatalf("Collect: %v", err)
	}

	if len(entries) != 1 || len(entries[0].License) != 2 {
		t.Fatalf("entries = %#v", entries)
	}

	if entries[0].License[0].Name != "Apache License, Version 2.0" || entries[0].License[1].Name != "MIT License" {
		t.Fatalf("licenses = %#v", entries[0].License)
	}
}

func TestCollectorUsesDeclaredLicenseWithoutLicenseFile(t *testing.T) {
	root := t.TempDir()
	cargoHome := t.TempDir()
	testutil.WriteTree(t, root, map[string]string{
		"cmd/racer/Cargo.toml": "[dependencies]\nfoo = \"1\"\n",
		"cmd/racer/Cargo.lock": `version = 4

[[package]]
name = "foo"
version = "1.2.3"

[[package]]
name = "racer"
version = "0.1.0"
dependencies = [
 "foo",
]
`,
	})
	testutil.WriteTree(t, cargoHome, map[string]string{
		"registry/src/index/foo-1.2.3/Cargo.toml.orig": "[package]\nlicense = \"MIT OR Apache-2.0\"\n",
	})

	entries, err := New(cargoHome).Collect(root)
	if err != nil {
		t.Fatalf("Collect: %v", err)
	}

	if len(entries) != 1 || len(entries[0].License) != 2 {
		t.Fatalf("entries = %#v", entries)
	}

	if entries[0].License[0].Name != "MIT License" || entries[0].License[1].Name != "Apache License, Version 2.0" {
		t.Fatalf("licenses = %#v", entries[0].License)
	}
}
