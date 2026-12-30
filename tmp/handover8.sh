#!/usr/bin/env bash
# 部署机上的两步交接(不入库)。轮询而不是固定 sleep:旧进程排空完就退,C2 之后这一步会变短。
set -e
OLD=$(systemctl show -p MainPID --value orbweb)
PIDF=$(awk -F': *' '/^  pid_file:/{print $2}' /etc/orbweb/orbweb.yaml)
echo "=== 交接前:MainPID=$OLD 进程数=$(pgrep -xc orbweb) 装好的二进制=$(sha256sum /usr/local/bin/orbweb | cut -c1-16)"
cat > /etc/systemd/system/orbweb.service.d/upgrade.conf <<'DROP'
[Service]
ExecStart=
ExecStart=/usr/local/bin/orbweb run -c /etc/orbweb/orbweb.yaml --upgrade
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
RC=3
for _ in $(seq 1 40); do
  if systemctl start orbweb; then RC=0; break; fi
  sleep 0.5
done
echo "  systemctl start rc=$RC"
for _ in $(seq 1 160); do
  N=$(pgrep -xc orbweb || true)
  M=$(systemctl show -p MainPID --value orbweb)
  if [ "$N" = "1" ] && ! kill -0 "$OLD" 2>/dev/null && [ "$M" != "$OLD" ] && [ "$M" != "0" ]; then break; fi
  sleep 0.5
done
T2=$(date +%s.%N)
echo "  第二跳耗时 $(python3 -c "print('%.1f'%($T2-$T1))")s  总交接 $(python3 -c "print('%.1f'%($T2-$T0))")s"
rm -f /etc/systemd/system/orbweb.service.d/upgrade.conf
systemctl daemon-reload
echo "=== 交接后核对:"
echo "  进程数=$(pgrep -xc orbweb)  MainPID=$(systemctl show -p MainPID --value orbweb)  pid文件=$(cat "$PIDF" 2>/dev/null)"
echo "  is-active=$(systemctl is-active orbweb)"
echo "  监听口:$(ss -ltnp 2>/dev/null | grep -c 'orbweb')"
tail -5 /var/log/orbweb/handover8.log
