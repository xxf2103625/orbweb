#!/usr/bin/env bash
# Linux upgrade acceptance uses the same isolated real-process fixture as CI.
set -eu
cd "$(dirname "$0")/.."
BIN=${BIN:-target/debug/orbweb}
[ "$(uname -s)" = Linux ] || { echo 'upgrade_check: Linux only; Linux handover was not tested' >&2; exit 2; }
[ -x "$BIN" ] || { echo "upgrade_check: $BIN is not executable" >&2; exit 2; }
export BIN
exec python3 deploy/ci_e2e.py "$@"
