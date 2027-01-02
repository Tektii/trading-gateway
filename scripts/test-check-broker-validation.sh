#!/usr/bin/env bash
# Tests for check-broker-validation.sh. Run: scripts/test-check-broker-validation.sh
set -uo pipefail
cd "$(dirname "$0")" || exit
failed=0

# expect <pass|fail> <name> <changed files> <pull request body>
expect() {
  local want=$1 name=$2 files=$3 body=$4 got=pass out
  out=$(printf '%s\n' "$files" | PR_BODY=$body ./check-broker-validation.sh 2>&1) || got=fail
  if [ "$got" = "$want" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: wanted $want, got $got"
    printf '%s\n' "$out"
    failed=1
  fi
}

# block <broker> <environment>
block() {
  # shellcheck disable=SC2016 # the backticks are Markdown
  printf '### %s\n- Environment: %s\n- Commit: a15e9ed\n- Not exercised: none\n\n```\nPOST /v1/orders -> 201\n```\n' "$1" "$2"
}

saxo=$(block Saxo 'Saxo SIM, EURUSD:FxSpot')
alpaca=$(block Alpaca 'Alpaca paper account')
oanda=$(block OANDA 'OANDA practice account')
SAXO_SRC=crates/saxo/src/adapter.rs

expect pass "no broker code changed" $'README.md\ncrates/saxo/tests/orders.rs\ncrates/saxo/Cargo.toml' ""
expect pass "brokers without a test environment" $'crates/binance/src/http.rs\ncrates/tektii/src/adapter.rs\ncrates/mock/src/lib.rs' ""
expect fail "saxo changed, empty body" $SAXO_SRC ""
expect pass "saxo changed, validated" $SAXO_SRC "$saxo"
expect pass "windows line endings" $SAXO_SRC "${saxo//$'\n'/$'\r\n'}"
expect fail "saxo changed, another broker validated" $SAXO_SRC "$alpaca"
expect fail "two brokers changed, one validated" $SAXO_SRC$'\ncrates/oanda/src/adapter.rs' "$saxo"
expect pass "two brokers changed, both validated" $SAXO_SRC$'\ncrates/oanda/src/adapter.rs' "$saxo"$'\n'"$oanda"
expect fail "core changed, nothing validated" crates/core/src/events/router.rs "All tests pass."
expect pass "core changed, one broker validated" crates/core/src/events/router.rs "$alpaca"
expect fail "main.rs changed, nothing validated" src/main.rs ""
expect fail "a mock is not the broker" $SAXO_SRC "$(block Saxo 'wiremock')"
expect fail "the live environment does not count" $SAXO_SRC "$(block Saxo 'Saxo live')"
expect fail "a mock that names the test environment" $SAXO_SRC "$(block Saxo 'wiremock replay of Saxo SIM')"
expect fail "a live account that names the test environment" $SAXO_SRC "$(block Saxo 'Saxo live (not SIM)')"
expect fail "no commit" $SAXO_SRC "$(grep -v Commit <<<"$saxo")"
expect fail "no output" $SAXO_SRC "$(grep -v POST <<<"$saxo")"
expect fail "the block is inside a comment" $SAXO_SRC "<!--"$'\n'"$saxo"$'\n'"-->"
expect fail "the block is inside a comment that is never closed" $SAXO_SRC "<!--"$'\n'"$saxo"
expect fail "the next section's evidence does not count" $SAXO_SRC $'### Saxo\n\n## Other\n'"$(tail -n +2 <<<"$saxo")"

exit $failed
