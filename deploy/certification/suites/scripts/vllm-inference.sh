#!/usr/bin/env bash
set -Eeuo pipefail
umask 077

if [[ $# == 1 && $1 == --describe ]]; then
  printf '%s\n' \
    'vllm-inference: source-pinned, single-node vLLM serving qualification with live GPU telemetry.' \
    'Required inputs: MODEL_ID, MODEL_REVISION, SERVED_MODEL_NAME, SERVER_ARGS_JSON, MODEL_CACHE_ROOT,' \
    'STARTUP_TIMEOUT_SECONDS, REQUEST_TIMEOUT_SECONDS, EXPECTED_GPU_COUNT, MINIMUM_FREE_BYTES,' \
    'CONCURRENT_REQUESTS, PROMPT, EXPECTED_SUBSTRING, MAX_TOKENS, LONG_CONTEXT_WORDS.' \
    'The model cache is node-local and persistent; no PVC or cluster storage driver is required.' \
    'The test verifies immutable model selection, readiness, model listing, all assigned GPUs active,' \
    'streaming TTFT, request latency and throughput, bounded concurrency, long-context admission,' \
    'GPU memory/utilization, and clean server shutdown. Performance values are measurements only.' \
    'Outputs: verdict, reason, measurements.txt, server.log, request.json, and response.json.'
  exit 0
fi

if (( $# != 0 )); then
  printf '%s' Inconclusive > "${CERTIFICATION_RESULTS_DIR:-/results}/verdict"
  printf '%s' InvalidArguments > "${CERTIFICATION_RESULTS_DIR:-/results}/reason"
  printf '%s\n' '{"error":"arguments are not accepted"}' > "${CERTIFICATION_RESULTS_DIR:-/results}/measurements.txt"
  exit 2
fi

python3 - <<'PY'
import json
import math
import os
import pathlib
import re
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.request


class Inconclusive(Exception):
    pass


class Failure(Exception):
    pass


results = pathlib.Path(os.environ.get("CERTIFICATION_RESULTS_DIR", "/results"))
results.mkdir(parents=True, exist_ok=True)
server_log_path = results / "server.log"
server = None
live_metrics = {
    "gpuMemoryUsed",
    "modelLoadSeconds",
    "outputTokensPerSecond",
    "peakGpuUtilization",
}
published_live_metrics = set()


def required(name):
    value = os.environ.get(name)
    if value is None or value == "":
        raise Inconclusive(f"missing required input {name}")
    return value


def positive_int(name):
    value = required(name)
    if not re.fullmatch(r"[1-9][0-9]*", value):
        raise Inconclusive(f"{name} must be a positive integer")
    return int(value)


def write_result(verdict, reason, measurements):
    (results / "verdict").write_text(verdict, encoding="utf-8")
    (results / "reason").write_text(reason, encoding="utf-8")
    (results / "measurements.txt").write_text(
        json.dumps(measurements, sort_keys=True, separators=(",", ":"), allow_nan=False) + "\n",
        encoding="utf-8",
    )


def request_json(path, payload=None, timeout=30):
    data = None
    headers = {"Accept": "application/json"}
    if payload is not None:
        data = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode()
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request("http://127.0.0.1:8000" + path, data=data, headers=headers)
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.load(response)


def gpu_snapshot(include_processes):
    try:
        import pynvml
    except ImportError as error:
        raise Inconclusive("NVML Python bindings are unavailable") from error

    initialized = False
    try:
        pynvml.nvmlInit()
        initialized = True
        count = pynvml.nvmlDeviceGetCount()
        if count == 0:
            raise Inconclusive("NVML returned no GPUs")
        rows = []
        for index in range(count):
            handle = pynvml.nvmlDeviceGetHandleByIndex(index)
            memory = pynvml.nvmlDeviceGetMemoryInfo(handle)
            utilization = pynvml.nvmlDeviceGetUtilizationRates(handle)
            process_count = 0
            if include_processes:
                process_count = len(pynvml.nvmlDeviceGetComputeRunningProcesses(handle))
            rows.append(
                {
                    "index": index,
                    "memory_used_bytes": int(memory.used),
                    "utilization": float(utilization.gpu),
                    "process_count": process_count,
                }
            )
        return rows
    except Inconclusive:
        raise
    except Exception as error:
        raise Inconclusive("NVML GPU query failed") from error
    finally:
        if initialized:
            try:
                pynvml.nvmlShutdown()
            except Exception:
                pass


def publish_live(metric, value, model):
    path = os.environ.get("CERTIFICATION_METRICS_FILE")
    if not path:
        return
    record = {
        "metric": metric,
        "value": float(value),
        "dimensions": {"model": model},
    }
    with open(path, "a", encoding="utf-8") as stream:
        stream.write(json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n")
        stream.flush()
    published_live_metrics.add(metric)


def stop_server():
    global server
    if server is None:
        return True
    if server.poll() is not None:
        return True
    os.killpg(server.pid, signal.SIGTERM)
    try:
        server.wait(timeout=30)
    except subprocess.TimeoutExpired:
        os.killpg(server.pid, signal.SIGKILL)
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            return False
    return True


def fail_on_signal(signum, _frame):
    stop_server()
    write_result("Inconclusive", "Interrupted", {"scriptResult": "Inconclusive"})
    raise SystemExit(2)


for caught_signal in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
    signal.signal(caught_signal, fail_on_signal)


def wait_ready(timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if server.poll() is not None:
            detail = ""
            if server_log_path.exists():
                detail = " ".join(
                    server_log_path.read_text(
                        encoding="utf-8",
                        errors="replace",
                    ).split()
                )[-420:]
            raise Inconclusive(
                "vLLM exited before readiness" + (": " + detail if detail else "")
            )
        try:
            request = urllib.request.Request("http://127.0.0.1:8000/health")
            with urllib.request.urlopen(request, timeout=2) as response:
                if response.status == 200:
                    return
        except (urllib.error.URLError, TimeoutError):
            pass
        time.sleep(2)
    raise Inconclusive("vLLM readiness timeout")


def one_completion(payload, timeout):
    response = request_json("/v1/chat/completions", payload, timeout)
    choices = response.get("choices") or []
    if not choices:
        raise Failure("completion returned no choices")
    return response


def aiperf_metric(summary, name, unit):
    metric = summary.get(name)
    if not isinstance(metric, dict) or metric.get("unit") != unit:
        raise Failure(f"AIPerf result omitted valid metric {name}")
    value = metric.get("avg")
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise Failure(f"AIPerf metric {name} is not numeric")
    if not math.isfinite(value) or value < 0:
        raise Failure(f"AIPerf metric {name} is not finite and nonnegative")
    return value


def run_aiperf(
    *,
    served_model,
    model_id,
    model_revision,
    hub_cache,
    prompt,
    max_tokens,
    concurrent_requests,
    request_timeout,
    env,
):
    aiperf = pathlib.Path("/opt/aiperf/venv/bin/aiperf")
    if not aiperf.is_file():
        raise Inconclusive("approved AIPerf executable is unavailable")

    tokenizer = (
        hub_cache
        / ("models--" + model_id.replace("/", "--"))
        / "snapshots"
        / model_revision
    )
    if not tokenizer.is_dir():
        raise Inconclusive("immutable tokenizer snapshot is unavailable")

    artifact_dir = results / "aiperf"
    artifact_dir.mkdir()
    input_path = artifact_dir / "inputs.jsonl"
    input_path.write_text(
        json.dumps(
            {"text_input": prompt, "output_length": max_tokens},
            sort_keys=True,
            separators=(",", ":"),
        )
        + "\n",
        encoding="utf-8",
    )
    command = [
        str(aiperf),
        "profile",
        "--model",
        served_model,
        "--endpoint-type",
        "completions",
        "--endpoint",
        "/v1/completions",
        "--streaming",
        "--tokenizer",
        model_id,
        "--tokenizer-revision",
        model_revision,
        "--url",
        "http://127.0.0.1:8000",
        "--input-file",
        str(input_path),
        "--custom-dataset-type",
        "mooncake_trace",
        "--request-count",
        str(concurrent_requests),
        "--concurrency",
        str(concurrent_requests),
        "--warmup-request-count",
        "1",
        "--workers-max",
        str(concurrent_requests),
        "--random-seed",
        "1",
        "--extra-inputs",
        "temperature:0",
        "--extra-inputs",
        "ignore_eos:true",
        "--extra-inputs",
        "seed:1",
        "--request-timeout-seconds",
        str(request_timeout),
        "--wait-for-model-timeout",
        "0",
        "--no-server-metrics",
        "--no-gpu-telemetry",
        "--ui",
        "none",
        "--artifact-dir",
        str(artifact_dir),
    ]
    try:
        process = subprocess.run(
            command,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=request_timeout + 60,
            env=env,
            check=False,
        )
    except subprocess.TimeoutExpired as error:
        raise Failure("AIPerf profile timed out") from error
    (results / "aiperf.log").write_text(process.stdout[-65536:], encoding="utf-8")
    if process.returncode != 0:
        detail = " ".join(process.stdout.split())[-420:]
        raise Failure(
            f"AIPerf exited with code {process.returncode}"
            + (": " + detail if detail else "")
        )

    result_path = artifact_dir / "profile_export_aiperf.json"
    try:
        summary = json.loads(result_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise Failure("AIPerf result is missing or invalid") from error
    if summary.get("aiperf_version") != "0.13.0":
        raise Failure("AIPerf result version is not approved")
    if not re.fullmatch(r"1\.[0-9]+", str(summary.get("schema_version", ""))):
        raise Failure("AIPerf result schema is not supported")

    request_count = aiperf_metric(summary, "request_count", "requests")
    error_count = (
        aiperf_metric(summary, "error_request_count", "requests")
        if "error_request_count" in summary
        else 0
    )
    if (
        request_count != concurrent_requests
        or error_count != 0
        or summary.get("was_cancelled") is True
    ):
        raise Failure(
            f"AIPerf completed requests = {request_count}, errors = {error_count}"
        )

    prompt_tokens = aiperf_metric(summary, "input_sequence_length", "tokens")
    completion_tokens = aiperf_metric(summary, "output_sequence_length", "tokens")
    return {
        "summary": summary,
        "prompt_tokens": int(prompt_tokens),
        "completion_tokens": int(completion_tokens),
        "elapsed_ms": aiperf_metric(summary, "request_latency", "ms"),
        "ttft_ms": aiperf_metric(summary, "time_to_first_token", "ms"),
        "output_rate": aiperf_metric(
            summary,
            "output_token_throughput_per_user",
            "tokens/sec/user",
        ),
        "successful_requests": int(request_count),
    }


measurements = {"scriptResult": "Inconclusive"}
exit_code = 2
reason = "InfrastructureFailure"


def failure_measurements(error, script_result):
    model = os.environ.get("MODEL_ID", "unavailable")
    diagnostic = ("error:" + str(error))[-512:]
    for metric in live_metrics - published_live_metrics:
        publish_live(metric, 0, model)
    return {
        "scriptResult": script_result,
        "serviceReady": False,
        "modelIdentity": model,
        "modelRevision": diagnostic,
        "observedGpuCount": 0,
        "activeGpuCount": 0,
        "modelLoadSeconds": 0,
        "promptTokens": 0,
        "completionTokens": 0,
        "endToEndLatency": 0,
        "timeToFirstToken": 0,
        "outputTokensPerSecond": 0,
        "gpuMemoryUsed": 0,
        "peakGpuUtilization": 0,
        "concurrentRequestSuccesses": 0,
        "cleanShutdown": False,
    }


try:
    model_id = required("MODEL_ID")
    model_revision = required("MODEL_REVISION")
    served_model = required("SERVED_MODEL_NAME")
    cache_root = pathlib.Path(required("MODEL_CACHE_ROOT"))
    startup_timeout = positive_int("STARTUP_TIMEOUT_SECONDS")
    request_timeout = positive_int("REQUEST_TIMEOUT_SECONDS")
    expected_gpu_count = positive_int("EXPECTED_GPU_COUNT")
    minimum_free_bytes = positive_int("MINIMUM_FREE_BYTES")
    concurrent_requests = positive_int("CONCURRENT_REQUESTS")
    max_tokens = positive_int("MAX_TOKENS")
    long_context_words = positive_int("LONG_CONTEXT_WORDS")
    prompt = required("PROMPT")
    expected_substring = required("EXPECTED_SUBSTRING")
    server_args = json.loads(required("SERVER_ARGS_JSON"))
    chat_template_kwargs = json.loads(os.environ.get("CHAT_TEMPLATE_KWARGS_JSON", "{}"))

    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", model_id):
        raise Inconclusive("MODEL_ID is invalid")
    if not re.fullmatch(r"[0-9a-f]{40}", model_revision):
        raise Inconclusive("MODEL_REVISION must be a 40-character commit")
    if not isinstance(server_args, list) or not server_args or not all(
        isinstance(value, str) and "\x00" not in value for value in server_args
    ):
        raise Inconclusive("SERVER_ARGS_JSON must be a non-empty string array")
    if not isinstance(chat_template_kwargs, dict):
        raise Inconclusive("CHAT_TEMPLATE_KWARGS_JSON must be an object")

    cache_root.mkdir(parents=True, exist_ok=True)
    if cache_root.is_symlink() or not cache_root.is_dir():
        raise Inconclusive("model cache root is unsafe")
    cache_namespace = cache_root / f"uid-{os.getuid()}"
    cache_namespace.mkdir(parents=True, exist_ok=True)
    if cache_namespace.is_symlink() or not cache_namespace.is_dir():
        raise Inconclusive("model cache namespace is unsafe")
    hub_cache = cache_namespace / "hub"
    hub_cache.mkdir(parents=True, exist_ok=True)
    if hub_cache.is_symlink() or not hub_cache.is_dir():
        raise Inconclusive("model hub cache is unsafe")
    runtime_cache_root = cache_namespace / ".runtime"
    runtime_cache_paths = {
        "HOME": runtime_cache_root / "home",
        "XDG_CACHE_HOME": runtime_cache_root / "xdg",
        "TRITON_CACHE_DIR": runtime_cache_root / "triton",
        "TORCH_EXTENSIONS_DIR": runtime_cache_root / "torch-extensions",
    }
    for path in runtime_cache_paths.values():
        path.mkdir(parents=True, exist_ok=True)
        if path.is_symlink() or not path.is_dir():
            raise Inconclusive("runtime cache path is unsafe")
    stat = os.statvfs(cache_root)
    free_bytes = stat.f_bavail * stat.f_frsize
    if free_bytes < minimum_free_bytes:
        raise Inconclusive("model cache free space is below the required floor")

    inventory = gpu_snapshot(include_processes=False)
    if len(inventory) != expected_gpu_count:
        raise Failure(f"visible GPU count {len(inventory)} does not equal {expected_gpu_count}")

    env = os.environ.copy()
    env.update(
        {
            "HF_HOME": str(cache_namespace),
            "HUGGINGFACE_HUB_CACHE": str(hub_cache),
            "VLLM_ENGINE_READY_TIMEOUT_S": str(startup_timeout),
            "VLLM_USE_RUST_FRONTEND": "1",
            "VLLM_USE_V2_MODEL_RUNNER": "1",
            **{name: str(path) for name, path in runtime_cache_paths.items()},
        }
    )
    command = [
        "vllm",
        "serve",
        model_id,
        "--revision",
        model_revision,
        "--tokenizer-revision",
        model_revision,
        "--served-model-name",
        served_model,
        *server_args,
    ]
    load_started = time.monotonic()
    with server_log_path.open("wb") as server_log:
        server = subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            stdout=server_log,
            stderr=subprocess.STDOUT,
            env=env,
            start_new_session=True,
        )
    wait_ready(startup_timeout)
    load_seconds = time.monotonic() - load_started
    publish_live("modelLoadSeconds", load_seconds, served_model)

    models = request_json("/v1/models", timeout=request_timeout)
    model_names = {model.get("id") for model in models.get("data", []) if isinstance(model, dict)}
    if served_model not in model_names:
        raise Failure("served model identity is absent from /v1/models")

    gpu_state = gpu_snapshot(include_processes=True)
    active_count = sum(row["process_count"] > 0 for row in gpu_state)
    if active_count != expected_gpu_count:
        raise Failure(f"active GPU count {active_count} does not equal {expected_gpu_count}")

    memory_used_bytes = sum(row["memory_used_bytes"] for row in gpu_state)
    peak_utilization = max(row["utilization"] for row in gpu_state)
    publish_live("gpuMemoryUsed", memory_used_bytes, served_model)
    publish_live("peakGpuUtilization", peak_utilization, served_model)

    payload = {
        "model": served_model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0,
        "max_tokens": max_tokens,
    }
    if chat_template_kwargs:
        payload["chat_template_kwargs"] = chat_template_kwargs
    (results / "request.json").write_text(
        json.dumps(payload, sort_keys=True, separators=(",", ":")),
        encoding="utf-8",
    )
    deterministic = one_completion(payload, request_timeout)
    content = "".join(
        str((choice.get("message") or {}).get("content") or "")
        for choice in deterministic.get("choices", [])
        if isinstance(choice, dict)
    )
    if expected_substring.casefold() not in content.casefold():
        raise Failure("deterministic completion did not contain the expected text")
    profile = run_aiperf(
        served_model=served_model,
        model_id=model_id,
        model_revision=model_revision,
        hub_cache=hub_cache,
        prompt=prompt,
        max_tokens=max_tokens,
        concurrent_requests=concurrent_requests,
        request_timeout=request_timeout,
        env=env,
    )
    if profile["prompt_tokens"] < 1 or profile["completion_tokens"] < 1:
        raise Failure("AIPerf completion usage is incomplete")

    output_rate = profile["output_rate"]
    publish_live("outputTokensPerSecond", output_rate, served_model)
    (results / "response.json").write_text(
        json.dumps(
            {"deterministic": deterministic, "aiperf": profile["summary"]},
            sort_keys=True,
            separators=(",", ":"),
        ),
        encoding="utf-8",
    )
    concurrent_successes = profile["successful_requests"]
    if concurrent_successes != concurrent_requests:
        raise Failure("AIPerf did not complete all concurrent requests")

    long_prompt = ("GPU certification context. " * long_context_words) + prompt
    long_payload = {
        **payload,
        "messages": [{"role": "user", "content": long_prompt}],
        "max_tokens": min(max_tokens, 16),
    }
    long_response = one_completion(long_payload, request_timeout)
    if int((long_response.get("usage") or {}).get("prompt_tokens", 0)) < long_context_words:
        raise Failure("long-context request did not admit the required prompt")

    clean_shutdown = stop_server()
    if not clean_shutdown:
        raise Inconclusive("vLLM did not terminate cleanly")

    measurements = {
        "scriptResult": "Pass",
        "serviceReady": True,
        "modelIdentity": model_id,
        "modelRevision": model_revision,
        "observedGpuCount": expected_gpu_count,
        "activeGpuCount": active_count,
        "modelLoadSeconds": load_seconds,
        "promptTokens": profile["prompt_tokens"],
        "completionTokens": profile["completion_tokens"],
        "endToEndLatency": profile["elapsed_ms"],
        "timeToFirstToken": profile["ttft_ms"],
        "outputTokensPerSecond": output_rate,
        "gpuMemoryUsed": memory_used_bytes,
        "peakGpuUtilization": peak_utilization,
        "concurrentRequestSuccesses": concurrent_successes,
        "cleanShutdown": True,
    }
    reason = "Completed"
    exit_code = 0
except Failure as error:
    measurements = failure_measurements(error, "Fail")
    reason = "AssertionFailed"
    exit_code = 1
except (Inconclusive, OSError, subprocess.SubprocessError, urllib.error.URLError, ValueError) as error:
    measurements = failure_measurements(error, "Inconclusive")
    reason = "InfrastructureFailure"
    exit_code = 2
finally:
    clean = stop_server()
    if not clean and exit_code == 0:
        measurements["scriptResult"] = "Inconclusive"
        measurements["cleanShutdown"] = False
        reason = "InfrastructureFailure"
        exit_code = 2
    # The framework wrapper merges sidecar-owned telemetry after this script exits.
    if os.environ.get("CERTIFICATION_LIVE_METRICS_DONE"):
        for metric in live_metrics:
            measurements.pop(metric, None)
    write_result(
        {"Pass": "Pass", "Fail": "Fail", "Inconclusive": "Inconclusive"}[measurements["scriptResult"]],
        reason,
        measurements,
    )

raise SystemExit(exit_code)
PY
