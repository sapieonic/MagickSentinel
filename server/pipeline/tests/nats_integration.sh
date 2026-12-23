#!/usr/bin/env bash
# Run the consumer's tests against a throwaway NATS server that has the configuration and
# the permissions of deploy/nats/nats.conf. Needs Docker.
#
#   bash tests/nats_integration.sh              # from server/pipeline
#   PYTHON=/path/to/python bash tests/nats_integration.sh
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
export SENTINEL_PIPELINE_TEST_NATS_PASSWORD=throwaway-$RANDOM$RANDOM

server=$(docker run -d --rm -p 127.0.0.1::4222 \
  -v "$here/../../../deploy/nats/nats.conf:/nats.conf:ro" \
  -e NATS_GATEWAY_USER=gateway -e NATS_GATEWAY_PASSWORD="$SENTINEL_PIPELINE_TEST_NATS_PASSWORD" \
  -e NATS_PIPELINE_USER=pipeline -e NATS_PIPELINE_PASSWORD="$SENTINEL_PIPELINE_TEST_NATS_PASSWORD" \
  -e NATS_SYS_USER=sys -e NATS_SYS_PASSWORD="$SENTINEL_PIPELINE_TEST_NATS_PASSWORD" \
  nats:2.10-alpine -c /nats.conf)
trap 'docker rm -f -v "$server" >/dev/null 2>&1 || true' EXIT
address=$(docker port "$server" 4222/tcp | head -1)
export SENTINEL_PIPELINE_TEST_NATS_URL=nats://$address
for _ in $(seq 50); do
  (exec 3<>"/dev/tcp/${address%:*}/${address#*:}") 2>/dev/null && break
  sleep 0.2
done

cd "$here/.."
"${PYTHON:-python3}" -m pytest -q -p no:cacheprovider tests/test_nats_integration.py "$@"
