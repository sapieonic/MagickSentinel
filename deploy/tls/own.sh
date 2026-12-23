#!/usr/bin/env bash
# own.sh DIR FILE...   give files in DIR to the gateway's container user (uid 65532).
set -euo pipefail
dir=$1; shift
cd "$dir"
# Reachable by that user, listable by nobody but the owner.
chmod 0711 .
chmod 0400 "$@"
if [ "$(id -u)" -eq 0 ]; then
  chown 65532:65532 "$@"
else
  # Only root may give a file away. Docker can, and anyone running this stack has it.
  docker run --rm -v "$PWD:/pki" -w /pki --entrypoint chown pgvector/pgvector:pg16 65532:65532 "$@"
fi
