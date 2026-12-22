#!/usr/bin/env bash
# Starts the whole server stack as a VM would run it and drives calls through it:
# enrolment, mutual TLS, sign-in, policy, Opus over the ingest socket, a dropped
# connection, a silence cut with its continuation, transcription, compliance, the API as
# each role, and a second customer who must see none of it.
#
#   bash deploy/smoke/run.sh           # about two minutes after the first image build
#   KEEP=1 bash deploy/smoke/run.sh    # leave it running to look at
#   SKIP_BUILD=1 ...                   # use the images already built
#
# Needs Docker with Compose 2.24 or later, and openssl. It has its own project name,
# volumes, credentials and ports, so it can run beside a real stack on the same machine.
#
# What it does NOT prove: that Google accepts the sign-in, that a speech provider
# understands anyone, or that the Windows program sends what client.py sends.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$root"
run=$root/deploy/smoke/run
export SENTINEL_PKI_DIR=$run/pki SENTINEL_ENV_FILE=$run/.env

compose() {
  docker compose -p sentinel-smoke --env-file "$run/.env" -f deploy/compose.yaml \
    -f deploy/compose.vm.yaml -f deploy/smoke/compose.smoke.yaml "$@"
}
admin() { compose run --rm -T --no-deps gateway admin "$@" 2>/dev/null; }
finish() {
  status=$?
  if [ "$status" -ne 0 ]; then
    compose ps -a || true
    compose logs --tail 40 gateway pipeline objectstore-init || true
  fi
  if [ -z "${KEEP:-}" ]; then
    compose --profile tools down -v --remove-orphans >/dev/null 2>&1 || true
    docker run --rm -v "$root/deploy/smoke:/s" pgvector/pgvector:pg16 rm -rf /s/run
  fi
  [ "$status" -eq 0 ] && echo "SMOKE TEST PASSED" || echo "SMOKE TEST FAILED"
}

[ ! -e "$run" ] || { echo "$run exists: a run was kept. Remove it and its containers first:
  docker compose -p sentinel-smoke down -v --remove-orphans && sudo rm -rf $run" >&2; exit 1; }
mkdir -p "$run/state" "$run/tls"

echo "== credentials and certificates"
bash deploy/gen-dev-secrets.sh >/dev/null
cat >> "$run/.env" <<ENV
COMPOSE_PROJECT_NAME=sentinel-smoke
SENTINEL_HOSTNAME=sentinel.smoke.test
SENTINEL_GCP_PROJECT=sentinel-smoke
SENTINEL_IDP_API_KEY=smoke-key
SENTINEL_IDP_TENANT=smoke-a
SENTINEL_OIDC_CLIENT_ID=smoke-client
SENTINEL_OIDC_CLIENT_SECRET=smoke-secret
SENTINEL_ASR_PROVIDER=fake-asr
SENTINEL_ANALYSIS_PROVIDER=fake
SENTINEL_JUDGE_PROVIDER=fake
HTTPS_PORT=18443
POSTGRES_PORT=15432
NATS_PORT=14222
NATS_MONITOR_PORT=18222
S3_PORT=19000
SMOKE_ASR_SCRIPT='{"400":"Good morning, my name is Ravi and I am calling from Acme Recovery Services on behalf of the bank regarding your loan account which is overdue.","500":"Hello?","600":"Wrong number, he is not here, I am the neighbour.","700":"His outstanding is fifteen thousand rupees, please pass on the message.","800":"Okay okay","900":"You owe money. When are you paying? This is the third time I am asking.","1000":"I will break your legs"}'
ENV
trap finish EXIT

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj "/CN=Smoke Test Root" \
  -keyout "$run/tls/ca.key" -out "$run/state/ca.pem" -addext "keyUsage=critical,keyCertSign" 2>/dev/null
server_cert() {
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=sentinel.smoke.test" \
    -keyout "$run/tls/privkey.pem" -out "$run/tls/server.csr" 2>/dev/null
  openssl x509 -req -in "$run/tls/server.csr" -CA "$run/state/ca.pem" -CAkey "$run/tls/ca.key" -days 1 \
    -set_serial "0x$(openssl rand -hex 8)" -out "$run/tls/fullchain.pem" \
    -extfile <(printf 'subjectAltName=DNS:sentinel.smoke.test\nextendedKeyUsage=serverAuth') 2>/dev/null
  bash deploy/tls/install-cert.sh "$run/tls"
}
server_cert

if [ -z "${SKIP_BUILD:-}" ]; then
  echo "== images"
  compose build gateway pipeline
fi

echo "== database, customers and people"
compose run --rm -T migrate >"$run/migrate.log" 2>&1 || { cat "$run/migrate.log"; exit 1; }
a=$(admin create-tenant --name "Smoke A" --idp-tenant smoke-a)
b=$(admin create-tenant --name "Smoke B" --idp-tenant smoke-b)
echo "SENTINEL_TENANT_ID=$a" >> "$run/.env"
admin create-team --tenant "$a" --name Floor >/dev/null
admin add-user --tenant "$a" --role agent --name Agent --email agent@a.test --team Floor >/dev/null
admin add-user --tenant "$a" --role compliance --name Officer --email officer@a.test >/dev/null
admin add-user --tenant "$a" --role admin --name Admin --email admin@a.test >/dev/null
admin add-user --tenant "$b" --role admin --name Other --uid uid-other >/dev/null
token=$(admin enrollment-token --tenant "$a")

echo "== start"
compose up -d --wait
compose run --rm -T --no-deps client main "$b" "$token"

echo "== while it runs"
admin set-policy --tenant "$a" \
  --json '{"vad":{"hangup_silence_ms":15000},"softphone":{"process_names":["dialer.exe"]}}' >/dev/null
server_cert
compose run --rm -T --no-deps client policy

echo "== memory"
docker stats --no-stream --format '  {{.Name}}  {{.MemUsage}}' $(compose ps -q)
