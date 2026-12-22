#!/usr/bin/env bash
# Puts the server's TLS certificate where the gateway reads it. Run it once by hand and
# let certbot run it after each renewal:
#
#   sudo deploy/tls/install-cert.sh /etc/letsencrypt/live/sentinel.example.com
#   sudo ln -s "$PWD/deploy/tls/install-cert.sh" /etc/letsencrypt/renewal-hooks/deploy/sentinel
#
# The directory holds fullchain.pem and privkey.pem, which are certbot's names; for a
# certificate from anywhere else, use the same two names. fullchain.pem has to contain
# the intermediate as well: desktops do not go looking for a missing one.
#
# The gateway picks the new files up within half a minute. No restart.
set -euo pipefail

src=${1:-${RENEWED_LINEAGE:-}}
[ -n "$src" ] || { echo "usage: install-cert.sh DIRECTORY" >&2; exit 2; }
# readlink: certbot calls this through the symlink above.
here=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
pki=${SENTINEL_PKI_DIR:-$(dirname "$here")/pki}
mkdir -p "$pki"

cert=$(openssl x509 -in "$src/fullchain.pem" -noout -pubkey)
key=$(openssl pkey -in "$src/privkey.pem" -pubout)
[ "$cert" = "$key" ] || { echo "privkey.pem does not belong to fullchain.pem" >&2; exit 1; }

umask 077
# Written beside the old ones and renamed, so the gateway never reads half a file.
cp "$src/fullchain.pem" "$pki/server.pem.new"
cp "$src/privkey.pem" "$pki/server.key.new"
"$here/own.sh" "$pki" server.pem.new server.key.new
mv -f "$pki/server.pem.new" "$pki/server.pem"
mv -f "$pki/server.key.new" "$pki/server.key"
echo "Installed: $(openssl x509 -in "$src/fullchain.pem" -noout -subject -enddate | tr '\n' ' ')"
