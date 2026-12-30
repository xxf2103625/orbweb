#!/usr/bin/env bash
# 自签一套本地证书:一个 CA + 一张覆盖全部夹具域名的叶子证书。
#
# 为什么要 CA 而不是自签叶子:夹具里有两类用法 ——
#   1) 客户端不校验(curl -k / python CERT_NONE),只要握手能过;
#   2) 客户端**要**校验(回源 upstream 的 ca_file、curl --cacert),这要求证书是被信任链签下来的,
#      自签叶子在那条路上直接握手失败,测的就不是我们要测的东西了。
# 有了 CA,同一套材料两条路都能走。
#
# 用法:
#   clientsim/certs.sh            # 生成或复用(剩余有效期 > 1 天才重新签)
#   RUN=/tmp/x clientsim/certs.sh # 换输出目录(默认 clientsim/.state/certs)
# 打印一行 `certs dir=<路径>`,harness 与用例从这里取。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUN="${RUN:-$HERE/.state}"
DIR="$RUN/certs"
NAMES="${CLIENTSIM_NAMES:-demo.local h1.demo.local h2.demo.local h2c.demo.local www.demo.local}"
DAYS="${CLIENTSIM_CERT_DAYS:-825}"

need_new() {
  # 叶子证书不存在、或者剩余有效期不足一天,就重签。
  [[ -f "$DIR/orbweb-clientsim.crt" && -f "$DIR/orbweb-clientsim.key" ]] || return 0
  openssl x509 -checkend 86400 -noout -in "$DIR/orbweb-clientsim.crt" >/dev/null 2>&1 || return 0
  return 1
}

if ! need_new; then
  echo "certs dir=$DIR (复用,剩余有效期 > 1 天)"
  exit 0
fi

command -v openssl >/dev/null || { echo "需要 openssl" >&2; exit 1; }
mkdir -p "$DIR"
umask 077

# ---- CA ---------------------------------------------------------------
if [[ ! -f "$DIR/ca.crt" ]]; then
  openssl req -x509 -newkey rsa:2048 -nodes -days "$DAYS" \
    -subj "/O=orbweb clientsim/CN=orbweb clientsim CA" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -keyout "$DIR/ca.key" -out "$DIR/ca.crt" 2>/dev/null
fi

# ---- 叶子证书:SAN 里带上全部域名与 127.0.0.1 --------------------------
san=""
for n in $NAMES; do san+=",DNS:$n"; done
san+=",IP:127.0.0.1,IP:::1"
san="${san#,}"

openssl req -newkey rsa:2048 -nodes \
  -subj "/O=orbweb clientsim/CN=$(echo "$NAMES" | awk '{print $1}')" \
  -keyout "$DIR/orbweb-clientsim.key" -out "$DIR/orbweb-clientsim.csr" 2>/dev/null

cat > "$DIR/leaf.ext" <<EOF
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=$san
EOF

openssl x509 -req -in "$DIR/orbweb-clientsim.csr" \
  -CA "$DIR/ca.crt" -CAkey "$DIR/ca.key" -CAcreateserial -days "$DAYS" \
  -extfile "$DIR/leaf.ext" -out "$DIR/orbweb-clientsim.crt" 2>/dev/null
rm -f "$DIR/orbweb-clientsim.csr"

# 客户端要「正常校验」时把 CA 拼进系统信任库之外的一份文件里用(curl --cacert / ssl ca_file)。
cat "$DIR/ca.crt" > "$DIR/ca-bundle.crt"

echo "certs dir=$DIR"
echo "certs names=$NAMES"
# BSD sed 没有 `1~2p` 这种步进写法,所以两条信息分开打。
openssl x509 -in "$DIR/orbweb-clientsim.crt" -noout -enddate
openssl x509 -in "$DIR/orbweb-clientsim.crt" -noout -ext subjectAltName 2>/dev/null |
  tail -1 | cut -c1-160
