// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"crypto/sha256"
	"encoding/hex"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

func TestNoInternalNaming(t *testing.T) {
	t.Parallel()

	repoRoot := filepath.Join("..", "..", "..", "..")

	structuralPatterns := []struct {
		label string
		re    *regexp.Regexp
	}{
		{label: "internal GPU node hostname (gpu-NN-NN)", re: regexp.MustCompile(`\bgpu-\d{2}-\d{2}\b`)},
		{label: "internal GB200 node hostname", re: regexp.MustCompile(`\bgb200[0-9a-f]{4,}\b`)},
		{label: "internal spark node hostname", re: regexp.MustCompile(`\bspark-[0-9a-f]{4}\b`)},
		{label: "CGNAT/cluster-internal IPv4 (RFC 6598)", re: regexp.MustCompile(`\b100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d{1,3}\.\d{1,3}\b`)},
		{label: "private cluster IPv4", re: regexp.MustCompile(`\b10\.150\.\d{1,3}\.\d{1,3}\b`)},
	}

	bannedTokenHashes := map[string]struct{}{
		"e29bc464514dba3b": {},
		"99abab98588ad962": {},
		"4b5f6927a3c41ffd": {},
		"8259572c4008ebb9": {},
		"189b50a9eaccf97b": {},
		"8348e0915fc78ec2": {},
		"59719e65a648bd46": {},
		"d41ebd9f02722fc8": {},
		"02e4eee9cd843c67": {},
		"c10ef8fac87cdf0c": {},
		"ec5d932a9fd53ebe": {},
	}
	tokenRe := regexp.MustCompile(`[A-Za-z0-9]+(?:-[A-Za-z0-9]+)*`)

	var violations []string

	scanRoots := []string{
		filepath.Join(repoRoot, "api", "certification"),
		filepath.Join(repoRoot, "cmd", "certification"),
		filepath.Join(repoRoot, "deploy", "certification"),
		filepath.Join(repoRoot, "images", "certification"),
	}

	var err error
	for _, scanRoot := range scanRoots {
		if err = filepath.WalkDir(scanRoot, func(path string, entry fs.DirEntry, walkErr error) error {
			if walkErr != nil {
				return walkErr
			}

			if entry.IsDir() {
				switch entry.Name() {
				case ".git", "bin", "vendor", "node_modules", "tmp", "rendered":
					return filepath.SkipDir
				}

				return nil
			}

			data, err := os.ReadFile(path)
			if err != nil {
				return err
			}

			if isBinaryContent(data) {
				return nil
			}

			rel, err := filepath.Rel(repoRoot, path)
			if err != nil {
				rel = path
			}

			lines := strings.Split(string(data), "\n")
			for lineIdx, line := range lines {
				for _, pat := range structuralPatterns {
					if match := pat.re.FindString(line); match != "" {
						violations = append(violations, rel+":"+itoa(lineIdx+1)+": "+pat.label+" ("+match+")")
					}
				}

				for _, tok := range tokenRe.FindAllString(line, -1) {
					lower := strings.ToLower(tok)
					if _, banned := bannedTokenHashes[shortSHA256(lower)]; banned {
						violations = append(violations, rel+":"+itoa(lineIdx+1)+": banned internal identifier ("+tok+")")
						continue
					}

					if strings.Contains(lower, "-") {
						for _, seg := range strings.Split(lower, "-") {
							if _, banned := bannedTokenHashes[shortSHA256(seg)]; banned {
								violations = append(violations, rel+":"+itoa(lineIdx+1)+": banned internal identifier segment in ("+tok+")")
								break
							}
						}
					}
				}
			}

			return nil
		}); err != nil {
			break
		}
	}

	if err != nil {
		t.Fatalf("walk repository: %v", err)
	}

	if len(violations) > 0 {
		t.Fatalf("found %d internal naming violation(s)  -  use generic names (e.g. worker-0, gpu-certification, high-priority, 127.0.0.1):\n%s",
			len(violations), strings.Join(violations, "\n"))
	}
}

func shortSHA256(s string) string {
	sum := sha256.Sum256([]byte(s))
	return hex.EncodeToString(sum[:8])
}

func isBinaryContent(data []byte) bool {
	limit := len(data)
	if limit > 8000 {
		limit = 8000
	}

	for _, b := range data[:limit] {
		if b == 0 {
			return true
		}
	}

	return false
}

func itoa(n int) string {
	if n == 0 {
		return "0"
	}

	var buf [20]byte

	i := len(buf)
	for n > 0 {
		i--
		buf[i] = byte('0' + n%10)
		n /= 10
	}

	return string(buf[i:])
}
