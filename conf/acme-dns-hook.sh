#!/bin/sh
# server.auto_tls.dns_command 的示例脚本:dns01 验证时 orbweb 调它写 TXT 记录。
# 参数:$1 = 记录名(_acme-challenge.example.com),$2 = 记录值。删记录时 orbweb 再调一次并给 $3=delete。
echo "TXT $1 $2 ${3:-}" >> /tmp/orbweb-dns-hook.log
