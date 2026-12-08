// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package rootfs

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"time"

	"github.com/Azure/unbounded/internal/agentartifacts"
	"github.com/Azure/unbounded/pkg/agent/artifactsource"
	"github.com/Azure/unbounded/pkg/agent/bootstrapartifacts"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/phases"
)

type downloadACRProvider struct {
	log       *slog.Logger
	goalState *goalstates.RootFS
}

// DownloadACRProvider returns a task that downloads the stock ACR credential
// provider binary into the node stack's binary directory. It is verified
// against the SHA256 pinned in agentartifacts for the architecture, so a
// mirrored or tampered artifact is rejected. A binary already in place is kept
// only when it has the pinned hash, so a partial download or a change to the
// pinned release is repaired. The download lands under a temporary name and
// replaces the binary only after its hash matches.
func DownloadACRProvider(log *slog.Logger, goalState *goalstates.RootFS) phases.Task {
	return &downloadACRProvider{log: log, goalState: goalState}
}

func (d *downloadACRProvider) Name() string { return "download-acr-provider" }

func (d *downloadACRProvider) Do(ctx context.Context) error {
	destDir := d.goalState.Root().Path(goalstates.RegistryAuthProviderBinDir)

	if err := os.MkdirAll(destDir, 0o755); err != nil {
		return fmt.Errorf("create %s: %w", destDir, err)
	}

	target := filepath.Join(destDir, goalstates.RegistryAuthProviderName)
	arch := d.goalState.HostArch

	expectedHash, err := agentartifacts.ACRProviderSHA256For(arch)
	if err != nil {
		return fmt.Errorf("resolve ACR provider hash: %w", err)
	}

	source := acrProviderDownloadSource(d.goalState)
	if source != nil && source.Version != "" &&
		bootstrapartifacts.StripLeadingV(source.Version) != bootstrapartifacts.StripLeadingV(agentartifacts.ACRProviderVersion) {
		return fmt.Errorf("the download source provides ACR credential provider v%s, but this agent verifies only %s",
			bootstrapartifacts.StripLeadingV(source.Version), agentartifacts.ACRProviderVersion)
	}

	if current, err := fileSHA256(target); err == nil && current == expectedHash {
		return nil
	} else if err != nil && !os.IsNotExist(err) {
		return fmt.Errorf("hash %s: %w", target, err)
	}

	binaryURL, err := acrProviderBinaryURL(source, arch)
	if err != nil {
		return fmt.Errorf("resolve ACR provider download source: %w", err)
	}

	logger := d.log.With("binary", goalstates.RegistryAuthProviderName)
	logger.Info("downloading ACR credential provider")

	start := time.Now()
	staged := filepath.Join(destDir, "."+goalstates.RegistryAuthProviderName+".download")

	if err := binaryURL.DownloadWithSHA256Verification(ctx, expectedHash, staged, 0o755); err != nil {
		logger.Error("download failed", "error", err)
		return fmt.Errorf("download ACR credential provider %q: %w", target, err)
	}

	if err := os.Rename(staged, target); err != nil {
		return fmt.Errorf("install ACR credential provider %q: %w", target, err)
	}

	logger.Info("downloaded ACR credential provider", "duration", time.Since(start))

	return nil
}

// fileSHA256 returns the hex SHA256 of the file at path.
func fileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close() //nolint:errcheck // read-only file

	return readerSHA256(f)
}

// readerSHA256 returns the hex SHA256 of everything r yields.
func readerSHA256(r io.Reader) (string, error) {
	h := sha256.New()
	if _, err := io.Copy(h, r); err != nil {
		return "", err
	}

	return hex.EncodeToString(h.Sum(nil)), nil
}

// acrProviderBinaryURL parses the resolved ACR provider download URL into an
// artifact source.
func acrProviderBinaryURL(source *goalstates.DownloadSource, arch string) (artifactsource.Source, error) {
	url := agentartifacts.ACRProviderBinary(source, arch)

	return artifactsource.Parse(url)
}
