#!/bin/sh
# Application-level liveness for the default business site, not upstream readiness.
# When replacing the configuration, set ORBWEB_HEALTH_URL and ORBWEB_HEALTH_BODY
# to a dedicated HTTP endpoint and its expected body (or override HEALTHCHECK).
set -eu
body=$(curl --fail --silent --show-error --max-time 2 "${ORBWEB_HEALTH_URL:-http://127.0.0.1:8080/healthz}") || exit 1
[ "$body" = "${ORBWEB_HEALTH_BODY:-orbweb ok}" ]
