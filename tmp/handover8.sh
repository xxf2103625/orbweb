#!/usr/bin/env bash
# 部署机上的两步交接(不入库)。轮询而不是固定 sleep:旧进程排空完就退,C2 之后这一步会变短。
set -e
OLD=$(systemctl show -p MainPID --value orbweb)
PIDF=$(awk -F': *' '/^  pid_file:/{print $2}' /etc/orbweb/orbweb.yaml)
echo "=== 交接前:MainPID=$OLD 进程数=$(pgrep -xc orbweb) 装好的二进制=$(sha256sum /usr/local/bin/orbweb | cut -c1-16)"
# 这台机器接了 socket activation 之后,两跳交接**不适用**,别在这儿跑(2027-01-01 实测踩过):
#   · 第二跳 systemd 起来的那个进程会同时拿到 supervisor 递来的 fd 和 `--upgrade`,orbweb 见到这个
#     组合就直接 fatal 退出(`seed_inherited_listeners`,`src/main.rs:1200-1213`:"supervisor already
#     passed this process its own ... restart the service instead")。
#   · 服务失败会连带把 orbweb.socket 打成 failed,systemd 交还监听 fd;而第一跳手工起来的那个进程
#     还攥着从旧进程接来的 socket,于是 :80/:443 只剩一个**不归 systemd 管**的进程在听,18080 直接
#     没人听。恢复要退掉那个进程再 reset-failed + 起 socket,实测有 0.49 s 真空窗(排空 0.36 + 起
#     服务 0.14),期间 51 发里丢 1 发。
#   · 接了 socket unit 之后无空窗的口径本来就是 `systemctl restart`(6.145:重启期 400 发全 200)。
# 要验两跳,请在没接 socket unit 的部署上跑。
if [ "$(systemctl is-active orbweb.socket 2>/dev/null)" = active ]; then
  echo "!! orbweb.socket 在跑:这台机器不适用两跳交接,已中止(原因见脚本里的注释)。"
  exit 1
fi
# `Restart=no` 不是可选项。旧 MainPID 交接完就退出,`Restart=on-failure` 会让 systemd 抢在第二跳
# 之前自己重启,而它用的是当时那份 ExecStart:2026-12-31 那次实测,NRestarts 涨到 2,脚本等不到
# 第二跳就把 drop-in 删了,systemd 随后用**不带 `--upgrade`** 的干净命令行把服务拉起(04:53:51),
# 手工那一跳的进程于是留在场上,与 systemd 实例同时持有 :80/:443(监听 fd 由 orbweb.socket 共享,
# 所以两边都在听)。
cat > /etc/systemd/system/orbweb.service.d/upgrade.conf <<'DROP'
[Service]
ExecStart=
ExecStart=/usr/local/bin/orbweb run -c /etc/orbweb/orbweb.yaml --upgrade
Restart=no
DROP
systemctl daemon-reload
T0=$(date +%s.%N)
: > /var/log/orbweb/handover8.log
chown orbweb:orbweb /var/log/orbweb/handover8.log 2>/dev/null || true
runuser -u orbweb -- sh -c "setsid /usr/local/bin/orbweb run -c /etc/orbweb/orbweb.yaml --upgrade >>/var/log/orbweb/handover8.log 2>&1 </dev/null &"
echo "=== 第一跳(手工接棒)已发出…"
for _ in $(seq 1 160); do
  kill -0 "$OLD" 2>/dev/null || break
  sleep 0.5
done
T1=$(date +%s.%N)
echo "  旧进程 $OLD 退出耗时 $(python3 -c "print('%.1f'%($T1-$T0))")s  现在进程数=$(pgrep -xc orbweb)"
echo "=== 第二跳(systemd 接管)…"
# 手工那一跳的进程:场上除了旧 MainPID 之外那一个。第二跳要等的就是它退场。
MANUAL=$(pgrep -x orbweb | grep -v "^${OLD}$" | head -1 || true)
echo "  手工接棒进程=$MANUAL"
RC=3
for _ in $(seq 1 40); do
  if systemctl start orbweb; then RC=0; break; fi
  sleep 0.5
done
echo "  systemctl start rc=$RC"
for _ in $(seq 1 160); do
  N=$(pgrep -xc orbweb || true)
  M=$(systemctl show -p MainPID --value orbweb)
  # 场上只剩一个进程、旧 MainPID 与手工接棒的那个都退了、systemd 的 MainPID 换了人 —— 只剩的那
  # 一个就只能是 MainPID。第二跳是「systemd 起的新进程去接手工进程的 fd」,活下来的**不是** $MANUAL。
  if [ "$N" = "1" ] && ! kill -0 "$OLD" 2>/dev/null \
     && { [ -z "$MANUAL" ] || ! kill -0 "$MANUAL" 2>/dev/null; } \
     && [ "$M" != "$OLD" ] && [ "$M" != "0" ]; then break; fi
  sleep 0.5
done
T2=$(date +%s.%N)
echo "  第二跳耗时 $(python3 -c "print('%.1f'%($T2-$T1))")s  总交接 $(python3 -c "print('%.1f'%($T2-$T0))")s"
# 第二跳真的发生了吗:活下来的那个必须是 systemd 的 MainPID,而且命令行必须还带着 `--upgrade`。
M=$(systemctl show -p MainPID --value orbweb)
CMD=$(tr '\0' ' ' < "/proc/$M/cmdline" 2>/dev/null)
case "$CMD" in
  *--upgrade*) echo "  第二跳成立:MainPID=$M 命令行带 --upgrade" ;;
  *) echo "  !! 第二跳没成立:MainPID=$M 命令行是「$CMD」,没有 --upgrade"; FAIL=1 ;;
esac
LEFT=$(pgrep -x orbweb | grep -v "^${M}$" || true)
if [ -n "$LEFT" ]; then
  echo "  !! 场上还有不归 systemd 管的 orbweb:$LEFT(它仍持有监听口,要单独退掉)"
  FAIL=1
fi
rm -f /etc/systemd/system/orbweb.service.d/upgrade.conf
systemctl daemon-reload
echo "=== 交接后核对:"
echo "  进程数=$(pgrep -xc orbweb)  MainPID=$(systemctl show -p MainPID --value orbweb)  pid文件=$(cat "$PIDF" 2>/dev/null)"
echo "  is-active=$(systemctl is-active orbweb)"
echo "  监听口:$(ss -ltnp 2>/dev/null | grep -c 'orbweb')"
tail -5 /var/log/orbweb/handover8.log
[ "${FAIL:-0}" = 1 ] && { echo "=== 交接没走通,见上面两条 !!"; exit 1; } || echo "=== 交接走通"
