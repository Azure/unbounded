REPO_ROOT := $(abspath $(dir $(lastword $(MAKEFILE_LIST)))/../..)
ENV_FILE ?= $(CURDIR)/env.local
DEPLOY_CONFIG ?= $(CURDIR)/deploy.env

.PHONY: help test monitor profile-gantry deploy deploy-plan deploy-scale deploy-recreate-pool deploy-destroy deploy-status operator-vm-check operator-vm-provision operator-vm-status operator-vm-watch operator-vm-stop operator-vm-prebuild operator-vm-run-full operator-vm-run-pool operator-vm-run-fresh operator-vm-run-standalone operator-vm-ensure-fail-open operator-vm-deploy-runtime-run operator-vm-deploy-runtime-status operator-vm-deploy-runtime-watch operator-vm-deploy-runtime-fast operator-vm-image-pool-status operator-vm-sync-benchmark-source operator-vm-sync-benchmark-source-status operator-vm-sync-benchmark-source-cleanup operator-vm-status-snapshot-start operator-vm-status-snapshot-result operator-vm-status-snapshot-cleanup operator-vm-verify-streaming-layers operator-vm-verify-streaming-layers-status operator-vm-verify-streaming-layers-cleanup operator-vm-prune-images operator-vm-prune-images-status proxy-image proxy-push image-pool-status prebuild-gantry enable prepare prepare-adopt prepare-gantry prepare-gantry-fresh prepare-gantry-standalone prepare-gantry-standalone-adopt prepare-gantry-adopt prepare-gantry-pool preflight run run-gantry status disable recover-direct-config

help: ## Show benchmark targets
	@echo ""
	@echo "Usage: make -C hack/gantry-benchmark <target> [ENV_FILE=path]"
	@echo ""
	@echo "  test         Run focused proxy and benchmark tests"
	@echo "  monitor      Live peer-outcome and layer-byte tables for the active Gantry phase"
	@echo "  profile-gantry  CPU-profile the hottest Gantry pods in an active diagnostic run"
	@echo "  deploy       Idempotently deploy the complete benchmark stack"
	@echo "  deploy-plan  Print the resolved deployment contract without mutation"
	@echo "  deploy-scale Resize the existing AKS node pool and wait for Ready nodes"
	@echo "  deploy-recreate-pool  Replace the streaming worker pool with cold nodes"
	@echo "  deploy-destroy  Submit nonblocking deletion of the benchmark resource group"
	@echo "  deploy-status  Report deployment readiness without mutation"
	@echo "  operator-vm-check      Validate operator VM scripts"
	@echo "  operator-vm-provision  Provision/bootstrap the private operator VM"
	@echo "  operator-vm-status     Print one live operator VM progress snapshot"
	@echo "  operator-vm-watch      Follow operator VM progress until completion"
	@echo "  operator-vm-stop       Stop the active operator lifecycle and run cleanup"
	@echo "  operator-vm-prebuild   Start an asynchronous operator-VM pool build"
	@echo "  operator-vm-run-full   Start full lifecycle; optional ADOPT_* values reuse images"
	@echo "  operator-vm-run-pool   Start Gantry-only using the next compatible pool image"
	@echo "  operator-vm-run-fresh  Build a brand-new image, then run Gantry-only"
	@echo "  operator-vm-run-standalone  Run Gantry with no baseline or comparison"
	@echo "  operator-vm-ensure-fail-open  Install validated fail-open routing on the active run"
	@echo "  operator-vm-deploy-runtime-run  Deploy fixed Gantry, then start standalone"
	@echo "  operator-vm-deploy-runtime-status  Show fixed Gantry deployment status"
	@echo "  operator-vm-deploy-runtime-watch  Follow fixed Gantry deployment progress"
	@echo "  operator-vm-deploy-runtime-fast  Raise active Gantry rollout parallelism"
	@echo "  operator-vm-image-pool-status  Show operator-VM pool builder and entries"
	@echo "  operator-vm-sync-benchmark-source  Submit validated benchmark source sync"
	@echo "  operator-vm-sync-benchmark-source-status  Read benchmark source sync status"
	@echo "  operator-vm-sync-benchmark-source-cleanup  Delete benchmark source sync resource"
	@echo "  operator-vm-status-snapshot-start  Submit a nonblocking persisted operator status snapshot"
	@echo "  operator-vm-status-snapshot-result  Read the persisted operator status snapshot"
	@echo "  operator-vm-status-snapshot-cleanup  Delete the persisted operator status snapshot"
	@echo "  operator-vm-verify-streaming-layers  Submit nonblocking host content verification"
	@echo "  operator-vm-verify-streaming-layers-status  Read managed execution and persisted results"
	@echo "  operator-vm-verify-streaming-layers-cleanup  Delete the managed verification resource"
	@echo "  operator-vm-prune-images  Asynchronously prune unused operator-VM images"
	@echo "  operator-vm-prune-images-status  Show operator-VM image-prune progress"
	@echo "  proxy-image  Build BENCHMARK_PROXY_IMAGE"
	@echo "  proxy-push   Push BENCHMARK_PROXY_IMAGE"
	@echo "  image-pool-status  List ready and claimed prebuilt Gantry images"
	@echo "  prebuild-gantry  Build GANTRY_IMAGE_POOL_COUNT reusable Gantry images"
	@echo "  enable       Install benchmark instrumentation"
	@echo "  prepare      Build and push both digest-pinned workload images"
	@echo "  prepare-adopt  Adopt already-pushed direct-mode workload images"
	@echo "  prepare-gantry  Build only a cache-cold Gantry image from a retained baseline"
	@echo "  prepare-gantry-fresh  Build only Gantry with a brand-new random payload"
	@echo "  prepare-gantry-adopt  Adopt an already-pushed fresh Gantry image digest"
	@echo "  prepare-gantry-pool  Claim one compatible prebuilt Gantry image"
	@echo "  preflight    Validate ACR, monitoring, Gantry, and all target nodes"
	@echo "  run          Execute baseline and Gantry cold phases"
	@echo "  run-gantry   Execute only Gantry cold against the retained baseline"
	@echo "  status       Print active benchmark state"
	@echo "  disable      Restore routing and remove instrumentation"
	@echo "  recover-direct-config  Accept expected direct-mode config drift and disable"

test:
	$(MAKE) operator-vm-check
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go test ./cmd/gantry/hack/acr-origin-proxy ./cmd/gantry/hack/gantry-benchmark ./cmd/gantry/hack/gantry-benchmark-monitor

monitor:
	set -a; \
	. "$(DEPLOY_CONFIG)"; \
	set +a; \
	export KUBECONFIG="$${DEPLOY_KUBECONFIG:-$(REPO_ROOT)/tmp/$${DEPLOYMENT_NAME}/kubeconfig}"; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark-monitor $(MONITOR_ARGS)

profile-gantry: operator-vm-check
	set -a; \
	. "$(DEPLOY_CONFIG)"; \
	set +a; \
	export KUBECONFIG="$${DEPLOY_KUBECONFIG:-$(REPO_ROOT)/tmp/$${DEPLOYMENT_NAME}/kubeconfig}"; \
	cd "$(REPO_ROOT)" && GANTRY_PPROF_SECONDS="$${GANTRY_PPROF_SECONDS:-30}" \
		GANTRY_PPROF_COUNT="$${GANTRY_PPROF_COUNT:-3}" \
		hack/gantry-benchmark/profile-gantry.sh

operator-vm-check:
	@for script in deploy.sh profile-gantry.sh operator-vm-provision.sh operator-vm-bootstrap.sh operator-vm-build-images.sh operator-vm-deploy-runtime.sh operator-vm-run.sh operator-vm-prebuild-images.sh operator-vm-image-pool.sh operator-vm-prune-images-remote.sh operator-vm-status.sh operator-vm-verify-streaming-layers-remote.sh operator-vm-watch.sh; do \
		bash -n "$$script"; \
	done
	./deploy.sh plan deploy.env.example | grep -Fq 'Artifact Streaming:  false'
	@stream_config=$$(mktemp); \
	trap 'rm -f "$$stream_config"' EXIT; \
	sed -e 's/BENCHMARK_ARTIFACT_STREAMING="false"/BENCHMARK_ARTIFACT_STREAMING="true"/' \
		deploy.env.example >"$$stream_config"; \
	./deploy.sh plan "$$stream_config" | grep -Fq 'Artifact Streaming:  true'; \
	./deploy.sh plan "$$stream_config" | grep -Fq 'benchmark pool:      stream (1000 x Standard_D8s_v3)'; \
	./deploy.sh plan "$$stream_config" | grep -Fq 'system pool:         system (1 x Standard_D4s_v5)'
	! grep -Eq 'az acr login|podman (build|push|login|pull|tag)' deploy.sh
	! grep -Eq '^[[:space:]]*az login([[:space:]]|$$)' deploy.sh
	! grep -Eq '^[[:space:]]*export START_BENCHMARK=false' deploy.sh
	grep -Fq 'local helm_args=(' deploy.sh
	grep -Fq '[[ "$$legacy" == true ]] || return 0' deploy.sh
	grep -Fq '[[ "$$aks_state" == Failed || "$$aks_state" == Deleting ]]' deploy.sh
	grep -Fq 'az vmss rolling-upgrade cancel' deploy.sh
	grep -Fq 'upgrade --install gantry "$$repo_root/deploy/gantry/chart"' deploy.sh
	grep -Fq '"$$repo_root/bin/helm" "$${helm_args[@]}"' deploy.sh
	grep -Fq -- '--enable-artifact-streaming' deploy.sh
	grep -Fq -- '--set gantry.artifactStreaming.enabled=true' deploy.sh
	grep -Fq -- '--set overlaybdConfig.enabled=true' deploy.sh
	grep -Fq 'endpoint=http://127.0.0.1:8578?ns=$$GANTRY_ACR_LOGIN_SERVER' deploy.sh
	! grep -Fq '"$$repo_root/bin/helm" template gantry' deploy.sh
	! grep -Fq 'ensure_chair_leases' deploy.sh
	grep -Fq 'git archive "$$source_revision" | tar -x -C "$$source_context"' deploy.sh
	! grep -Fq '"$$repo_root" --only-show-errors -o none >"$$build_log"' deploy.sh

deploy: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/deploy.sh deploy "$(DEPLOY_CONFIG)"

deploy-plan: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/deploy.sh plan "$(DEPLOY_CONFIG)"

deploy-scale: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/deploy.sh scale "$(DEPLOY_CONFIG)"

deploy-recreate-pool: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/deploy.sh recreate-pool "$(DEPLOY_CONFIG)"

deploy-destroy: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/deploy.sh destroy "$(DEPLOY_CONFIG)"

deploy-status: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/deploy.sh status "$(DEPLOY_CONFIG)"

operator-vm-provision: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-provision.sh

operator-vm-status: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-watch.sh

operator-vm-watch: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-watch.sh --follow

operator-vm-stop: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh stop

operator-vm-prebuild: operator-vm-check
	@test -n "$(GANTRY_IMAGE_POOL_COUNT)" || { echo "GANTRY_IMAGE_POOL_COUNT is required" >&2; exit 2; }
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh start "$(GANTRY_IMAGE_POOL_COUNT)"

operator-vm-run-full: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh full

operator-vm-run-pool: operator-vm-check
	@test -n "$(GANTRY_ONLY_BASELINE_RUN_ID)" || { echo "GANTRY_ONLY_BASELINE_RUN_ID is required" >&2; exit 2; }
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh run "$(GANTRY_ONLY_BASELINE_RUN_ID)"

operator-vm-run-fresh: operator-vm-check
	@test -n "$(GANTRY_ONLY_BASELINE_RUN_ID)" || { echo "GANTRY_ONLY_BASELINE_RUN_ID is required" >&2; exit 2; }
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh fresh "$(GANTRY_ONLY_BASELINE_RUN_ID)"

operator-vm-run-standalone: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh standalone

operator-vm-ensure-fail-open: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh fail-open

operator-vm-deploy-runtime-run: operator-vm-check
	cd "$(REPO_ROOT)" && DEPLOY_CONFIG="$(DEPLOY_CONFIG)" hack/gantry-benchmark/operator-vm-deploy-runtime.sh start

operator-vm-deploy-runtime-status: operator-vm-check
	cd "$(REPO_ROOT)" && DEPLOY_CONFIG="$(DEPLOY_CONFIG)" hack/gantry-benchmark/operator-vm-deploy-runtime.sh status

operator-vm-deploy-runtime-watch: operator-vm-check
	cd "$(REPO_ROOT)" && DEPLOY_CONFIG="$(DEPLOY_CONFIG)" hack/gantry-benchmark/operator-vm-deploy-runtime.sh watch

operator-vm-deploy-runtime-fast: operator-vm-check
	cd "$(REPO_ROOT)" && DEPLOY_CONFIG="$(DEPLOY_CONFIG)" hack/gantry-benchmark/operator-vm-deploy-runtime.sh accelerate

operator-vm-image-pool-status: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh status

operator-vm-sync-benchmark-source: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh sync-benchmark-source

operator-vm-sync-benchmark-source-status: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh sync-benchmark-source-status

operator-vm-sync-benchmark-source-cleanup: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh sync-benchmark-source-cleanup

operator-vm-status-snapshot-start: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh status-snapshot-start

operator-vm-status-snapshot-result: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh status-snapshot-result

operator-vm-status-snapshot-cleanup: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh status-snapshot-cleanup

operator-vm-verify-streaming-layers: operator-vm-check
	@test -n "$(STREAMING_IMAGE)" || { echo "STREAMING_IMAGE is required" >&2; exit 2; }
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh verify-streaming-layers "$(STREAMING_IMAGE)"

operator-vm-verify-streaming-layers-status: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh verify-streaming-layers-status

operator-vm-verify-streaming-layers-cleanup: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh verify-streaming-layers-cleanup

operator-vm-prune-images: operator-vm-check
	@test "$(CONFIRM_PRUNE_UNUSED_IMAGES)" = yes || { echo "set CONFIRM_PRUNE_UNUSED_IMAGES=yes to prune every unused operator-VM image" >&2; exit 2; }
	cd "$(REPO_ROOT)" && CONFIRM_PRUNE_UNUSED_IMAGES=yes hack/gantry-benchmark/operator-vm-image-pool.sh prune

operator-vm-prune-images-status: operator-vm-check
	cd "$(REPO_ROOT)" && hack/gantry-benchmark/operator-vm-image-pool.sh prune-status

proxy-image:
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	: "$${BENCHMARK_PROXY_IMAGE:?set BENCHMARK_PROXY_IMAGE}"; \
	engine="$${CONTAINER_ENGINE:-podman}"; \
	if [ "$${engine}" = podman ]; then isolation_args="--isolation chroot"; else isolation_args=""; fi; \
	cd "$(REPO_ROOT)" && "$${engine}" build $${isolation_args} \
		--platform "$${BENCHMARK_IMAGE_PLATFORM:-linux/amd64}" \
		--tag "$${BENCHMARK_PROXY_IMAGE}" \
		--file images/acr-origin-proxy/Containerfile .

proxy-push:
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	: "$${BENCHMARK_PROXY_IMAGE:?set BENCHMARK_PROXY_IMAGE}"; \
	: "$${ACR_LOGIN_SERVER:?set ACR_LOGIN_SERVER}"; \
	: "$${ACR_USERNAME:?set ACR_USERNAME}"; \
	: "$${ACR_PASSWORD:?set ACR_PASSWORD}"; \
	printf '%s\n' "$${ACR_PASSWORD}" | "$${CONTAINER_ENGINE:-podman}" login \
		--username "$${ACR_USERNAME}" --password-stdin "$${ACR_LOGIN_SERVER}"; \
	"$${CONTAINER_ENGINE:-podman}" push "$${BENCHMARK_PROXY_IMAGE}"

image-pool-status:
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark image-pool-status

prebuild-gantry:
	@test -n "$(GANTRY_IMAGE_POOL_COUNT)" || { echo "GANTRY_IMAGE_POOL_COUNT is required" >&2; exit 2; }
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark prebuild-gantry "$(GANTRY_IMAGE_POOL_COUNT)"

enable prepare preflight run run-gantry status disable:
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark $@

recover-direct-config:
	@test -n "$(EXPECTED_GANTRY_CONFIG_SHA)" || { echo "EXPECTED_GANTRY_CONFIG_SHA is required" >&2; exit 2; }
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark recover-direct-config \
		"$(EXPECTED_GANTRY_CONFIG_SHA)"

prepare-adopt:
	@test -n "$(ADOPT_BASELINE_IMAGE)" || { echo "ADOPT_BASELINE_IMAGE is required" >&2; exit 2; }
	@test -n "$(ADOPT_GANTRY_IMAGE)" || { echo "ADOPT_GANTRY_IMAGE is required" >&2; exit 2; }
	@test -n "$(ADOPT_PAYLOAD_SHA256)" || { echo "ADOPT_PAYLOAD_SHA256 is required" >&2; exit 2; }
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark prepare-adopt \
		"$(ADOPT_BASELINE_IMAGE)" "$(ADOPT_GANTRY_IMAGE)" "$(ADOPT_PAYLOAD_SHA256)"

prepare-gantry:
	@test -n "$(GANTRY_ONLY_BASELINE_RUN_ID)" || { echo "GANTRY_ONLY_BASELINE_RUN_ID is required" >&2; exit 2; }
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark prepare-gantry \
		"$(GANTRY_ONLY_BASELINE_RUN_ID)" $(if $(GANTRY_ONLY_PREPARED_RUN_ID),"$(GANTRY_ONLY_PREPARED_RUN_ID)",)

prepare-gantry-fresh:
	@test -n "$(GANTRY_ONLY_BASELINE_RUN_ID)" || { echo "GANTRY_ONLY_BASELINE_RUN_ID is required" >&2; exit 2; }
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark prepare-gantry-fresh \
		"$(GANTRY_ONLY_BASELINE_RUN_ID)"

prepare-gantry-standalone:
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark prepare-gantry-standalone

prepare-gantry-standalone-adopt:
	@test -n "$(GANTRY_ONLY_STANDALONE_IMAGE)" || { echo "GANTRY_ONLY_STANDALONE_IMAGE is required" >&2; exit 2; }
	@test -n "$(GANTRY_ONLY_STANDALONE_STREAMING_IMAGE)" || { echo "GANTRY_ONLY_STANDALONE_STREAMING_IMAGE is required" >&2; exit 2; }
	@test -n "$(GANTRY_ONLY_STANDALONE_PAYLOAD_SHA256)" || { echo "GANTRY_ONLY_STANDALONE_PAYLOAD_SHA256 is required" >&2; exit 2; }
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark prepare-gantry-standalone-adopt \
		"$(GANTRY_ONLY_STANDALONE_IMAGE)" "$(GANTRY_ONLY_STANDALONE_STREAMING_IMAGE)" \
		"$(GANTRY_ONLY_STANDALONE_PAYLOAD_SHA256)"

prepare-gantry-adopt:
	@test -n "$(GANTRY_ONLY_BASELINE_RUN_ID)" || { echo "GANTRY_ONLY_BASELINE_RUN_ID is required" >&2; exit 2; }
	@test -n "$(GANTRY_ONLY_ADOPT_IMAGE)" || { echo "GANTRY_ONLY_ADOPT_IMAGE is required" >&2; exit 2; }
	@test -n "$(GANTRY_ONLY_ADOPT_PAYLOAD_SHA256)" || { echo "GANTRY_ONLY_ADOPT_PAYLOAD_SHA256 is required" >&2; exit 2; }
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark prepare-gantry-adopt \
		"$(GANTRY_ONLY_BASELINE_RUN_ID)" "$(GANTRY_ONLY_ADOPT_IMAGE)" "$(GANTRY_ONLY_ADOPT_PAYLOAD_SHA256)"

prepare-gantry-pool:
	@test -n "$(GANTRY_ONLY_BASELINE_RUN_ID)" || { echo "GANTRY_ONLY_BASELINE_RUN_ID is required" >&2; exit 2; }
	set -a; \
	[ ! -f "$(ENV_FILE)" ] || . "$(ENV_FILE)"; \
	set +a; \
	cd "$(REPO_ROOT)" && GOTOOLCHAIN=auto go run ./cmd/gantry/hack/gantry-benchmark prepare-gantry-pool \
		"$(GANTRY_ONLY_BASELINE_RUN_ID)"
