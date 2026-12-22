#!/usr/bin/env bash
# Creates the certificate authority that signs desktop device certificates:
#
#   deploy/pki/device-ca.pem   the CA certificate. Not secret.
#   deploy/pki/device-ca.key   its key. Whoever holds it can impersonate any desktop.
#
# BACK UP BOTH, somewhere other than this machine. Every enrolled desktop holds a
# certificate this key signed; without the key no new desktop can be added, and a new CA
# means enrolling the whole floor again.
#
# It is not the server's own certificate. That one has to come from a public authority,
# because desktops check it against the public roots: see deploy/tls/install-cert.sh.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
pki=${SENTINEL_PKI_DIR:-$here/pki}
if [ -e "$pki/device-ca.key" ] || [ -e "$pki/device-ca.pem" ]; then
  echo "$pki already holds a device CA. Replacing it would lock out every enrolled desktop." >&2
  exit 1
fi
mkdir -p "$pki"
umask 077

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -sha256 -days 3650 \
  -keyout "$pki/device-ca.key" -out "$pki/device-ca.pem" \
  -subj "/O=MagickVoice Sentinel/CN=Sentinel Device CA" \
  -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
  -addext "keyUsage=critical,keyCertSign,cRLSign"

# The gateway runs as uid 65532 and has to read the key. Nobody else does.
"$here/tls/own.sh" "$pki" device-ca.key device-ca.pem
echo "Wrote device-ca.pem and device-ca.key in $pki. Back both up now, off this machine."
