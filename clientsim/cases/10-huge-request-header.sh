#!/usr/bin/env bash
# 超大请求头。夹具把 `server.max_request_header_size` 设成 16k(默认是 1m),三档各有形状:
#   9 KB          —— 限内,正常回(这条路径不存在,所以 404),访问行有记录;
#   20 KB / 40 KB —— 超限,但还在解析器的护栏之内(护栏 = 限额 + 64 KiB,见 config.rs 的
#                    HEADER_PARSE_HEADROOM):请求已经解析出来了,所以边缘回 **431**、
#                    访问行有记录、`upstream=-` —— 不转发,源站一次也收不到;
#   300 KB        —— 连护栏也超:头还没读完就被解析器拒,回 400 且**没有访问行**(那时还没有
#                    请求可记)。那是护栏而不是策略,状态和「看不见」都是它本来的样子。
# h2 侧必须同一条限制生效(第 5 条):否则同一个客户端换个协议就绕过去了。h2 那一档用 40 KB,
# 不是随手取的:curl/nghttp2 自己在 64 KiB 上就停止发送(报 (55) Failed sending data,客户端的事),
# 再往上量到的「没状态」是 curl 不发了,不是服务端拒了。服务端那侧的护栏看它公告的
# SETTINGS_MAX_HEADER_LIST_SIZE(= 限额 + 64 KiB),`h2raw baseline` 会把公告值打出来。
CASE_URL="/hugehdr"
mk() { python3 -c "print('GET /hugehdr HTTP/1.1\r\nHost: demo.local\r\nX-Big: ' + 'a'*$1 + '\r\nConnection: close\r\n\r\n', end='')"; }

out="$(mk 9000 | h1raw send --stdin --addr "127.0.0.1:$P_H1" --timeout 6 --expect-bytes 40)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ (200|404) ]]; then ok "9 KB 头在限内,正常回"; else bad "9 KB 头被误伤: $out"; fi
wait_access "$CASE_URL" 6 || bad "9 KB 头没留访问行"

out="$(mk 20000 | h1raw send --stdin --addr "127.0.0.1:$P_H1" --timeout 6 --expect-bytes 40)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ 431 ]]; then ok "20 KB 头(>16k)回 431"; else bad "20 KB 头期望 431,实际: $out"; fi
wait_access "$CASE_URL" 6 || bad "431 那一发没留访问行"
line="$(access "$CASE_URL" | grep '" 431 ' | tail -1)"
if [[ -n "$line" ]]; then ok "431 留了访问行"; else bad "访问行里没有 431: $(access "$CASE_URL")"; fi
if [[ "$line" == *"upstream=-"* ]]; then ok "超限那一发没往源站转发(upstream=-)"; else bad "超限那一发居然转发了: $line"; fi

# 40 KB 走 h2(明文口不收 h2,见第 17 条,所以这里必须是 TLS 上 ALPN 谈成的 h2):
# 限额是服务端定的,不该因为客户端换了协议就换一个数。
big="$(python3 -c "print('a'*40000, end='')")"
out="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 8 --http2 --cacert "$CERTS/ca.crt" \
  "${RESOLVE[@]}" -H "X-Big: $big" "https://h2.demo.local:$P_TLS$CASE_URL" 2>/dev/null)"
code="$(_curl_or_zero "$out")"
if [[ "$code" == "431" ]]; then ok "h2 上同一条限制也回 431"; else bad "h2 40 KB 头期望 431,实得 $code"; fi
if [[ -n "$(access "$CASE_URL" | grep '" 431 ' | grep 'listener=tls')" ]]; then
  ok "h2 那一发也留了访问行"
else
  bad "h2 的 431 没留访问行: $(access "$CASE_URL" | tail -2)"
fi

before="$(access "/hugehdr" | grep -c . || true)"
out="$(mk 300000 | h1raw send --stdin --addr "127.0.0.1:$P_H1" --timeout 8 --expect-bytes 40)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ 400 ]]; then ok "300 KB 头(>护栏)由解析器挡下:400"; else bad "300 KB 头期望 400,实际: $out"; fi
after="$(access "/hugehdr" | grep -c . || true)"
if [[ "$after" == "$before" ]]; then
  ok "护栏那一发没有访问行(那时还没有请求可记)"
else
  bad "护栏那一发留了访问行(前 $before 后 $after 行)"
fi

# 431 是客户端的错,而且客户端可以想发多少发多少:不许每请求刷一行 ERROR。
if err_class_seen 431; then bad "431 刷了 ERROR"; else ok "431 不刷 ERROR"; fi
