#!/usr/bin/env bash
# End-to-end check for the response cache: admission from Cache-Control, keying, bypass,
# revalidation, the object-size cap and LRU eviction. Run from the project root.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/cache.yaml
BASE=http://127.0.0.1:18180
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }

edit() { # edit FILE EXPR -- in-place editing, which `sed -i` spells differently on BSD and GNU
  local file=$1 expr=$2
  sed "$expr" "$file" > "$file.tmp" && mv "$file.tmp" "$file"
}

hdrs() { # hdrs PATH [HEADER]... -> response headers, folded to lower case
  local args=(-sS -m 10 -D - -o /tmp/orb_cache_body -H 'Host: cache.test')
  local h
  for h in "${@:2}"; do args+=(-H "$h"); done
  curl "${args[@]}" "$BASE$1" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]'
}
cache_state() { hdrs "$@" | sed -n 's/^x-cache: //p' | tr '[:lower:]' '[:upper:]'; }
# The last response's body is in this file; the counter inside it says whether the origin ran.
fetches() { grep -o '"fetches": [0-9]*' /tmp/orb_cache_body | cut -d' ' -f2; }
get() { # get PATH [HEADER]... -> leave the body in /tmp/orb_cache_body
  local args=(-sS -m 10 -o /tmp/orb_cache_body -H 'Host: cache.test')
  local h
  for h in "${@:2}"; do args+=(-H "$h"); done
  curl "${args[@]}" "$BASE$1" 2>/dev/null
}

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${E1:-}" ] && kill "$E1" 2>/dev/null
  [ -n "${DISKORB:-}" ] && kill "$DISKORB" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

# --- configuration ----------------------------------------------------------
[ "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" = 0 ] && ok "check accepts $CFG" || bad "check accepts $CFG" "non-zero exit"

cat > tmp/cache_bad1.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
        cache: {default_ttl: 2h, max_ttl: 1h}
YAML
out=$($BIN check -c tmp/cache_bad1.yaml 2>&1)
[ "$?" != 0 ] && has "check rejects default_ttl above max_ttl" "$out" 'exceeds `cache.max_ttl`' || bad "check rejects default_ttl above max_ttl" "exit 0: $out"

cat > tmp/cache_bad2.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
server: {cache: {max_bytes: 8x}}
sites: []
YAML
# 整句:`server.cache` 这个前缀单独钉没有意义(哪条 cache 错误都带它),钉全句才拦得住
# 「把六处字节大小的报错合并成一句」这类归一。
has "check rejects a bad cache size" "$($BIN check -c tmp/cache_bad2.yaml 2>&1)" \
  'server.cache: `max_bytes` unknown size unit `x` in `8x`'

# A misspelt key inside `cache:` must not silently mean "all defaults": `max_tll: 1h` used to
# deserialize as `max_ttl: 86400s`, which is a day of caching the operator never asked for.
cat > tmp/cache_bad4.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
        cache: {max_tll: 1h}
YAML
[ "$($BIN check -c tmp/cache_bad4.yaml >/dev/null 2>&1; echo $?)" != 0 ] \
  && ok "check rejects a misspelt cache key" || bad "check rejects a misspelt cache key" "exit 0"
cat > tmp/cache_bad5.yaml <<'YAML'
server: {cache: {max_byte: 64m}}
listen: [{id: web, addr: "127.0.0.1:18199"}]
sites: []
YAML
[ "$($BIN check -c tmp/cache_bad5.yaml >/dev/null 2>&1; echo $?)" != 0 ] \
  && ok "check rejects a misspelt server.cache key" || bad "check rejects a misspelt server.cache key" "exit 0"

# An object cap above the whole budget can never be admitted, so `check` says so up front.
cat > tmp/cache_bad6.yaml <<'YAML'
server: {cache: {max_bytes: 1m, max_object_size: 4m}}
listen: [{id: web, addr: "127.0.0.1:18199"}]
sites: []
YAML
has "check rejects an object cap above the budget" "$($BIN check -c tmp/cache_bad6.yaml 2>&1)" 'exceeds `max_bytes`'

# A stale-while-revalidate window longer than max_ttl is clamped, not refused: a warning.
cat > tmp/cache_warn.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
        cache: {max_ttl: 1h, stale_while_revalidate: 1d}
YAML
[ "$($BIN check -c tmp/cache_warn.yaml >/dev/null 2>&1; echo $?)" = 0 ] \
  && ok "a clamped stale window still checks out" || bad "a clamped stale window still checks out" "non-zero exit"
has "check says the stale window is clamped" "$($BIN check -c tmp/cache_warn.yaml 2>&1)" 'stale_while_revalidate'

# `cache` on a `return` location is accepted but pointless: it warns.
out=$($BIN check -c $CFG 2>&1); want "check still accepts the config" "$?" "0"
has "check warns that cache does nothing for a return location" "$out" 'has no effect here'

# --- live proxy -------------------------------------------------------------
python3 tmp/echo.py 19101 echo & E1=$!
$BIN run -c $CFG > tmp/cache_run.log 2>&1 & ORB=$!
# 同上:000 是没起来,502 是后端没起来,都不算就绪。
for _ in $(seq 40); do
  case "$(curl -sS -m 1 -o /dev/null -w '%{http_code}' -H 'Host: cache.test' "$BASE/local")" in
    000|502) ;;
    *) break ;;
  esac
  sleep 0.25
done

# --- admission follows the origin ------------------------------------------
want "first request is a miss" "$(cache_state '/hit?cc=max-age=60')" "MISS"
n1=$(fetches)
want "second request is a hit" "$(cache_state '/hit?cc=max-age=60')" "HIT"
want "the hit came from the store, not the origin" "$(fetches)" "$n1"
has "a stored response says how old it is" "$(hdrs '/hit?cc=max-age=60')" 'age:'

want "no-store is never stored" "$(cache_state '/hit?cc=no-store')" "MISS"
m1=$(fetches)
want "no-store asks the origin again" "$(cache_state '/hit?cc=no-store')" "MISS"
[ "$(fetches)" != "$m1" ] && ok "no-store reached the origin twice" || bad "no-store reached the origin twice" "fetches stayed $(fetches)"

for directive in private no-cache,max-age=0 max-age=0; do
  want "origin refusal '$directive' is not served from the store" "$(cache_state "/hit?cc=$directive")" "MISS"
  want "origin refusal '$directive' misses twice" "$(cache_state "/hit?cc=$directive")" "MISS"
done

# `/vary` rather than `/hit`: that location's key covers `Origin` and nothing else, so a `Vary`
# naming Accept-Encoding is genuinely uncovered. The `/` location now compresses, and a compressing
# location covers that field by definition -- see the gzip section at the end.
want "Vary is refused without variance keys" "$(cache_state '/vary?cc=max-age=60&vary=Accept-Encoding')" "MISS"
want "Vary is refused every time" "$(cache_state '/vary?cc=max-age=60&vary=Accept-Encoding')" "MISS"

want "a 500 is not stored" "$(cache_state /dead)" "MISS"
want "a 500 misses again" "$(cache_state /dead)" "MISS"

# --- the origin's own revalidation -----------------------------------------
want "no-cache is a miss the first time" "$(cache_state '/hit?cc=no-cache&etag=1')" "MISS"
r1=$(fetches)
want "no-cache revalidates instead of refetching" "$(cache_state '/hit?cc=no-cache&etag=1')" "REVALIDATED"
want "the revalidation was a 304, not a new body" "$(fetches)" "$r1"

# --- the client's own Cache-Control -----------------------------------------
# A browser refresh sends `Cache-Control: no-cache`: the stored body must not answer it.
cache_state '/hit?cc=max-age=600' >/dev/null
want "the object is cached first" "$(cache_state '/hit?cc=max-age=600')" "HIT"
c1=$(fetches)
want "a client saying no-cache bypasses the store" "$(cache_state '/hit?cc=max-age=600' 'Cache-Control: no-cache')" "BYPASS"
[ "$(fetches)" != "$c1" ] && ok "no-cache reached the origin" || bad "no-cache reached the origin" "fetches stayed $(fetches)"
want "max-age=0 from the client also bypasses" "$(cache_state '/hit?cc=max-age=600' 'Cache-Control: max-age=0')" "BYPASS"
want "the next plain request hits again" "$(cache_state '/hit?cc=max-age=600')" "HIT"

# --- Expires without Cache-Control ------------------------------------------
# `cache: true` sets no `default_ttl`, so before this the response was never storable even though
# the origin had said when it expires.
want "an Expires-only response misses first" "$(cache_state '/hit?cc=&expires=600')" "MISS"
e1=$(fetches)
want "and then hits" "$(cache_state '/hit?cc=&expires=600')" "HIT"
want "the Expires entry came from the store" "$(fetches)" "$e1"

# --- stale-while-revalidate -------------------------------------------------
# Only reachable with a cache-key lock: without one pingora never enters the serve-stale branch.
# Origin Date has second precision: max-age=1 can leave almost no freshness after a refresh, so
# sleeping 0.6s after it can legitimately see another stale entry. Three seconds still expires
# quickly but leaves at least two seconds for observing a completed refresh regardless of Date.
swr='/hit?cc=max-age=3,stale-while-revalidate=30'
want "a short-lived object misses" "$(cache_state "$swr")" "MISS"
want "and hits while fresh" "$(cache_state "$swr")" "HIT"
s1=$(fetches)
sleep 3.2
want "expired but inside the stale window is served stale" "$(cache_state "$swr")" "STALE"
want "the stale response kept the original body" "$(fetches)" "$s1"
# Poll only while refresh is in progress rather than guessing when the origin has finished.
swr_state=STALE
for _ in $(seq 20); do
  sleep 0.1
  swr_state=$(cache_state "$swr")
  [ "$swr_state" = STALE ] || break
done
want "the background refresh refilled it" "$swr_state" "HIT"
want "the refreshed entry came from the origin once more" "$(fetches)" "$((s1 + 1))"

# --- what the location decides ---------------------------------------------
want "no Cache-Control is not stored by default" "$(cache_state /hit)" "MISS"
want "no Cache-Control misses again" "$(cache_state /hit)" "MISS"
want "default_ttl stores what the origin leaves silent" "$(cache_state '/size?n=200')" "MISS"
want "default_ttl then serves from the store" "$(cache_state '/size?n=200')" "HIT"

# --- bypasses ---------------------------------------------------------------
want "Authorization is not served from the store" "$(cache_state '/hit?cc=max-age=60' 'Authorization: Basic eA==')" "BYPASS"
a1=$(fetches)
want "Authorization bypasses every time" "$(cache_state '/hit?cc=max-age=60' 'Authorization: Basic eA==')" "BYPASS"
[ "$(fetches)" != "$a1" ] && ok "Authorization reached the origin" || bad "Authorization reached the origin" "fetches stayed $(fetches)"
want "a credential never fills the store" "$(cache_state '/hit?cc=max-age=60')" "HIT"

post=$(curl -sS -m 10 -D - -o /dev/null -X POST -H 'Host: cache.test' "$BASE/hit?cc=max-age=60" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]')
has "a POST is not cached" "$post" 'x-cache: bypass'
want "a location without cache sends no X-Cache" "$(cache_state /nocache)" ""
want "a return location sends no X-Cache" "$(cache_state /local)" ""

# --- keys -------------------------------------------------------------------
want "a different query is a different entry" "$(cache_state '/hit?cc=max-age=60&a=1')" "MISS"
want "the first query still hits" "$(cache_state '/hit?cc=max-age=60')" "HIT"
want "the second query then hits" "$(cache_state '/hit?cc=max-age=60&a=1')" "HIT"
want "a different Host is a different entry" "$(curl -sS -m 10 -D - -o /dev/null -H 'Host: twin.test' "$BASE/hit?cc=max-age=60" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]' | sed -n 's/^x-cache: //p' | tr '[:lower:]' '[:upper:]')" "MISS"

# --- `Vary`: one URL, one entry per variant ---------------------------------
# Every origin fetch bumps the counter inside the backend's body, so a body that repeats is a body
# that came out of the store, and a body that differs is a second entry rather than a shared one.
VARY='/vary?slot=v&cc=max-age=60&vary=Origin'
want "a varying response is stored for the first variant" "$(cache_state "$VARY" 'Origin: https://a.test')" "MISS"
body_a=$(cat /tmp/orb_cache_body)
want "and served to the same variant" "$(cache_state "$VARY" 'Origin: https://a.test')" "HIT"
want "with the body it was stored with" "$(cat /tmp/orb_cache_body)" "$body_a"
want "a second variant is its own entry" "$(cache_state "$VARY" 'Origin: https://b.test')" "MISS"
body_b=$(cat /tmp/orb_cache_body)
[ "$body_b" != "$body_a" ] \
  && ok "with an answer of its own" \
  || bad "with an answer of its own" "both variants said $body_a"
want "and then hits on its own" "$(cache_state "$VARY" 'Origin: https://b.test')" "HIT"
want "with the body it was stored with" "$(cat /tmp/orb_cache_body)" "$body_b"
want 'no `Origin` at all is a third variant' "$(cache_state "$VARY")" "MISS"
body_none=$(cat /tmp/orb_cache_body)
{ [ "$body_none" != "$body_a" ] && [ "$body_none" != "$body_b" ]; } \
  && ok "which fetched instead of inheriting an answer" \
  || bad "which fetched instead of inheriting an answer" "$body_none"
want "which then hits too" "$(cache_state "$VARY")" "HIT"
want "with the body it was stored with" "$(cat /tmp/orb_cache_body)" "$body_none"

# A field the location does not key on would make the stored answer someone else's.
want 'a `Vary` the key does not cover is not stored' "$(cache_state '/vary?slot=u&cc=max-age=60&vary=Accept-Encoding')" "MISS"
want "and misses again" "$(cache_state '/vary?slot=u&cc=max-age=60&vary=Accept-Encoding')" "MISS"
want '`Vary: *` is not stored either' "$(cache_state '/vary?slot=s&cc=max-age=60&vary=*')" "MISS"
want "nor a second time" "$(cache_state '/vary?slot=s&cc=max-age=60&vary=*')" "MISS"

# `check` refuses a header name it could not put in a key.
cat > tmp/cache_bad7.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
        cache: {default_ttl: 60s, vary: ["bad name"]}
YAML
has 'check rejects a `vary` entry that is not a header name' "$($BIN check -c tmp/cache_bad7.yaml 2>&1)" 'is not a header name'

# --- size cap and eviction --------------------------------------------------
want "a body over max_object_size is not stored" "$(cache_state '/size?n=40000')" "MISS"
get '/size?n=40000' >/dev/null
want "and misses again" "$(cache_state '/size?n=40000')" "MISS"

want "first 20k object is stored" "$(cache_state '/size?n=20000&slot=1')" "MISS"
get '/size?n=20000&slot=1' >/dev/null
want "first 20k object hits" "$(cache_state '/size?n=20000&slot=1')" "HIT"
get '/size?n=20000&slot=2' >/dev/null
get '/size?n=20000&slot=3' >/dev/null
want "the budget evicted the coldest entry" "$(cache_state '/size?n=20000&slot=1')" "MISS"
want "the newest entry survived eviction" "$(cache_state '/size?n=20000&slot=3')" "HIT"

# --- purge ------------------------------------------------------------------
ADMIN=http://127.0.0.1:18188
AUTH='Authorization: Bearer cache-check-pass'
purge() { # purge JSON -> response body
  curl -sS -m 10 -X POST "$ADMIN/cache/purge" -H "$AUTH" -H 'Content-Type: application/json' -d "$1" 2>/dev/null
}
purge_code() {
  curl -sS -m 10 -o /dev/null -w '%{http_code}' -X POST "$ADMIN/cache/purge" -H "$AUTH" \
    -H 'Content-Type: application/json' -d "$1" 2>/dev/null
}
purged() { echo "$1" | sed -n 's/.*"purged":\([0-9]*\).*/\1/p'; }

get '/hit?cc=max-age=60&slot=purge' >/dev/null
want "the purge target is stored first" "$(cache_state '/hit?cc=max-age=60&slot=purge')" "HIT"
want "a purge reports the entry it took" \
  "$(purged "$(purge '{"url":"http://cache.test/hit?cc=max-age=60&slot=purge"}')")" "1"
want "a purged URL goes back to the origin" "$(cache_state '/hit?cc=max-age=60&slot=purge')" "MISS"

get '/hit?cc=max-age=60&slot=purge' >/dev/null
want "a prefix purge takes the subtree" \
  "$(purged "$(purge '{"prefix":"http://cache.test/hit?cc=max-age=60&slot="}')")" "1"
want "and the entry really went" "$(cache_state '/hit?cc=max-age=60&slot=purge')" "MISS"

# Variants share the URL half of the key, which is what a purge is asked for: one call, all three.
# Re-store them first; the eviction test above filled the budget in between.
PVARY='/vary?slot=purge&cc=max-age=60&vary=Origin'
cache_state "$PVARY" 'Origin: https://a.test' >/dev/null
cache_state "$PVARY" 'Origin: https://b.test' >/dev/null
cache_state "$PVARY" >/dev/null
want "a purge takes every variant of a URL" \
  "$(purged "$(purge '{"url":"http://cache.test/vary?slot=purge&cc=max-age=60&vary=Origin"}')")" "3"
want "and the variant really went" "$(cache_state "$PVARY" 'Origin: https://a.test')" "MISS"

# A site purge asks the routing table which hosts belong to a name, so it takes the twin site's
# entries and leaves this one's alone. Clear whatever the tests above left under `twin.test` first:
# the count below has to be exact.
purge '{"site":"twin"}' >/dev/null
curl -sS -m 10 -o /dev/null -H 'Host: twin.test' "$BASE/hit?cc=max-age=60&slot=twin1" 2>/dev/null
curl -sS -m 10 -o /dev/null -H 'Host: twin.test' "$BASE/hit?cc=max-age=60&slot=twin2" 2>/dev/null
get '/hit?cc=max-age=60&slot=cache1' >/dev/null
want "a site purge takes every entry of that site" \
  "$(purged "$(purge '{"site":"twin"}')")" "2"
want "and leaves the other site's entry alone" "$(cache_state '/hit?cc=max-age=60&slot=cache1')" "HIT"
want "a twin entry really went" "$(curl -sS -m 10 -D - -o /dev/null -H 'Host: twin.test' "$BASE/hit?cc=max-age=60&slot=twin1" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]' | sed -n 's/^x-cache: //p' | tr '[:lower:]' '[:upper:]')" "MISS"
want "a site name nothing answers is refused by name" "$(purge_code '{"site":"nosuch"}')" "422"
has "and says which names there are" "$(purge '{"site":"nosuch"}')" 'no site named `nosuch`'
want "a site and a URL in one call is refused" \
  "$(purge_code '{"url":"http://cache.test/hit","site":"twin"}')" "422"
# 「整个缓存」:一次调用清掉所有站点存下的东西,不必先问 `GET /status` 这台进程服务哪些名字。
curl -sS -m 10 -o /dev/null -H 'Host: twin.test' "$BASE/hit?cc=max-age=60&slot=all1" 2>/dev/null
get '/hit?cc=max-age=60&slot=all2' >/dev/null
all_body="$(purge '{"all":true}')"
all_purged="$(purged "$all_body")"
if [ "${all_purged:-0}" -ge 2 ]; then
  ok "an all purge takes what every site stores ($all_purged entries)"
else
  bad "an all purge takes what every site stores" "got $all_purged, want >= 2"
fi
want "and leaves nothing stored" \
  "$(echo "$all_body" | sed -n 's/.*"entries_left":\([0-9]*\).*/\1/p')" "0"
want "a purged-away entry serves from the origin again" "$(cache_state '/hit?cc=max-age=60&slot=all2')" "MISS"
want "all: false is not a target" "$(purge_code '{"all":false}')" "422"
has "and the refusal now lists the fourth target too" "$(purge '{}')" 'or `all` (everything this process stores)'

want "purging a URL that was never stored says zero" \
  "$(purged "$(purge '{"url":"http://cache.test/nothing-stored-here"}')")" "0"
want "a target without a scheme is refused" "$(purge_code '{"url":"/hit"}')" "422"
has  "and says what a key looks like" "$(purge '{"url":"/hit"}')" 'has to start with'
want "url and prefix together is refused" "$(purge_code '{"url":"http://cache.test/","prefix":"http://cache.test/"}')" "422"
want "an empty body is refused" "$(purge_code '{}')" "422"
want "a purge without the password is 401" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -X POST "$ADMIN/cache/purge" -H 'Content-Type: application/json' -d '{"prefix":"http://cache.test/"}' 2>/dev/null)" "401"

want "status reports what the cache holds" \
  "$(curl -sS -m 10 "$ADMIN/status" -H "$AUTH" 2>/dev/null | sed -n 's/.*"budget":\([0-9]*\).*/\1/p')" "49152"

# --- stale-if-error: a failing origin does not take the answer with it ------
# The shared backend has to be the thing that fails, so this section runs last and stops it.
SIE='/sie?cc=max-age=2&slot=sie'
PLAIN='/hit?cc=max-age=2&slot=sieplain'
ORIGIN='/hit?cc=max-age=2,stale-if-error=600&slot=sieorigin'
# `proxy-revalidate` rather than `must-revalidate`: it closes the window the same way (RFC 9111
# §4.2.4) without also forcing the entry to be revalidated on every reuse, which would make it
# impossible to tell "the window is closed" from "there was never an entry".
OVERRIDE='/hit?cc=max-age=2,proxy-revalidate,stale-if-error=600&slot=sieoverride'
cache_state "$SIE" >/dev/null
cache_state "$PLAIN" >/dev/null
cache_state "$ORIGIN" >/dev/null
cache_state "$OVERRIDE" >/dev/null
want "the three targets with a window are stored" \
  "$(cache_state "$SIE")$(cache_state "$PLAIN")$(cache_state "$ORIGIN")" "HITHITHIT"
want "and so is the one whose override closes the window" "$(cache_state "$OVERRIDE")" "HIT"
get "$SIE" >/dev/null
body_sie=$(cat /tmp/orb_cache_body)
sleep 2.4  # every one of them is past `max-age=2` now
kill "$E1"
want "the location's window answers when the origin says nothing" "$(cache_state "$SIE")" "STALE"
want "with the body that was stored" "$(cat /tmp/orb_cache_body)" "$body_sie"
has "and says how old it is" "$(hdrs "$SIE")" 'age:'
want "the origin's own window works on a location that set none" "$(cache_state "$ORIGIN")" "STALE"
want "an override in the response closes the window" "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: cache.test' "$BASE$OVERRIDE" 2>/dev/null)" "502"
want "and a location with no window gives the client the failure" "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: cache.test' "$BASE$PLAIN" 2>/dev/null)" "502"
want "a request for something never stored is still a plain failure" "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: cache.test' "$BASE/sie?cc=max-age=60&slot=never" 2>/dev/null)" "502"

# `check` warns about a window the entry can never be old enough to need.
cat > tmp/cache_bad8.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
        cache: {default_ttl: 60s, max_ttl: 1h, stale_if_error: 2h}
YAML
has 'check warns that a `stale_if_error` over `max_ttl` is clamped' "$($BIN check -c tmp/cache_bad8.yaml 2>&1)" 'stale_if_error'

# --- gzip: what the first reader gets is what the store keeps ----------------
# The compressor's own rules (a text-ish content type, at least 20 bytes, and the first coding the
# client names has to be one it produces) are pingora's business. What is orbweb's promise, and
# what these check: the stored entry belongs to one coding, a client that asked for another never
# sees it, and a body that came back through `--compressed` is a stream whose footer arrived.
# The stale-if-error section above took the backend down on purpose and left it down; the checks
# here need one, and nothing after them looks at the store again.
python3 tmp/echo.py 19101 echo & E1=$!
# `-f`, not just a successful exit: while the backend is still binding, the proxy answers the probe
# with a 502 and `curl` exits 0 on that, so without it the loop breaks on the first proxy answer and
# the checks below run against a backend that is not listening yet.
for _ in $(seq 40); do
  curl -fsS -m 2 -o /dev/null "$BASE/hit?slot=gzipwake" 2>/dev/null && break
  sleep 0.25
done
GZ="/hit?cc=max-age=60&slot=gzip1"
hasnt() { case "$2" in *"$3"*) bad "$1" "unexpected '$3' in: $2";; *) ok "$1";; esac; }
get_gz() { # get_gz PATH -> leave the decompressed body in /tmp/orb_cache_body
  curl -sS -m 10 --compressed -o /tmp/orb_cache_body -H 'Host: cache.test' \
    -H 'Accept-Encoding: gzip' "$BASE$1" 2>/dev/null
}
head_gz() { # head_gz PATH -> response headers of a HEAD request that asks for gzip
  curl -sSI -m 10 -H 'Host: cache.test' -H 'Accept-Encoding: gzip' "$BASE$1" 2>/dev/null \
    | tr -d '\r' | tr '[:upper:]' '[:lower:]'
}
has "a gzip client is told the body is gzip" "$(hdrs "$GZ" 'Accept-Encoding: gzip')" "content-encoding: gzip"
has "and that the answer depends on Accept-Encoding" "$(hdrs "$GZ" 'Accept-Encoding: gzip')" "vary: accept-encoding"
has "and it is streamed, not measured" "$(hdrs "$GZ" 'Accept-Encoding: gzip')" "transfer-encoding: chunked"
hasnt "the length the backend promised is gone" "$(hdrs "$GZ" 'Accept-Encoding: gzip')" "content-length:"
get_gz "$GZ"
FIRST_GZ=$(fetches)
has "the compressed body decodes back to what the backend wrote" "$(cat /tmp/orb_cache_body)" '"backend": "echo"'
want "a second gzip reader is served from the store" "$(cache_state "$GZ" 'Accept-Encoding: gzip')" "HIT"
get_gz "$GZ"
want "and the stored bytes are the compressed ones, decoded by the same client" "$(fetches)" "$FIRST_GZ"
has "which still decode" "$(cat /tmp/orb_cache_body)" '"backend": "echo"'
want "a client that cannot take gzip gets its own entry" "$(cache_state "$GZ" 'Accept-Encoding: br')" "MISS"
hasnt "and is never handed gzip bytes" "$(hdrs "$GZ" 'Accept-Encoding: br')" "content-encoding: gzip"
# 后端自己协商编码时,那层编码属于问它的那次请求,不属于下一个读条目的人:编码维度粗到只剩
# gzip / 不 gzip,`Accept-Encoding: br` 存下的 br 体就会被发给一个连编码都没提的客户端。
BE="/hit?cc=max-age=60&slot=backendce&ce=br"
want "a backend's own coding is stored for the client that asked for it" \
  "$(cache_state "$BE" 'Accept-Encoding: br')" "MISS"
has "and stays on that response" "$(hdrs "$BE" 'Accept-Encoding: br')" "content-encoding: br"
want "the same ask is a hit" "$(cache_state "$BE" 'Accept-Encoding: br')" "HIT"
# 没提编码的客户端另起一条:它要是撞上上面那条,拿到的就是一身自己没要的 brotli
want "and a client that named no coding is not the next reader of it" \
  "$(cache_state "$BE" 'Accept-Encoding: ')" "MISS"
want "which is then its own entry" "$(cache_state "$BE" 'Accept-Encoding: ')" "HIT"
# 键的这一维是「这个客户端能解哪些编码」,不是「orbweb 会给它压成哪一档」:命中不过压缩器,
# 后端强制 gzip 存在 `br, gzip` 那一档,只接受 br 的客户端既不能复用它,也不能接收后端的 gzip。
BEG="/coded?cc=max-age=60&slot=backendce2&ce=gzip"
want "a backend's gzip is stored for the pair that asked for it" \
  "$(cache_state "$BEG" 'Accept-Encoding: br, gzip')" "MISS"
has "and it really is the backend's gzip" "$(hdrs "$BEG" 'Accept-Encoding: br, gzip')" "content-encoding: gzip"
beg_status=$(curl -sS -m 10 -D /tmp/orb_cache_headers -o /tmp/orb_cache_body -w '%{http_code}' \
  -H 'Host: cache.test' -H 'Accept-Encoding: br' "$BASE$BEG" 2>/dev/null)
want "a brotli-only client is refused the backend's forced gzip" "$beg_status" "406"
hasnt "the refusal carries no gzip content encoding" \
  "$(tr -d '\r' < /tmp/orb_cache_headers | tr '[:upper:]' '[:lower:]')" 'content-encoding: gzip'
hasnt "the refusal does not expose the backend body" "$(cat /tmp/orb_cache_body)" '"backend": "echo"'
want "the compatible cached gzip remains available" \
  "$(cache_state "$BEG" 'Accept-Encoding: br, gzip')" "HIT"
hasnt "and neither is a client that names no coding at all" "$(hdrs "$GZ")" "content-encoding:"
has "naming gzip after a coding the compressor does not know still asks for gzip" \
  "$(hdrs "$GZ" 'Accept-Encoding: deflate, gzip;q=1.0')" "content-encoding: gzip"
# 保留原始协商字段:即使 orbweb 选的编码相同,不同的原始请求也不假定后端会选相同表示。
CD="/coded?cc=max-age=60&slot=coding"
want "the first reader of a coding stores its own body" \
  "$(cache_state "$CD" 'Accept-Encoding: gzip, br')" "MISS"
has "and that body is brotli, though the client wrote gzip first" \
  "$(hdrs "$CD" 'Accept-Encoding: gzip, br')" 'content-encoding: br'
want "a differently ordered negotiation has its own entry" \
  "$(cache_state "$CD" 'Accept-Encoding: br, gzip')" "MISS"
want "and the same negotiation can reuse it" \
  "$(cache_state "$CD" 'Accept-Encoding: br, gzip')" "HIT"
want "one that named only gzip gets a different body, so a different entry" \
  "$(cache_state "$CD" 'Accept-Encoding: gzip')" "MISS"
want "and zstd a third entry" "$(cache_state "$CD" 'Accept-Encoding: zstd')" "MISS"
has "each entry describes the coding it actually holds" \
  "$(hdrs "$CD" 'Accept-Encoding: zstd')" 'content-encoding: zstd'
has "a strong ETag is weakened by the transformation" \
  "$(hdrs '/hit?cc=max-age=60&slot=gzetag&etag=1' 'Accept-Encoding: gzip')" 'etag: w/"'
has "the mapping form of gzip compresses too" \
  "$(hdrs '/gz9/hit?slot=gz9' 'Accept-Encoding: gzip')" "content-encoding: gzip"
hasnt "and compressing where nothing is stored says nothing about X-Cache" \
  "$(hdrs '/gz9/hit?slot=gz9' 'Accept-Encoding: gzip')" "x-cache:"
# `/gz9` stores nothing, so this is the encoder's own answer and not a stored entry's headers
# being replayed: a HEAD has no body, and `Content-Encoding` over bytes that never arrive is a
# promise the response cannot keep.
hasnt "a HEAD gets no Content-Encoding over a body that never arrives" \
  "$(head_gz '/gz9/hit?slot=gz9head')" "content-encoding:"

cat > tmp/cache_bad9.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
        gzip: {level: 0}
YAML
out=$($BIN check -c tmp/cache_bad9.yaml 2>&1)
[ "$?" != 0 ] && has "check rejects gzip.level 0" "$out" '`gzip.level` must be 1..=9' \
  || bad "check rejects gzip.level 0" "exit 0: $out"

# 另外两种编码各有各的刻度,越界的样子也各有各的数:11 与 22 是那两个压缩器的上限。
cat > tmp/cache_bad10.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
        brotli: {level: 12}
        zstd: {level: 23}
YAML
out=$($BIN check -c tmp/cache_bad10.yaml 2>&1)
[ "$?" != 0 ] && has "check rejects brotli.level 12" "$out" '`brotli.level` must be 1..=11' \
  || bad "check rejects brotli.level 12" "exit 0: $out"
has "and zstd.level 23" "$out" '`zstd.level` must be 1..=22'
cat > tmp/cache_bad11.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
        brotli: {level: 0}
YAML
out=$($BIN check -c tmp/cache_bad11.yaml 2>&1)
[ "$?" != 0 ] && has 'and brotli.level 0 (off is brotli: false, not level 0)' "$out" '`brotli.level` must be 1..=11' \
  || bad 'and brotli.level 0' "exit 0: $out"
# 三种编码都真起来了:bool 形式取各自的默认档,映射形式覆盖它
has "brotli and zstd parse in both forms" \
  "$($BIN check -c tmp/cache.yaml 2>&1)" 'is valid'

cat > tmp/cache_warn1.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        return: {status: 200, body: "x\n"}
        gzip: true
        brotli: true
YAML
has 'check warns that gzip on a self-answering location compresses nothing' \
  "$($BIN check -c tmp/cache_warn1.yaml 2>&1)" 'a `return` location has neither'
# 点名点到具体哪几个键:三个键长得很像,只说「你配的压缩没用上」不够定位
has 'and it names every coding that is pointless there' \
  "$($BIN check -c tmp/cache_warn1.yaml 2>&1)" '`gzip`, `brotli` compress the bytes'

# --- the disk backend: bodies in files, a restart starts warm ---------------
# `server.cache.dir` moves the bodies out of the process, which is the only way a cache outlives a
# restart. Everything below is about that: the files exist, a new process reads them, and nothing
# that was written has to be thrown away on the way back in.
DISK=tmp/cache_disk_dir
DCFG=tmp/cache_disk.yaml
DBASE=http://127.0.0.1:18192
DADMIN=http://127.0.0.1:18193
DURL='/hit?cc=max-age=600&disk=1'
# The same URL asked for with `Accept-Encoding: gzip`: the stored variant is then the compressed
# bytes, streamed rather than measured (`transfer-encoding: chunked`, no `Content-Length`), which is
# the other half of what a rebuild has to decide -- a body with no promised length is trusted, not
# thrown away. `slot` gives this test a key of its own, as everywhere else in this script.
CURL2='/hit?cc=max-age=600&slot=gzdisk'
dstate() { # dstate PATH -> X-Cache from the disk-backed process
  local args=(-sS -m 10 -D - -o /tmp/orb_cache_body -H 'Host: cache.test')
  local h
  for h in "${@:2}"; do args+=(-H "$h"); done
  curl "${args[@]}" "$DBASE$1" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]' | sed -n 's/^x-cache: //p' | tr '[:lower:]' '[:upper:]'
}
dfiles() { find "$DISK" -type f -not -path "$DISK/tmp/*" 2>/dev/null | wc -l | tr -d ' '; }
denc() { # denc PATH HEADER... -> the response's content-encoding, or empty
  local args=(-sS -m 10 -D - -o /dev/null -H 'Host: cache.test')
  local h
  for h in "${@:2}"; do args+=(-H "$h"); done
  curl "${args[@]}" "$DBASE$1" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]' | sed -n 's/^content-encoding: //p'
}
dstart() { # dstart LOGFILE -> start the disk-backed process and wait for it
  $BIN run -c $DCFG > "$1" 2>&1 & DISKORB=$!
  # /local 是本地答复,只当「进程在听」的探针;但仍要把连接失败(000)与上游不可用(502)分开。
  for _ in $(seq 40); do
    case "$(curl -sS -m 1 -o /dev/null -w '%{http_code}' -H 'Host: cache.test' "$DBASE/local")" in
      000|502) ;;
      *) break ;;
    esac
    sleep 0.25
  done
}
cat > $DCFG <<'YAML'
server:
  threads: 1
  daemon: false
  pid_file: /tmp/orbweb_cache_disk.pid
  upgrade_sock: /tmp/orbweb_cache_disk.sock
  error_log: tmp/cache_disk_error.log
  cache:
    max_bytes: 1m
    max_object_size: 64k
    dir: tmp/cache_disk_dir
  admin:
    listen: 127.0.0.1:18193
    password: cache-check-pass
listen:
  - id: web
    addr: "127.0.0.1:18192"
upstreams:
  echo:
    servers: ["127.0.0.1:19101"]
sites:
  - name: cache
    server_names: [cache.test, twin.test]
    listen: [web]
    locations:
      - path: /local
        return: {status: 200, body: "local\n"}
      # `gzip` alongside `cache`, because the two interact on disk as much as in memory: what the
      # compressor hands the first reader is what the file has to hold, and what a rebuild has to
      # believe about its length.
      - path: /
        upstream: echo
        cache: true
        gzip: true
YAML
[ "$($BIN check -c $DCFG >/dev/null 2>&1; echo $?)" = 0 ] && ok "check accepts a disk-backed cache" || bad "check accepts a disk-backed cache" "non-zero exit"
has "and says nothing about a directory it will create" "$($BIN check -c $DCFG 2>&1)" 'is valid'

rm -rf "$DISK"
dstart tmp/cache_disk_run.log
want "the disk-backed process stores a first response" "$(dstate "$DURL")" "MISS"
n1=$(fetches)
want "and hits on the second request" "$(dstate "$DURL")" "HIT"
[ "$(dfiles)" -ge 1 ] && ok "the body is a file under \`dir\`" || bad "the body is a file under \`dir\`" "$(dfiles) files in $DISK"
[ "$(find "$DISK/tmp" -type f 2>/dev/null | wc -l | tr -d ' ')" = 0 ] \
  && ok "the temporary file was renamed away, not left behind" || bad "the temporary file was renamed away, not left behind" "$(find "$DISK/tmp" -type f | wc -l)"

want "a gzipped variant is stored too" "$(dstate "$CURL2" 'Accept-Encoding: gzip')" "MISS"
want "gzip is what came back" "$(denc "$CURL2" 'Accept-Encoding: gzip')" "gzip"
want "and the variant hits" "$(dstate "$CURL2" 'Accept-Encoding: gzip')" "HIT"

# Restart: the point of the whole exercise.
kill "$DISKORB" 2>/dev/null; wait "$DISKORB" 2>/dev/null
dstart tmp/cache_disk_restart.log
want "a restart serves the body from disk" "$(dstate "$DURL")" "HIT"
[ "$(fetches)" = "$n1" ] && ok "the restarted hit never reached the origin" || bad "the restarted hit never reached the origin" "fetches went $n1 -> $(fetches)"
has "the restart says how many entries it read back" "$(cat tmp/cache_disk_restart.log)" 'cache: 2 stored responses'
want "the gzipped variant comes back gzipped" "$(dstate "$CURL2" 'Accept-Encoding: gzip')" "HIT"
want "and it is still the compressed bytes" "$(denc "$CURL2" 'Accept-Encoding: gzip')" "gzip"
[ "$(grep -c 'dropping cached' tmp/cache_disk_restart.log)" = 0 ] \
  && ok "nothing written by the first process was refused" || bad "nothing written by the first process was refused" "$(grep 'dropping cached' tmp/cache_disk_restart.log | head -2)"

# A purge of the rebuilt store takes the file with it, not only the index entry.
before=$(dfiles)
curl -sS -m 5 -X POST -H "Authorization: Bearer cache-check-pass" -H 'Content-Type: application/json' \
     -d "{\"url\":\"http://cache.test$DURL\"}" $DADMIN/cache/purge >/dev/null
[ "$(dfiles)" = "$((before - 1))" ] && ok "a purge deletes the file" || bad "a purge deletes the file" "$before -> $(dfiles) files"
want "and the next request refetches" "$(dstate "$DURL")" "MISS"
kill "$DISKORB" 2>/dev/null; wait "$DISKORB" 2>/dev/null

# The two ways this key is configured wrong, both said before the process starts.
cat > tmp/cache_bad12.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
server: {cache: {dir: tmp/cache_check.sh}}
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
YAML
out=$($BIN check -c tmp/cache_bad12.yaml 2>&1)
[ "$?" != 0 ] && has "check rejects a dir that is a file" "$out" 'is not a directory' || bad "check rejects a dir that is a file" "exit 0: $out"

cat > tmp/cache_bad13.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18199"}]
server: {cache: {max_bytes: 0, max_object_size: 0, dir: tmp/cache_disk_dir}}
upstreams: {echo: {servers: ["127.0.0.1:19101"]}}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        upstream: echo
YAML
out=$($BIN check -c tmp/cache_bad13.yaml 2>&1)
[ "$?" = 0 ] && has "check warns that a dir beside max_bytes 0 stores nothing" "$out" 'names a directory but `max_bytes` is 0' \
  || bad "check warns that a dir beside max_bytes 0 stores nothing" "exit $?: $out"
rm -f tmp/cache_bad12.yaml tmp/cache_bad13.yaml

# --- the budget is a start-up setting ---------------------------------------
# Changing it must be refused by name, not silently applied to a live store.
edit $CFG 's/^    max_bytes: 48k$/    max_bytes: 64k/'
$BIN reload -c $CFG >/dev/null 2>&1
sleep 1
grep -Eq 'server.*changed; apply with' tmp/cache_run.log \
  && ok "a changed cache budget is refused by name" || bad "a changed cache budget is refused by name" "$(grep -c changed tmp/cache_run.log)"
edit $CFG 's/^    max_bytes: 64k$/    max_bytes: 48k/'
# The medium is a start-up setting for the same reason: the store that is already open cannot be
# moved from memory to a directory, or the other way round, under a live process.
edit $CFG 's/^    max_bytes: 48k$/    max_bytes: 48k\n    dir: tmp\/cache_disk_dir/'
$BIN reload -c $CFG >/dev/null 2>&1
sleep 1
grep -Eq 'server.*changed; apply with' tmp/cache_run.log \
  && ok "a changed cache medium is refused by name" || bad "a changed cache medium is refused by name" "$(grep -c changed tmp/cache_run.log)"
edit $CFG '/^    dir: tmp\/cache_disk_dir$/d'

printf '\n%d passed, %d failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" -eq 0 ] || printf ' - %s\n' "${fails[@]}"
[ "${#fails[@]}" -eq 0 ]
