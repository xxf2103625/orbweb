#!/usr/bin/env bash
# 请求头**字段个数**的上限(夹具设 100,默认 255)。和字节上限(第 10 条)是两条:
# 一条量大小,一条量个数 —— 客户端想堆的是格数,不是字节。
# 边界在 `>` 上:正好 100 个字段要能过,101 个才拒。
# 解析器的护栏 = 限额 + HEADER_COUNT_HEADROOM(64)= 164 格,和字节那条同一笔交易:
# 护栏之内请求已经解析出来,所以边缘回 431、访问行有记录、upstream=-;
# 超过护栏就轮到解析器自己答(400,而且没有访问行 —— 那时还没有请求可记)。
# 槽位数就是可解析的字段数(实测 164 格收 164 个字段),不是「留一格看块尾」。
CASE_URL="/manyhdr"
# mk <字段总数>:生成 Host + (总数-2) 个 X-N + Connection: close
mk() {
  python3 -c "
n = $1 - 2
out = ['GET /manyhdr HTTP/1.1', 'Host: demo.local']
out += [f'X-N{i}: {i}' for i in range(n)]
out.append('Connection: close')
print('\r\n'.join(out) + '\r\n\r\n', end='')
"
}
probe() {  # probe <字段总数> <超时>
  mk "$1" | h1raw send --stdin --addr "127.0.0.1:$P_H1" --timeout "$2" --expect-bytes 40
}

out="$(probe 90 6)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ (200|404) ]]; then ok "90 个字段在限内,正常回"; else bad "90 个字段被误伤: $out"; fi

# 正好等于上限:限的是「超过」,不是「达到」。
out="$(probe 100 6)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ (200|404) ]]; then ok "正好 100 个字段仍放行(边界在 > 上)"; else bad "100 个字段被误伤: $out"; fi

out="$(probe 101 6)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ 431 ]]; then ok "101 个字段回 431"; else bad "101 个字段期望 431,实际: $out"; fi
wait_access "$CASE_URL" 6 || bad "431 那一发没留访问行"
line="$(access "$CASE_URL" | grep '" 431 ' | tail -1)"
if [[ "$line" == *"upstream=-"* ]]; then ok "超限那一发没往源站转发(upstream=-)"; else bad "超限那一发居然转发了: $line"; fi
# 拒发生在选站之前,但客户端送的名字还是要记下来 —— 那一发没有站点可认,名字是唯一的线索。
assert_match "431 也记着客户端送的名字" "$line" " host=demo\.local "

# 护栏之内、远超限额:160 个字段仍在解析器的 164 格里,所以还是 431 而不是解析器的 400。
out="$(probe 160 6)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ 431 ]]; then ok "160 个字段(护栏内)仍由边缘答 431"; else bad "160 个字段期望 431,实际: $out"; fi

# 护栏之外:165 个字段超出 164 格,解析器自己答 400,而且留不下访问行。
before="$(access "$CASE_URL" | grep -c . || true)"
out="$(probe 165 6)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ 400 ]]; then ok "165 个字段(超出护栏)由解析器挡下:400"; else bad "165 个字段期望 400,实际: $out"; fi
after="$(access "$CASE_URL" | grep -c . || true)"
if [[ "$after" == "$before" ]]; then
  ok "护栏那一发没有访问行(那时还没有请求可记)"
else
  bad "护栏那一发留了访问行(前 $before 后 $after 行)"
fi

# h2 也归这一条管:协议层限的是解码后的字节数,不限字段个数。
hdrs=()
for i in $(seq 1 120); do hdrs+=(-H "X-N$i: $i"); done
code="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 8 --http2 --cacert "$CERTS/ca.crt" \
  "${RESOLVE[@]}" "${hdrs[@]}" "https://h2.demo.local:$P_TLS$CASE_URL" 2>/dev/null)"
code="$(_curl_or_zero "$code")"
if [[ "$code" == "431" ]]; then ok "h2 上同一条限制也回 431"; else bad "h2 120 个字段期望 431,实得 $code"; fi
if [[ -n "$(access "$CASE_URL" | grep '" 431 ' | grep 'listener=tls')" ]]; then
  ok "h2 那一发也留了访问行"
else
  bad "h2 的 431 没留访问行: $(access "$CASE_URL" | tail -2)"
fi

# 431 是客户端的错,而且数量想堆多少堆多少:不许每请求刷一行 ERROR。
if err_class_seen 431; then bad "431 刷了 ERROR"; else ok "431 不刷 ERROR"; fi
