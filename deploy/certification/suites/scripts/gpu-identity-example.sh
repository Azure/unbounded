#!/usr/bin/env bash
set -uo pipefail

# This public example verifies only GPU identity and count. Replace it with
# an organization-reviewed diagnostic before using Unbounded Certification for
# hardware qualification.
verdict=Pass
reason=ExampleCheckPassed
details=

if [[ -z "${EXPECTED_GPU_PRODUCT_REGEX:-}" ||
      "${EXPECTED_GPU_PRODUCT_REGEX}" == *REPLACE_WITH_VERIFIED* ]]; then
  verdict=Fail
  reason=ProductGuardNotConfigured
elif ! [[ "${EXPECTED_GPU_COUNT:-}" =~ ^[1-9][0-9]*$ ]]; then
  verdict=Fail
  reason=CountGuardNotConfigured
elif ! command -v nvidia-smi >/dev/null 2>&1; then
  verdict=Fail
  reason=NvidiaSMIMissing
elif ! product_output="$(nvidia-smi --query-gpu=name --format=csv,noheader)"; then
  verdict=Fail
  reason=GPUIdentityQueryFailed
else
  mapfile -t products <<< "${product_output}"
  details="$(printf '%s\n' "${products[@]}")"

  if [[ "${#products[@]}" -ne "${EXPECTED_GPU_COUNT}" ]]; then
    verdict=Fail
    reason=GPUCountMismatch
  else
    for product in "${products[@]}"; do
      if ! grep -Eq "${EXPECTED_GPU_PRODUCT_REGEX}" <<<"${product}"; then
        verdict=Fail
        reason=GPUProductMismatch
        break
      fi
    done

    if [[ "${verdict}" == Pass ]]; then
      if ! details="$(nvidia-smi --query-gpu=uuid,pci.bus_id,name --format=csv,noheader)"; then
        verdict=Fail
        reason=GPUIdentityQueryFailed
      elif [[ -z "${details}" ]]; then
        verdict=Inconclusive
        reason=GPUMeasurementsMissing
      fi
    fi
  fi
fi

printf '%s' "${verdict}" > /results/verdict
printf '%s' "${reason}" > /results/reason
printf 'verdict=%s reason=%s\n%s\n' "${verdict}" "${reason}" "${details}" > /results/measurements.txt
printf 'verdict=%s reason=%s\n' "${verdict}" "${reason}" > /dev/termination-log
printf 'CERTIFICATION_EXAMPLE verdict=%s reason=%s\n%s\n' \
  "${verdict}" "${reason}" "${details}"

case "${verdict}" in
Pass) exit 0 ;;
Fail) exit 1 ;;
Inconclusive) exit 2 ;;
*) exit 2 ;;
esac
