#!/bin/bash
# 部署期间的公网探针:交接那几十秒里,每个入口都要一直有人回答。
# 四个探针各一条独立循环,免得串行 curl 把采样间隔拖长。
#
# 每个探针的期望码写在名字里,结束时会按「期望 vs 实到」打一行结论:
#   p80host  http://IP/ 带 Host: backrun.cn → 301(站点级 redirect_https 的那条路)
#   p80ip    http://IP/ 不带 Host 头         → 404(裸 IP 对不上任何 server_names,
#          落监听口的默认站点;默认站点没有这个路径就是 404。它证明的是 80 上有人回答,
#          不是跳转 —— 想验跳转得带上 Host,这就是 p80host 存在的理由)
#   p443     https://backrun.cn/             → 200(顺带验真证书链:curl 不信任就不回 200)
#   p18080   http://IP:18080/healthz         → 200(管理口是 axum 自己绑的,不在 fd 交接名单里,
#          新进程只能等旧进程松手再 bind —— 这一条红说明交接之后没有 API)
# 要盯的是 000(curl 失败/端口空了)与 5xx;期望码之外的都算红。
IP=${IP:-203.0.113.145}
DOMAIN=${DOMAIN:-backrun.cn}
SAMPLES=${SAMPLES:-150}
OUT=${OUT:-/tmp/orbweb_probe}
mkdir -p "$OUT"; rm -f "$OUT"/*.log
probe() { # probe NAME EXPECT URL [额外 curl 参数…]
  local name=$1 expect=$2 url=$3; shift 3
  : > "$OUT/$name.expect"; printf '%s' "$expect" > "$OUT/$name.expect"
  for _ in $(seq 1 "$SAMPLES"); do
    printf "%s %s\n" "$(date +%H:%M:%S)" \
      "$(curl -s -o /dev/null -m 3 -w '%{http_code}' "$@" "$url" 2>/dev/null || echo 000)" >> "$OUT/$name.log"
    sleep 0.3
  done
}
probe p80host 301 "http://$IP/" -H "Host: $DOMAIN" &
probe p80ip 404 "http://$IP/" &
probe p443 200 "https://$DOMAIN/" &
probe p18080 200 "http://$IP:18080/healthz" &
wait
# 结论行:每条探针打「次数 / 期望码次数 / 其它码的分布」。期望之外只有 0 就 OK。
for name in p80host p80ip p443 p18080; do
  expect=$(cat "$OUT/$name.expect" 2>/dev/null)
  total=$(wc -l < "$OUT/$name.log" 2>/dev/null || echo 0)
  hit=$(awk -v e="$expect" '$2 == e' "$OUT/$name.log" 2>/dev/null | wc -l)
  others=$(awk -v e="$expect" '$2 != e {c[$2]++} END{for (k in c) printf "%s×%s ", k, c[k]}' "$OUT/$name.log" 2>/dev/null)
  printf '%-8s 期望 %s:%s/%s %s\n' "$name" "$expect" "$hit" "$total" "${others:+其余 ${others}}"
done
