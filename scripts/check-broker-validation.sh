#!/usr/bin/env bash
# Fails when a pull request changes how the gateway talks to a broker and its
# description does not show a run against that broker's test environment.
# The format is in CONTRIBUTING.md, "Broker Validation".
#
#   git diff --name-only origin/main... | PR_BODY=$(cat body.md) scripts/check-broker-validation.sh
#
# It checks that the evidence is there, not that it is true: a reviewer reads it.
set -euo pipefail

files=$(cat)
body=$(printf '%s' "${PR_BODY:-}" | perl -0pe 's/\r//g; s/<!--.*?(-->|\z)//gs')

# What the Environment line has to start with, so that a mock or a live account does not pass.
test_environment() {
  case $1 in
    alpaca) echo "Alpaca paper" ;;
    oanda) echo "OANDA practice" ;;
    saxo) echo "Saxo SIM" ;;
  esac
}

# Prints what is missing from a broker's block, or nothing when it is complete.
missing() {
  local block
  block=$(printf '%s\n' "$body" | awk -v broker="$1" '
    /^```/ { fence = !fence }
    !fence && /^#+[ \t]/ {
      title = tolower($0); sub(/^#+[ \t]+/, "", title); sub(/[ \t]+$/, "", title)
      inside = (title == broker); next
    }
    inside')
  [ -n "${block//[[:space:]]/}" ] || { echo "no \"### $1\" block"; return; }
  grep -qiE "^[[:space:]]*[-*]?[[:space:]]*environment:[[:space:]]*$(test_environment "$1")\b" <<<"$block" ||
    echo "no line starting \"Environment: $(test_environment "$1")\""
  grep -qiE 'commit:[^0-9a-f]*[0-9a-f]{7,40}' <<<"$block" || echo 'no "Commit:" line with the commit that was run'
  awk '/^```/ { fence = !fence; next } fence && NF { found = 1 } END { exit !found }' <<<"$block" ||
    echo "no output in a code block"
}

failed=0
changed=0
for broker in alpaca oanda saxo; do
  grep -q "^crates/$broker/src/" <<<"$files" || continue
  changed=1
  problems=$(missing "$broker")
  if [ -n "$problems" ]; then
    failed=1
    echo "$broker: ${problems//$'\n'/$'\n'$broker: }"
  else
    echo "$broker: validated"
  fi
done

# Shared code reaches every broker. One is enough to show that it works for real.
if [ $changed = 0 ] && grep -qE '^(crates/core/src/|src/main\.rs$)' <<<"$files"; then
  failed=1
  for broker in alpaca oanda saxo; do
    [ -n "$(missing "$broker")" ] || { failed=0; echo "shared code: validated on $broker"; }
  done
  [ $failed = 0 ] || echo "shared code changed: no complete block for alpaca, oanda or saxo"
fi

if [ $failed = 1 ]; then
  echo 'Run the change against the broker and add the evidence: see "Broker Validation" in CONTRIBUTING.md.'
  exit 1
fi
