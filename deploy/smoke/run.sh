#!/usr/bin/env bash
# Starts the whole server stack as a VM would run it and drives calls through it:
# enrolment, mutual TLS, sign-in, policy, Opus over the ingest socket, a dropped
# connection, a silence cut with its continuation, transcription, compliance, the API as
# each role, and a second customer who must see none of it.
#
#   bash deploy/smoke/run.sh           # about two minutes after the first image build
#   SKIP_BUILD=1 ...                   # use the images already built
#   KEEP=1 bash deploy/smoke/run.sh    # leave it running, and print how to point a real
#                                      # desktop or anything else at it
#   SMOKE_HOST=192.168.1.20 KEEP=1 ... # the same, for a desktop on another machine: this
#                                      # machine's name or address as the desktop sees it
#
# While one is kept:
#
#   bash deploy/smoke/run.sh info          # print it again, with a new enrolment token
#   bash deploy/smoke/run.sh token EMAIL   # a sign-in token, for reading results with curl
#   bash deploy/smoke/run.sh stop          # remove it and everything it stored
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
tool() { compose run --rm -T --no-deps client "$@"; }
stop() {
  compose --profile tools down -v --remove-orphans >/dev/null 2>&1 || true
  docker run --rm -v "$root/deploy/smoke:/s" pgvector/pgvector:pg16 rm -rf /s/run
}
info() {
  # shellcheck disable=SC1091
  (. "$run/.env"
  base=https://$SMOKE_HOST:$HTTPS_PORT authorize=https://$SMOKE_HOST:$SMOKE_IDP_PORT/authorize
  token=$(admin enrollment-token --tenant "$SENTINEL_TENANT_ID")
  cat <<INFO

== running. To point a desktop at it:

  API base URL        $base
  CA certificate      $run/state/ca.pem
  Enrolment token     $token
                      (works once, for 24 hours)
  Authorize endpoint  $authorize
  OIDC client ID      $SENTINEL_OIDC_CLIENT_ID
  Tenant hint         $SENTINEL_IDP_TENANT

  On Windows, trust the CA first, in an administrator prompt:
    certutil -addstore Root ca.pem
    msiexec /i Sentinel.msi /qn /l*v install.log APIBASEURL=$base ENROLLMENTTOKEN=$token OIDCAUTHORIZEENDPOINT=$authorize OIDCCLIENTID=$SENTINEL_OIDC_CLIENT_ID TENANTHINT=$SENTINEL_IDP_TENANT
  Remove it afterwards: certutil -delstore Root "Smoke Test Root"

  Sign-in has no password and no page: the stub signs in agent@a.test at once. For another
  account, add ?login_hint=EMAIL to the authorize endpoint. There are agent@a.test,
  officer@a.test (compliance) and admin@a.test. The tenant has the default policy.

  Speech is not recognised, only tones are. $run/state/near.wav and far.wav are the two
  sides of a 75 second call (16 kHz, mono) that the stand-in transcriber can read.

  The portal cannot sign in against the stub. To see what arrived:
    curl --cacert $run/state/ca.pem -H "Authorization: Bearer \$(bash deploy/smoke/run.sh token officer@a.test)" $base/v1/calls
  The server's side of it: docker compose -p sentinel-smoke logs -f gateway pipeline

  New enrolment token: bash deploy/smoke/run.sh info
  Remove everything:   bash deploy/smoke/run.sh stop
INFO
  )
}

if [ $# -gt 0 ]; then
  [ -e "$run/.env" ] || { echo "nothing is running. Start with: KEEP=1 bash deploy/smoke/run.sh" >&2; exit 1; }
  case $1 in
    info) info ;;
    token) tool token "${2:?whose? for example officer@a.test}" 2>/dev/null ;;
    stop) stop ;;
    *) echo "usage: run.sh [info | token EMAIL | stop]" >&2; exit 2 ;;
  esac
  exit
fi

finish() {
  status=$?
  if [ "$status" -ne 0 ]; then
    compose ps -a || true
    compose logs --tail 40 gateway pipeline objectstore-init || true
  fi
  [ -n "${KEEP:-}" ] || stop
  [ "$status" -eq 0 ] && echo "SMOKE TEST PASSED" || echo "SMOKE TEST FAILED"
}

[ ! -e "$run" ] || { echo "$run exists: a run was kept. Remove it and its containers first:
  bash deploy/smoke/run.sh stop" >&2; exit 1; }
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
SMOKE_HOST=${SMOKE_HOST:-localhost}
SMOKE_IDP_PORT=18000
# Anybody who can reach the stub can sign in, so it stays on this machine unless asked.
SMOKE_IDP_BIND=$([ -n "${SMOKE_HOST:-}" ] && echo 0.0.0.0 || echo 127.0.0.1)
SMOKE_ASR_SCRIPT='{"400":"Good morning, my name is Ravi and I am calling from Acme Recovery Services on behalf of the bank regarding your loan account which is overdue.","500":"Hello?","600":"Wrong number, he is not here, I am the neighbour.","700":"His outstanding is fifteen thousand rupees, please pass on the message.","800":"Okay okay","900":"You owe money. When are you paying? This is the third time I am asking.","1000":"I will break your legs"}'
ENV
trap finish EXIT

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 -subj "/CN=Smoke Test Root" \
  -keyout "$run/tls/ca.key" -out "$run/state/ca.pem" -addext "keyUsage=critical,keyCertSign" 2>/dev/null
names=DNS:sentinel.smoke.test,DNS:localhost,IP:127.0.0.1
if [[ ${SMOKE_HOST:-localhost} =~ ^[0-9.]+$ ]]; then names+=,IP:$SMOKE_HOST
else names+=,DNS:${SMOKE_HOST:-localhost}; fi
server_cert() {
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=sentinel.smoke.test" \
    -keyout "$run/tls/privkey.pem" -out "$run/tls/server.csr" 2>/dev/null
  openssl x509 -req -in "$run/tls/server.csr" -CA "$run/state/ca.pem" -CAkey "$run/tls/ca.key" -days 7 \
    -set_serial "0x$(openssl rand -hex 8)" -out "$run/tls/fullchain.pem" \
    -extfile <(printf 'subjectAltName=%s\nextendedKeyUsage=serverAuth' "$names") 2>/dev/null
  bash deploy/tls/install-cert.sh "$run/tls"
}
server_cert

if [ -z "${SKIP_BUILD:-}" ]; then
  echo "== images"
  compose build gateway pipeline
fi

echo "== database, customers and people"
compose run --rm -T migrate >"$run/migrate.log" 2>&1 || { cat "$run/migrate.log"; exit 1; }
# The calls below are dated yesterday, as after a night offline, so the desktop that sends
# them must have been enrolled by then.
compose exec -T postgres sh -c 'psql -qU "$POSTGRES_USER" -d "$POSTGRES_DB" -v ON_ERROR_STOP=1' \
  <<<"ALTER TABLE devices ALTER COLUMN enrolled_at SET DEFAULT now() - interval '3 days'"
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
tool main "$b" "$token"

echo "== while it runs"
# What a desktop's browser does: https, and a certificate it can check.
code=$(curl -s -o /dev/null -w '%{http_code}' --cacert "$run/state/ca.pem" \
  --connect-to "::127.0.0.1:" "https://$(. "$run/.env"; echo "$SMOKE_HOST:$SMOKE_IDP_PORT")/jwks")
[ "$code" = 200 ] || { echo "  FAIL  the sign-in stub answers over https ($code)"; exit 1; }
echo "  ok    the sign-in stub answers over https"
admin set-policy --tenant "$a" \
  --json '{"vad":{"hangup_silence_ms":15000},"softphone":{"process_names":["dialer.exe"]}}' >/dev/null
admin rules --tenant "$a" > "$run/rules.json"
[ "$(admin set-rules --tenant "$a" < "$run/rules.json")" = "rule set version 2" ] &&
  [ "$(admin rules --tenant "$a")" = "$(cat "$run/rules.json")" ] ||
  { echo "  FAIL  the rules can be printed, edited and put back"; exit 1; }
echo "  ok    the rules can be printed, edited and put back"
server_cert
tool policy

echo "== memory"
docker stats --no-stream --format '  {{.Name}}  {{.MemUsage}}' $(compose ps -q)

if [ -n "${KEEP:-}" ]; then
  # The checks above narrowed the policy to one dialer and lengthened the silence rule. A
  # real desktop should meet what a new customer has.
  admin set-policy --tenant "$a" \
    --json '{"vad":{"hangup_silence_ms":10000},"softphone":{"process_names":[]}}' >/dev/null
  tool wav
  info
fi
