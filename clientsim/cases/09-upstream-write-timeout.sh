#!/usr/bin/env bash
# 源站收下连接但一个字节请求体都不读:代理发请求体发不出去 → 504 + 回源方向的写超时。
# 同一个夹具在两边撞到的墙不一样(2026-12-30 实测):
#   macOS  1.5 MB 体撞满 socket 缓冲 -> 2s 写超时:504 + `err="Upstream WriteTimedout"`,
#          级别只有 WARN(`proxy_h1` 的 send error 那一路就返回了,走不到 fail_to_proxy 的 ERROR;
#          默认 RUST_LOG=error 的部署里它不可见 —— 已记 TODO);
#   Linux  同一份体整个塞得进内核缓冲 -> 3s 读响应头超时:504 + `err="Upstream ReadTimedout …
#          while reading response headers"`,并且**有** ERROR。
# 所以这条只钉共同点:504、回源方向、有日志(级别两边不同,写进注释)。
CASE_URL="/stall-read"
WARN_BEFORE="$(warns)"
dd if=/dev/zero of="$RUN/blob.bin" bs=1024 count=1536 2>/dev/null
code="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 20 -H 'Expect:' "${RESOLVE[@]}" \
  -X POST --data-binary "@$RUN/blob.bin" "http://demo.local:$P_H1$CASE_URL" 2>/dev/null)"
assert_eq "客户端拿到 504" "$code" "504"
wait_access "$CASE_URL" 8 || bad "访问行没出现"
assert_match "err 是回源方向的超时" "$(afield "$CASE_URL" err)" '^Upstream (WriteTimedout|ReadTimedout)'
err_logged() { [[ "$(errors_since "$ERR_BEFORE")" -ge 1 || "$(warns_since "$WARN_BEFORE")" -ge 1 ]]; }
if poll_until 3 err_logged; then ok "源站不读请求体留下了日志(macOS 是 WARN,Linux 是 ERROR)"
elif err_class_seen 504; then ok "504 这一类在窗口里已上过 ERROR(按状态码合并是设计),这一发只有访问行"
else bad "回源超时既没 ERROR 也没 WARN,504 这一类整场没上过 ERROR"; fi
