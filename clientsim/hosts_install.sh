#!/usr/bin/env bash
# 把 clientsim/hosts.txt 那块映射装进 /etc/hosts,或者摘下来。
#
#   clientsim/hosts_install.sh install|remove|status|print
#
# 只在需要「让不接收 --resolve 的程序(浏览器、某些库)按域名解析」时才装。harness 与用例默认走
# curl --resolve / 裸客户端的 --host+--sni,不装也能跑,所以这一步永远是可选的。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MARK_BEGIN="# orbweb-clientsim begin"
MARK_END="# orbweb-clientsim end"
HOSTS="${HOSTS_FILE:-/etc/hosts}"
ACTION="${1:-status}"

block() {
  printf '%s\n' "$MARK_BEGIN"
  grep -v '^[[:space:]]*#' "$HERE/hosts.txt" | grep -v '^[[:space:]]*$'
  printf '%s\n' "$MARK_END"
}

installed() { grep -qF "$MARK_BEGIN" "$HOSTS" 2>/dev/null; }

write_with_sudo() { # <新内容(标准输入)>
  if [[ -w "$HOSTS" ]]; then cat > "$HOSTS"
  else sudo sh -c "cat > '$HOSTS'"
  fi
}

case "$ACTION" in
  print)
    block
    ;;
  status)
    if installed; then
      printf '%s 已装:\n' "$HOSTS"
      sed -n "/$(printf '%s' "$MARK_BEGIN" | sed 's/[][\\/.^$*+/]/\\\\&/g')/,/$(printf '%s' "$MARK_END" | sed 's/[][\\/.^$*+/]/\\\\&/g')/p" "$HOSTS"
    else
      printf '%s 里没有 clientsim 的映射块(用例不依赖它)\n' "$HOSTS"
    fi
    ;;
  install)
    if installed; then
      printf '已装,先 remove 再装(避免叠块)\n' >&2
      exit 1
    fi
    { cat "$HOSTS"; printf '\n'; block; } | write_with_sudo
    printf '已写入 %s\n' "$HOSTS"
    ;;
  remove)
    installed || { printf '没有可摘的块\n'; exit 0; }
    awk -v b="$MARK_BEGIN" -v e="$MARK_END" '
      $0 == b {skip = 1; next}
      $0 == e {skip = 0; next}
      !skip {print}
    ' "$HOSTS" | write_with_sudo
    printf '已从 %s 摘掉\n' "$HOSTS"
    ;;
  *)
    echo "用法: $0 install|remove|status|print" >&2
    exit 2
    ;;
esac
