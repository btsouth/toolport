#!/usr/bin/env bash
# Tests which versions open-clients.sh expects to refuse an update. Run: bash scripts/macos-acceptance/test_open_clients.sh
set -uo pipefail
EVIDENCE="$(mktemp -d)"
trap 'rm -rf "$EVIDENCE"' EXIT
# shellcheck source=open-clients.sh
source "$(dirname "$0")/open-clients.sh"
failed=0
while read -r version want; do
  got="$(client_policy "$version")"
  [[ "$got" == "$want" ]] || { echo "client_policy $version: $got, expected $want" >&2; failed=1; }
done <<'CASES'
1.24.2 stops
2.4.8 refuses
2.5.0 refuses
2.5.1 refuses
2.5.2 keeps
2.5.10 keeps
2.6.0 keeps
2.10.0 keeps
3.0.0 keeps
CASES
[[ $failed -eq 0 ]] && echo "open-clients: ok"
exit $failed
