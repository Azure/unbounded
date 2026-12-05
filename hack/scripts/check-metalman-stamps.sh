#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
#
# Checks that a metalman binary carries the values the Makefile stamps into it
# with -X linker flags: the version, commit and build time, and the default
# netboot image and bootstrap artifacts reference. Go silently ignores an -X
# flag that names a package the binary doesn't contain, so moving a package
# can drop a stamp without any build error. `make metalman-stamp-check` builds
# metalman with marker values and runs this script.
#
# Usage: check-metalman-stamps.sh BINARY VERSION GIT_COMMIT BUILD_TIME NETBOOT_IMAGE BOOTSTRAP_ARTIFACTS_REF
set -euo pipefail

if (($# != 6)); then
  echo "usage: $0 BINARY VERSION GIT_COMMIT BUILD_TIME NETBOOT_IMAGE BOOTSTRAP_ARTIFACTS_REF" >&2
  exit 2
fi

binary=$1
version_output=$("$binary" version)
help_output=$("$binary" serve-pxe --help)
status=0

# expect DESCRIPTION OUTPUT WANT fails the check when OUTPUT lacks WANT.
expect() {
  if ! grep -qF -- "$3" <<<"$2"; then
    echo "metalman $1 is not stamped: want '$3' in:" >&2
    echo "$2" >&2
    status=1
  fi
}

expect version "$version_output" "$2"
expect commit "$version_output" "commit: $3"
expect "build time" "$version_output" "built: $4"
expect "default netboot image" "$help_output" "(default \"$5\")"
expect "default bootstrap artifacts reference" "$help_output" "(default \"$6\")"

if ((status == 0)); then
  echo "metalman stamps OK: version, commit, build time, netboot image and bootstrap artifacts reference"
fi

exit "$status"
