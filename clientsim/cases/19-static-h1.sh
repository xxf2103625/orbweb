#!/usr/bin/env bash
# 基线:静态命中走本地文件,不经过回源(upstream=-),访问行状态 200。
CASE_URL="/static/hello.txt"
assert_eq "客户端拿到 200" "$(curl_h1 "$CASE_URL")" "200"
assert_eq "访问行状态 200" "$(afield "$CASE_URL" status)" "200"
assert_eq "没有回源" "$(afield "$CASE_URL" upstream)" "-"
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
