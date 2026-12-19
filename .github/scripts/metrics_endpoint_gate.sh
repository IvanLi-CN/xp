#!/usr/bin/env bash
# Verify one running node's read-only metrics publication surface.
#
# The three deployment forms differ only in how the process receives its credential, so the
# endpoint contract itself is shared: this script is the single assertion set the container,
# systemd and OpenRC legs run against whatever they started.
set -euo pipefail

base_url="${1:?base url}"
token="${2:?scrape plaintext}"
admin_token="${3:?admin plaintext}"

fail() {
    printf 'metrics endpoint gate: %s\n' "$*" >&2
    exit 1
}

body="$(mktemp)"
headers="$(mktemp)"
trap 'rm -f "$body" "$headers"' EXIT

# The request carries the registered static-console origin: without an Origin header the browser
# CORS middleware lets the request through untouched, so an `access-control-allow-origin` assertion
# would pass even if the metrics path had lost its CORS bypass.
status="$(curl -sS --connect-timeout 2 --max-time 10 -o "${body}" -D "${headers}" -w '%{http_code}' \
    -H "Authorization: Bearer ${token}" -H 'Origin: https://xp.ivanli.cc' \
    "${base_url}/api/metrics")"
[[ "${status}" == "200" ]] || fail "authenticated scrape answered ${status}"

grep -q '^# TYPE xp_metrics_info ' "$body" || fail "response lacks the frozen first family"
grep -q '^xp_metrics_capture_suspended' "$body" || fail "response lacks the capture state"
grep -q '^# TYPE xp_resource_' "$body" || fail "response lacks the resource domain families"

bytes="$(wc -c < "$body")"
(( bytes <= 46592 )) || fail "response body is ${bytes} bytes, above the frozen 46592-byte bound"
if grep -qi '^access-control-allow-origin:' "$headers"; then
    fail "response carries a browser CORS header"
fi
grep -qi '^cache-control: no-store' "$headers" || fail "response lacks Cache-Control: no-store"

status="$(curl -sS --connect-timeout 2 --max-time 10 -o /dev/null -w '%{http_code}' \
    -H "Authorization: Bearer ${admin_token}" "${base_url}/api/metrics")"
[[ "${status}" == "401" ]] || fail "the admin token must not authenticate a scrape (got ${status})"
status="$(curl -sS --connect-timeout 2 --max-time 10 -o /dev/null -w '%{http_code}' "${base_url}/api/metrics")"
[[ "${status}" == "401" ]] || fail "an anonymous scrape must be rejected (got ${status})"

# The capability report lands one settle interval after startup, so the directory is `[]` for the
# first seconds. Polling keeps the assertion falsifiable: a build that drops every target now fails
# here instead of matching the array shape of an empty list.
directory=''
for _ in $(seq 1 60); do
    directory="$(curl -sS --connect-timeout 2 --max-time 10 \
        -H "Authorization: Bearer ${token}" "${base_url}/api/metrics/targets")"
    grep -q '"__metrics_path__": *"/api/metrics"' <<<"${directory}" && break
    sleep 1
done
case "${directory}" in
    \[*) ;;
    *) fail "the scrape target directory is not a JSON array: ${directory}" ;;
esac
grep -q '"__metrics_path__": *"/api/metrics"' <<<"${directory}" ||
    fail "the scrape target directory never listed a target: ${directory}"

# The directory is the other machine path and must bypass browser CORS as well.
directory_status="$(curl -sS --connect-timeout 2 --max-time 10 -o /dev/null -D "${headers}" \
    -w '%{http_code}' -H "Authorization: Bearer ${token}" -H 'Origin: https://xp.ivanli.cc' \
    "${base_url}/api/metrics/targets")"
[[ "${directory_status}" == "200" ]] || fail "the target directory answered ${directory_status}"
if grep -qi '^access-control-allow-origin:' "${headers}"; then
    fail "the target directory carries a browser CORS header"
fi

printf 'metrics endpoint gate: ok (%s bytes)\n' "${bytes}"
