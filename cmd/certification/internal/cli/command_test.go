// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import "testing"

func TestCommandSubcommands(t *testing.T) {
	t.Parallel()

	cmd := Command()

	want := map[string]bool{"apply": false, "export": false, "schema": false, "status": false, "manifests": false}
	for _, sub := range cmd.Commands() {
		if _, ok := want[sub.Name()]; ok {
			want[sub.Name()] = true
		}
	}

	for name, ok := range want {
		if !ok {
			t.Fatalf("missing subcommand %q", name)
		}
	}

	// Persistent kubeconfig flags must be wired on root certification command without conflicting with status -n.
	for _, flagName := range []string{"namespace", "kubeconfig", "context"} {
		if cmd.PersistentFlags().Lookup(flagName) == nil {
			t.Fatalf("missing persistent flag %q", flagName)
		}
	}

	statusCmd, _, err := cmd.Find([]string{"status"})
	if err != nil {
		t.Fatal(err)
	}

	if statusCmd.Flags().Lookup("namespace") != nil {
		t.Fatal("status command should inherit persistent --namespace instead of defining a conflicting local flag")
	}

	// Zero-arg subcommands must reject unexpected positional args.
	for _, args := range [][]string{
		{"schema", "extra"},
		{"status", "extra"},
		{"manifests", "init", "extra"},
		{"manifests", "render", "extra"},
	} {
		c := Command()
		c.SetArgs(args)

		if err := c.Execute(); err == nil {
			t.Fatalf("expected error for extra positional args on %v", args)
		}
	}
}
