#!/usr/bin/env bash
# Throughput trial: runs pgbench through each allocator variant of Proxy.
#
# Usage: pgbench.sh <results.csv>
#
# Expects the PostgreSQL test container (`mise run postgres:up`) with EQL, the
# benchmark schema and pgbench tables set up (`mise --env tcp run
# postgres:setup` and `mise run benchmark:setup` in tests/benchmark), and the
# rig images from `mise run burn-in:image`. Reads CipherStash credentials and
# the CS_DATABASE__* settings of `mise --env tcp` from the environment.
#
# Each repeat runs every variant in turn, so drift on the host over the run
# spreads across variants instead of landing on one.
#
# Settings, from the environment:
#   TRIAL_VARIANTS  default "glibc glibc-arena2 jemalloc jemalloc-unprefixed mimalloc"
#   TRIAL_SCRIPTS   default "default plaintext encrypted"
#   TRIAL_CLIENTS   default "10 50 100"
#   TRIAL_REPEATS   default 3
#   TRIAL_SECONDS   default 60, the duration of each pgbench run
#   TRIAL_ARCH      default amd64, the suffix of the rig image tags

set -euo pipefail

output="$(realpath -m "${1:?usage: pgbench.sh <results.csv>}")"
variants=(${TRIAL_VARIANTS:-glibc glibc-arena2 jemalloc jemalloc-unprefixed mimalloc})
scripts=(${TRIAL_SCRIPTS:-default plaintext encrypted})
clients_list=(${TRIAL_CLIENTS:-10 50 100})
repeats="${TRIAL_REPEATS:-3}"
seconds="${TRIAL_SECONDS:-60}"
arch="${TRIAL_ARCH:-amd64}"

cd "$(dirname "$0")/.."
network="$(docker inspect postgres --format '{{range $name, $_ := .NetworkSettings.Networks}}{{$name}}{{end}}')"
mkdir -p "$(dirname "${output}")"
echo "variant,repeat,script,clients,tps,latency_avg_ms,p50_ms,p99_ms" > "${output}"

start_proxy() {
  local variant="$1" image env=()
  case "${variant}" in
    glibc-arena2) image="cipherstash-proxy-rig:glibc-${arch}"; env=(-e MALLOC_ARENA_MAX=2) ;;
    *) image="cipherstash-proxy-rig:${variant}-${arch}" ;;
  esac
  docker rm --force proxy-trial > /dev/null 2>&1 || true
  docker run --detach --name proxy-trial --network "${network}" --publish 6432:6432 \
    "${env[@]}" \
    -e CS_DATABASE__HOST -e CS_DATABASE__PORT -e CS_DATABASE__NAME \
    -e CS_DATABASE__USERNAME -e CS_DATABASE__PASSWORD \
    -e CS_CLIENT_ID -e CS_CLIENT_KEY -e CS_CLIENT_ACCESS_KEY -e CS_WORKSPACE_CRN \
    -e CS_DEFAULT_KEYSET_ID -e CS_ZEROKMS_HOST -e CS_CTS_HOST \
    -e CS_LOG__LEVEL=info -e CS_LOG__FORMAT=text \
    "${image}" > /dev/null
  for _ in $(seq 1 60); do
    if docker exec postgres pg_isready --quiet --host=host.docker.internal --port=6432; then
      docker logs proxy-trial 2>&1 | grep -m1 'Memory allocator' || true
      return 0
    fi
    sleep 1
  done
  echo "error: Proxy (${variant}) did not accept connections" >&2
  docker logs --tail 40 proxy-trial >&2
  return 1
}

for repeat in $(seq 1 "${repeats}"); do
  for variant in "${variants[@]}"; do
    start_proxy "${variant}"
    for script in "${scripts[@]}"; do
      for clients in "${clients_list[@]}"; do
        echo "repeat ${repeat}: ${variant}, ${script}, ${clients} clients"
        # pgbench logs one line per transaction, with its latency in
        # microseconds in the third field. The percentiles are computed in the
        # container, so the logs never leave it.
        result="$(docker compose run --rm --no-TTY postgres sh -c "
          set -e
          cd /tmp
          pgbench --protocol=extended --file=/etc/postgresql/benchmark/sql/transaction-${script}.sql \
            --jobs=2 --time=${seconds} --client=${clients} --host=host.docker.internal --port=6432 \
            --no-vacuum --log --log-prefix=trial > out.txt 2> err.txt || { cat err.txt >&2; exit 1; }
          tps=\$(awk '/^tps = /{print \$3}' out.txt)
          latency=\$(awk '/^latency average = /{print \$4}' out.txt)
          cut -d' ' -f3 trial.* | sort -n | awk -v tps=\"\$tps\" -v latency=\"\$latency\" '
            { v[NR] = \$1 }
            END { printf \"%s,%s,%.3f,%.3f\", tps, latency, v[int((NR * 50 + 99) / 100)] / 1000, v[int((NR * 99 + 99) / 100)] / 1000 }'
        ")"
        echo "${variant},${repeat},${script},${clients},${result}" | tee -a "${output}"
      done
    done
    docker rm --force proxy-trial > /dev/null
  done
done
