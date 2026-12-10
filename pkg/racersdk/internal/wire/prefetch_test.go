// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package wire

import (
	"strings"
	"testing"
	"time"
)

func TestValidatePrefetchID(t *testing.T) {
	for _, id := range []string{"a", "epoch-17", "A.b_c-9", "...", ".a", strings.Repeat("x", 128)} {
		if err := ValidatePrefetchID(id); err != nil {
			t.Errorf("%q: %v", id, err)
		}
	}

	for _, id := range []string{"", ".", "..", "a/b", "a b", "a?b", "é", strings.Repeat("x", 129)} {
		if err := ValidatePrefetchID(id); err == nil {
			t.Errorf("%q accepted", id)
		}
	}
}

func TestPrefetchQueryEncode(t *testing.T) {
	if got := (PrefetchQuery{}).Encode(); got != "" {
		t.Fatal(got)
	}

	got := PrefetchQuery{Refs: "failed"}.Encode()
	if got != "refs=failed" {
		t.Fatal(got)
	}

	q, err := ParsePrefetchQuery(got)
	if err != nil || q != (PrefetchQuery{Refs: "failed"}) {
		t.Fatal(q, err)
	}
}

func TestParsePrefetchQueryRejects(t *testing.T) {
	for _, raw := range []string{
		"bogus=1", "wait=1s", "coverage=1", "cursor=0.0.1", "refs=some", "%zz", "refs=all&refs=failed",
	} {
		if _, err := ParsePrefetchQuery(raw); err == nil {
			t.Errorf("%q accepted", raw)
		}
	}

	if q, err := ParsePrefetchQuery("refs=all"); err != nil || q.Refs != "all" {
		t.Fatal(q, err)
	}
}

func TestParseRetryAfter(t *testing.T) {
	for value, want := range map[string]time.Duration{"": 0, "5": 5 * time.Second, " 60 ": time.Minute, "-1": 0, "1.5": 0, "soon": 0} {
		if got := ParseRetryAfter(value); got != want {
			t.Errorf("%q: %v, want %v", value, got, want)
		}
	}
}
