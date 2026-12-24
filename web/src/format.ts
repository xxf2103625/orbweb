import dayjs from "dayjs";

/** 字节数按 1024 进制缩写:配置里的 `256m` 与运行时的 268435456 得说同一种话 */
export function bytes(n: number): string {
  if (!Number.isFinite(n) || n < 0) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = n;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${unit === 0 ? value : value.toFixed(1)} ${units[unit]}`;
}

/** 秒数收成 `3d 4h` / `12m 05s` 这种两段的说法,给 uptime 与冷却倒计时用 */
export function duration(secs: number): string {
  if (!Number.isFinite(secs) || secs < 0) return "—";
  const units: [number, string][] = [
    [86400, "d"],
    [3600, "h"],
    [60, "m"],
    [1, "s"],
  ];
  const parts: string[] = [];
  let left = Math.floor(secs);
  for (const [size, label] of units) {
    const count = Math.floor(left / size);
    if (count === 0) continue;
    left -= count * size;
    parts.push(`${count}${label}`);
    if (parts.length === 2) break;
  }
  return parts.length ? parts.join(" ") : "0s";
}

/** 证书还剩多久:<14 天红、<30 天黄,阈值与 docs/07 的验收口径一致 */
export function expiryTone(secondsLeft: number): "error" | "warning" | "success" {
  const days = secondsLeft / 86400;
  if (days < 14) return "error";
  if (days < 30) return "warning";
  return "success";
}

/** unix 秒收成 `2027-01-01 08:00`:`GET /certs` 的 `not_after` 是秒数,不是 ISO 串 */
export function unixStamp(secs: number): string {
  const at = dayjs.unix(secs);
  return at.isValid() ? at.format("YYYY-MM-DD HH:mm") : "—";
}
