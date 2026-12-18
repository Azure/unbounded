#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

# Pure bash + perl-base (zero python3 dependency) so this script runs out of
# the box in stock nvcr.io/nvidia/cloud-native/dcgm containers.
RESULTS_DIR="${CERTIFICATION_RESULTS_DIR:-/results}"
mkdir -p "${RESULTS_DIR}/artifacts"

DCGM_HOST="${DCGM_HOST:-127.0.0.1:5555}"
POWER_DUR="${DCGM_TARGETED_POWER_DURATION:-1200s}"
STRESS_DUR="${DCGM_TARGETED_STRESS_DURATION:-1200s}"
EXPECTED_RAW="${EXPECTED_GPU_COUNT:-0}"

write_result() {
  local verdict="$1" reason="$2" meas_json="$3" code="$4"
  printf '%s' "$verdict" > "${RESULTS_DIR}/verdict"
  printf '%s' "$reason" > "${RESULTS_DIR}/reason"
  printf '%s' "$meas_json" > "${RESULTS_DIR}/measurements.json"
  exit "$code"
}

json_escape() {
  perl -e '
    my $s = $ARGV[0];
    $s =~ s/\\/\\\\/g; $s =~ s/"/\\"/g;
    $s =~ s/\n/\\n/g;  $s =~ s/\r/\\r/g; $s =~ s/\t/\\t/g;
    $s =~ s/([\x00-\x1f])/sprintf("\\u%04x", ord($1))/ge;
    print $s;
  ' "$1"
}

inconclusive() {
  local reason="$1" msg="$2"
  local esc
  esc="$(json_escape "$msg")"
  write_result "Inconclusive" "$reason" \
    "{\"coveredDevices\":[],\"coveredGPUCount\":0,\"diagnosticSuite\":\"4\",\"error\":\"${esc}\",\"observedGPUCount\":0,\"scriptResult\":\"Inconclusive\",\"testCount\":0,\"visibleDevices\":[]}" 2
}

if [[ ! "$EXPECTED_RAW" =~ ^[0-9]+$ ]]; then
  inconclusive "InvalidConfiguration" "EXPECTED_GPU_COUNT must be a nonnegative integer"
fi
EXPECTED="$EXPECTED_RAW"

if [[ "$EXPECTED" -eq 0 ]] && command -v nvidia-smi >/dev/null 2>&1; then
  EXPECTED="$(nvidia-smi --query-gpu=index --format=csv,noheader,nounits 2>/dev/null | grep -cE '^[[:space:]]*[0-9]+[[:space:]]*$' || echo 0)"
fi
if [[ "$EXPECTED" -lt 1 ]]; then
  inconclusive "NVIDIAInventoryUnavailable" "unable to determine positive GPU count"
fi
if ! command -v dcgmi >/dev/null 2>&1; then
  inconclusive "DCGMIUnavailable" "dcgmi is unavailable"
fi

TMP_DIR="$(mktemp -d)"
PID_FILE="${TMP_DIR}/nv-hostengine.pid"
DIAG_OUT="${TMP_DIR}/dcgm-diag.json"
DIAG_ERR="${TMP_DIR}/dcgm-diag.err"
DIAG_PID=""

kill_hostengine() {
  if [[ -f "$PID_FILE" ]]; then
    local pid
    pid="$(tr -d '[:space:]' < "$PID_FILE" 2>/dev/null || true)"
    if [[ "$pid" =~ ^[0-9]+$ ]]; then
      kill -TERM "$pid" 2>/dev/null || true
    fi
    rm -f "$PID_FILE"
  fi
}

cleanup() {
  if [[ -n "$DIAG_PID" ]] && kill -0 "$DIAG_PID" 2>/dev/null; then
    kill -TERM "$DIAG_PID" 2>/dev/null || true
    sleep 1
    kill -KILL "$DIAG_PID" 2>/dev/null || true
  fi
  kill_hostengine
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
trap 'exit 129' HUP

probe_dcgm() {
  timeout "$2" dcgmi discovery --host "$1" -l >/dev/null 2>&1
}

READY=0
for cand in "$DCGM_HOST" "127.0.0.1:5555"; do
  if probe_dcgm "$cand" 5; then
    DCGM_HOST="$cand"
    READY=1
    break
  fi
done

if [[ "$READY" -eq 0 ]] && command -v nv-hostengine >/dev/null 2>&1; then
  for port in 5555 5556 5557; do
    kill_hostengine
    if ! nv-hostengine -p "$port" -f "${TMP_DIR}/nv-hostengine.log" --pid "$PID_FILE" >/dev/null 2>&1; then
      continue
    fi
    for _ in $(seq 1 10); do
      if probe_dcgm "127.0.0.1:${port}" 3; then
        DCGM_HOST="127.0.0.1:${port}"
        READY=1
        break
      fi
      sleep 1
    done
    if [[ "$READY" -eq 1 ]]; then
      break
    fi
    kill_hostengine
  done
fi

if [[ "$READY" -eq 0 ]]; then
  inconclusive "DCGMHostUnavailable" "unable to reach DCGM hostengine"
fi

set +e
dcgmi diag --host "$DCGM_HOST" --run 4 --json --verbose \
  -p "targeted_power.test_duration=${POWER_DUR}" \
  -p "targeted_stress.test_duration=${STRESS_DUR}" \
  -p "nvbandwidth.is_allowed=true" >"$DIAG_OUT" 2>"$DIAG_ERR" &
DIAG_PID="$!"
wait "$DIAG_PID"
PROC_RC="$?"
DIAG_PID=""
set -e

cp "$DIAG_OUT" "${RESULTS_DIR}/artifacts/dcgm-level4.json" 2>/dev/null || true

# Parse DCGM JSON diagnostic payload using core perl-base (no JSON::PP needed).
exec perl -e '
  use strict;
  use warnings;

  my ($results_dir, $diag_out, $diag_err, $expected, $proc_rc) = @ARGV;
  $expected = int($expected);
  $proc_rc  = int($proc_rc);

  sub slurp {
    my ($p) = @_;
    open my $fh, "<", $p or return "";
    local $/;
    my $d = <$fh>;
    close $fh;
    return defined($d) ? $d : "";
  }

  sub jstr {
    my ($s) = @_;
    $s = "" unless defined $s;
    $s =~ s/\\/\\\\/g; $s =~ s/"/\\"/g;
    $s =~ s/\n/\\n/g;  $s =~ s/\r/\\r/g; $s =~ s/\t/\\t/g;
    $s =~ s/([\x00-\x1f])/sprintf("\\u%04x", ord($1))/ge;
    return qq("$s");
  }

  sub jarr_str {
    my ($arr) = @_;
    return "[" . join(",", map { jstr($_) } @$arr) . "]";
  }

  sub finish {
    my ($verdict, $reason, $meas_kv, $code) = @_;
    $meas_kv->{scriptResult} = jstr($verdict);
    my $json = "{" . join(",", map { jstr($_) . ":" . $meas_kv->{$_} } sort keys %$meas_kv) . "}";
    for my $pair (["verdict", $verdict], ["reason", $reason], ["measurements.json", $json]) {
      open my $fh, ">", "$results_dir/$pair->[0]" or die "write $pair->[0]: $!";
      print {$fh} $pair->[1];
      close $fh;
    }
    exit $code;
  }

  # Minimal RFC 8259 recursive-descent JSON parser in core perl-base.
  my ($buf, $pos, $len);
  sub skip_ws { $pos++ while $pos < $len && substr($buf, $pos, 1) =~ /[ \t\r\n]/; }
  sub parse_val {
    skip_ws();
    die "unexpected EOF" if $pos >= $len;
    my $c = substr($buf, $pos, 1);
    return parse_obj() if $c eq "{";
    return parse_arr() if $c eq "[";
    return parse_str() if $c eq qq(");
    if (substr($buf, $pos) =~ /\G(true|false|null)/gc) {
      $pos += length($1);
      return $1 eq "true" ? 1 : $1 eq "false" ? 0 : undef;
    }
    if (substr($buf, $pos) =~ /\G(-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?)/gc) {
      $pos += length($1);
      return 0 + $1;
    }
    die "unexpected char $c at $pos";
  }
  sub parse_str {
    $pos++; # opening quote
    my $out = "";
    while ($pos < $len) {
      my $c = substr($buf, $pos++, 1);
      return $out if $c eq qq(");
      if ($c eq "\\") {
        die "unterminated escape" if $pos >= $len;
        my $e = substr($buf, $pos++, 1);
        if    ($e eq "n") { $out .= "\n"; }
        elsif ($e eq "r") { $out .= "\r"; }
        elsif ($e eq "t") { $out .= "\t"; }
        elsif ($e eq "b") { $out .= "\b"; }
        elsif ($e eq "f") { $out .= "\f"; }
        elsif ($e eq "u") {
          my $hex = substr($buf, $pos, 4);
          $pos += 4;
          $out .= chr(hex($hex));
        } else { $out .= $e; }
      } else {
        $out .= $c;
      }
    }
    die "unterminated string";
  }
  sub parse_arr {
    $pos++; # [
    my @a;
    skip_ws();
    if ($pos < $len && substr($buf, $pos, 1) eq "]") { $pos++; return \@a; }
    while (1) {
      push @a, parse_val();
      skip_ws();
      die "expected , or ]" if $pos >= $len;
      my $c = substr($buf, $pos++, 1);
      return \@a if $c eq "]";
      die "expected ," unless $c eq ",";
    }
  }
  sub parse_obj {
    $pos++; # {
    my %h;
    skip_ws();
    if ($pos < $len && substr($buf, $pos, 1) eq "}") { $pos++; return \%h; }
    while (1) {
      skip_ws();
      die "expected string key" unless $pos < $len && substr($buf, $pos, 1) eq qq(");
      my $k = parse_str();
      skip_ws();
      die "expected :" unless $pos < $len && substr($buf, $pos++, 1) eq ":";
      $h{$k} = parse_val();
      skip_ws();
      die "expected , or }" if $pos >= $len;
      my $c = substr($buf, $pos++, 1);
      return \%h if $c eq "}";
      die "expected ," unless $c eq ",";
    }
  }

  my @visible = map { "gpu-index-$_" } (0 .. $expected - 1);
  my $raw = slurp($diag_out);
  $raw =~ s/^\s+|\s+$//g;
  if ($raw eq "") {
    my $err = slurp($diag_err);
    $err =~ s/^\s+|\s+$//g;
    $err = substr($err, 0, 512);
    finish("Inconclusive", "DCGMOutputEmpty", {
      coveredDevices => "[]", coveredGPUCount => 0, dcgmiExitCode => $proc_rc,
      diagnosticSuite => jstr("4"), observedGPUCount => $expected,
      stderr => jstr($err), testCount => 0, visibleDevices => jarr_str(\@visible),
    }, 2);
  }

  $buf = $raw; $pos = 0; $len = length($buf);
  my $payload = eval { parse_val() };
  if ($@ || ref($payload) ne "HASH") {
    my $e = $@ ? "$@" : "expected JSON object";
    $e =~ s/\s+$//;
    finish("Inconclusive", "DCGMOutputInvalidJSON", {
      coveredDevices => "[]", coveredGPUCount => 0, diagnosticSuite => jstr("4"),
      error => jstr($e), observedGPUCount => $expected,
      testCount => 0, visibleDevices => jarr_str(\@visible),
    }, 2);
  }

  my $root = $payload->{"DCGM Diagnostic"} || $payload->{"DCGM GPU Diagnostic"} || $payload;
  my $cats = (ref($root) eq "HASH" && ref($root->{test_categories}) eq "ARRAY") ? $root->{test_categories} : [];
  my (%covered, %failed, $test_count);
  $test_count = 0;

  my $add_gpu = sub {
    my ($v) = @_;
    return unless defined $v;
    if ($v =~ /^\s*(\d+)\s*$/) { $covered{int($1)} = 1; }
  };

  if (ref($payload->{entity_groups}) eq "ARRAY") {
    for my $g (@{$payload->{entity_groups}}) {
      next unless ref($g) eq "HASH" && ($g->{entity_group} // "") eq "GPU";
      next unless ref($g->{entities}) eq "ARRAY";
      for my $ent (@{$g->{entities}}) {
        $add_gpu->($ent->{entity_id}) if ref($ent) eq "HASH";
      }
    }
  }

  for my $cat (@$cats) {
    next unless ref($cat) eq "HASH" && ref($cat->{tests}) eq "ARRAY";
    for my $t (@{$cat->{tests}}) {
      next unless ref($t) eq "HASH";
      my $name = defined($t->{name}) ? "$t->{name}" : "unknown";
      $test_count++;
      if (ref($t->{test_summary}) eq "HASH" && lc($t->{test_summary}{status} // "") eq "fail") {
        $failed{$name} = 1;
      }
      if (ref($t->{results}) eq "ARRAY") {
        for my $entry (@{$t->{results}}) {
          next unless ref($entry) eq "HASH";
          $add_gpu->($entry->{entity_id}) if ($entry->{entity_group} // "") eq "GPU";
          my $gids = $entry->{gpu_ids};
          if (ref($gids) eq "ARRAY") {
            $add_gpu->($_) for @$gids;
          } elsif (defined $gids) {
            $add_gpu->($_) for split /,/, "$gids";
          }
          if (lc($entry->{status} // "") eq "fail") {
            $failed{$name} = 1;
          }
        }
      }
    }
  }

  my @cov_devs = map { "gpu-index-$_" } grep { $_ >= 0 && $_ < $expected } sort { $a <=> $b } keys %covered;
  my $cov_cnt  = scalar(@cov_devs);
  my $fail_cnt = scalar(keys %failed);
  my %meas = (
    coveredDevices   => jarr_str(\@cov_devs),
    coveredGPUCount  => $cov_cnt,
    dcgmiExitCode    => $proc_rc,
    diagnosticSuite  => jstr("4"),
    failedTestCount  => $fail_cnt,
    observedGPUCount => $expected,
    testCount        => $test_count,
    visibleDevices   => jarr_str(\@visible),
  );

  if ($test_count == 0) {
    finish("Inconclusive", "DCGMNoTestsReported", \%meas, 2);
  }
  if ($fail_cnt > 0 || $proc_rc != 0) {
    finish("Fail", "DCGMDiagnosticFailed", \%meas, 1);
  }
  if ($cov_cnt < $expected) {
    finish("Inconclusive", "DCGMIncompleteGPUCoverage", \%meas, 2);
  }
  finish("Pass", "DCGMLevel4Passed", \%meas, 0);
' "$RESULTS_DIR" "$DIAG_OUT" "$DIAG_ERR" "$EXPECTED" "$PROC_RC"
