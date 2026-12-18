#!/usr/bin/env bash
# MPI roles are dispatched before the unchanged baseline result entrypoint.
case "${1:-}" in
  mpi-launcher)
    if [[ "$#" -ne 2 || ! "${2:-}" =~ ^[1-9][0-9]*$ ]]; then
      printf 'Usage: %s mpi-launcher <positive-gpu-count>\n' "$0" >&2
      exit 2
    fi
    ssh_auth_dir="${CERTIFICATION_MPI_SSH_AUTH_DIR:-/home/certification/.ssh}"
    ssh_port="${CERTIFICATION_MPI_SSH_PORT:-2222}"
    known_hosts="${CERTIFICATION_MPI_KNOWN_HOSTS:-/tmp/certification-known-hosts}"
    exec mpirun -np "${2}" --bind-to none --map-by slot \
      -x CERTIFICATION_PARAMETERS_JSON \
      -x CERTIFICATION_RESULTS_DIR \
      -mca plm_rsh_no_tree_spawn 1 \
      -mca plm_rsh_args "-p ${ssh_port} -l certification -i ${ssh_auth_dir}/id_rsa -o IdentitiesOnly=yes -o KexAlgorithms=curve25519-sha256 -o ConnectionAttempts=10 -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=${known_hosts}" \
      /bin/bash /scripts/gpu-full-node-mpi.sh mpi-rank
    ;;
  mpi-worker)
    if [[ "$#" -ne 1 ]]; then
      printf 'Usage: %s mpi-worker\n' "$0" >&2
      exit 2
    fi
    ssh_auth_dir="${CERTIFICATION_MPI_SSH_AUTH_DIR:-/home/certification/.ssh}"
    ssh_port="${CERTIFICATION_MPI_SSH_PORT:-2222}"
    runtime_dir=/tmp/certification-sshd
    install -d -m 0700 "${runtime_dir}"
    test -r "${ssh_auth_dir}/id_rsa"
    test -r "${ssh_auth_dir}/authorized_keys"
    cat > "${runtime_dir}/sshd_config" <<EOF
Port ${ssh_port}
ListenAddress 0.0.0.0
HostKey ${ssh_auth_dir}/id_rsa
PidFile ${runtime_dir}/sshd.pid
AuthorizedKeysFile ${ssh_auth_dir}/authorized_keys
KexAlgorithms curve25519-sha256
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
PermitRootLogin no
StrictModes no
AllowUsers certification
EOF
    exec /usr/sbin/sshd -D -e -f "${runtime_dir}/sshd_config"
    exit "$?"
    ;;
  mpi-rank)
    if [[ "$#" -ne 1 ]]; then
      printf 'Usage: %s mpi-rank\n' "$0" >&2
      exit 2
    fi
    exec nvidia-smi -i "${OMPI_COMM_WORLD_LOCAL_RANK}" --query-gpu=index,uuid,name,pci.bus_id,pstate,temperature.gpu --format=csv,noheader,nounits
    ;;
  mpi-*)
    printf 'Unsupported MPI role: %s\n' "$1" >&2
    exit 2
    ;;
esac

#!/usr/bin/env bash
set -uo pipefail

stage="${CERTIFICATION_STAGE_NAME:-}"
verdict=Pass
reason=Healthy
details=

emit_stage() {
  local status="$1"
  local event_reason="${2:-}"
  local message="${3:-}"

  printf 'CERTIFICATION_STAGE {"name":"%s","status":"%s","at_epoch":%s,"reason":"%s","message":"%s"}\n' \
    "${stage}" "${status}" "$(date +%s)" "${event_reason}" "${message}"
}

finish() {
  printf '%s' "${verdict}" > /results/verdict
  printf '%s' "${reason}" > /results/reason
  printf 'stage=%s verdict=%s reason=%s\n%s\n' \
    "${stage}" "${verdict}" "${reason}" "${details}" > /results/measurements.txt
  printf 'verdict=%s reason=%s stage=%s\n' "${verdict}" "${reason}" "${stage}" > /dev/termination-log

  if [[ "${verdict}" == Pass ]]; then
    emit_stage passed "${reason}" "${details//$'\n'/; }"
  else
    emit_stage failed "${reason}" "${details//$'\n'/; }"
  fi
}

validate_guards() {
  if [[ -z "${EXPECTED_GPU_PRODUCT_REGEX:-}" ||
        "${EXPECTED_GPU_PRODUCT_REGEX}" == *REPLACE_WITH_VERIFIED* ]]; then
    verdict=Fail
    reason=ProductGuardNotConfigured

    return 1
  fi

  if ! [[ "${EXPECTED_GPU_COUNT:-}" =~ ^[1-9][0-9]*$ ]]; then
    verdict=Fail
    reason=CountGuardNotConfigured

    return 1
  fi

  if ! command -v nvidia-smi >/dev/null 2>&1; then
    verdict=Fail
    reason=NvidiaSMIMissing

    return 1
  fi
}

query_visible_gpus() {
  local product_output gpu_output
  if ! product_output="$(nvidia-smi --query-gpu=name --format=csv,noheader)" ||
     ! gpu_output="$(
    nvidia-smi \
      --query-gpu=index,uuid,name,pci.bus_id,pstate,temperature.gpu,driver_version \
      --format=csv,noheader,nounits
  )"; then
    verdict=Fail
    reason=GPUQueryFailed
    details="nvidia-smi returned a nonzero exit status"
    return 1
  fi
  if [[ -z "${product_output}" || -z "${gpu_output}" ]]; then
    verdict=Inconclusive
    reason=GPUMeasurementsMissing
    return 1
  fi
  mapfile -t products <<< "${product_output}"
  mapfile -t gpu_rows <<< "${gpu_output}"
  details="$(printf '%s\n' "${gpu_rows[@]}")"

  if [[ "${#products[@]}" -ne "$1" || "${#gpu_rows[@]}" -ne "$1" ]]; then
    verdict=Fail
    reason=RuntimeGPUCountMismatch

    return 1
  fi

  local product
  for product in "${products[@]}"; do
    if ! grep -Eq "${EXPECTED_GPU_PRODUCT_REGEX}" <<<"${product}"; then
      verdict=Fail
      reason=GPUProductMismatch

      return 1
    fi
  done
}

if [[ -z "${stage}" ]]; then
  verdict=Inconclusive
  reason=StageNameRequired
  details="CERTIFICATION_STAGE_NAME is required; expected preflight, workload, or health-after"
  finish
  exit 2
fi

case "${stage}" in
preflight|workload|health-after) ;;
*)
  verdict=Inconclusive
  reason=StageNameInvalid
  details="CERTIFICATION_STAGE_NAME=${stage}; expected preflight, workload, or health-after"
  finish
  exit 2
  ;;
esac

emit_stage running

case "${stage}" in
preflight)
  if validate_guards; then
    if [[ "${OBSERVED_GPU_CAPACITY:-}" != "${EXPECTED_GPU_COUNT}" ]]; then
      verdict=Fail
      reason=NodeGPUCapacityMismatch
      details="expected=${EXPECTED_GPU_COUNT} observed-capacity=${OBSERVED_GPU_CAPACITY:-unset} observed-allocatable=${OBSERVED_GPU_ALLOCATABLE:-unset}"
    elif [[ "${OBSERVED_GPU_ALLOCATABLE:-}" != "${EXPECTED_GPU_COUNT}" ]]; then
      verdict=Fail
      reason=NodeGPUAllocatableMismatch
      details="expected=${EXPECTED_GPU_COUNT} observed-capacity=${OBSERVED_GPU_CAPACITY:-unset} observed-allocatable=${OBSERVED_GPU_ALLOCATABLE:-unset}"
    else
      query_visible_gpus "${EXPECTED_GPU_COUNT}" || true
      if [[ "${verdict}" == Pass ]]; then
        reason=NodeInventoryHealthy
        details="expected=${EXPECTED_GPU_COUNT} observed-capacity=${OBSERVED_GPU_CAPACITY} observed-allocatable=${OBSERVED_GPU_ALLOCATABLE}"$'\n'"${details}"
      fi
    fi
  fi
  ;;
workload)
  if validate_guards; then
    query_visible_gpus "${EXPECTED_GPU_COUNT}" || true
  fi

  if [[ "${verdict}" == Pass ]]; then
    pids=()
    for ((index = 0; index < EXPECTED_GPU_COUNT; index++)); do
      nvidia-smi -i "${index}" \
        --query-gpu=index,uuid,name,pci.bus_id,pstate,temperature.gpu \
        --format=csv,noheader,nounits > "/results/gpu-${index}.txt" &
      pids+=("$!")
    done

    for pid in "${pids[@]}"; do
      if ! wait "${pid}"; then
        verdict=Fail
        reason=ParallelGPUHealthQueryFailed
      fi
    done
    for ((index = 0; index < EXPECTED_GPU_COUNT; index++)); do
      if [[ ! -s "/results/gpu-${index}.txt" ]]; then
        if [[ "${verdict}" == Pass ]]; then
          verdict=Inconclusive
          reason=GPUMeasurementsMissing
        fi
      else
        details+=$'\n'"device_index=${index} $(<"/results/gpu-${index}.txt")"
      fi
    done
  fi

  if [[ "${verdict}" == Pass ]]; then
    reason=FullNodeWorkloadPassed
  fi
  ;;
health-after)
  if validate_guards; then
    query_visible_gpus "${EXPECTED_GPU_COUNT}" || true
  fi

  if [[ "${verdict}" == Pass ]]; then
    reason=FinalHealthPassed
  fi
  ;;
esac

finish

case "${verdict}" in
Pass) exit 0 ;;
Fail) exit 1 ;;
Inconclusive) exit 2 ;;
*) exit 2 ;;
esac
