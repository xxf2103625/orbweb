#!/usr/bin/env bash
# 部署机上那 7 条的形状:h2 要一个不存在的静态文件。客户端要拿到 404,访问行也要记 404,
# 并且不许出现 `Fail to filter request: … status: 500` 那种 ERROR。
CASE_URL="/static/missing.txt"
resp="$(curl_h2 "$CASE_URL")"
assert_eq "客户端看到 404 且走的是 h2" "$resp" "404 2"
assert_eq "访问行记的是 404" "$(afield "$CASE_URL" status)" "404"
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
