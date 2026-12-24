import { useLayoutEffect, useMemo, useRef, useState } from "react";
import { Typography, theme as antdTheme } from "antd";
import { geometry, nearest, type Series } from "../chart";

/**
 * 一页里所有曲线共用的画法:纯 SVG,不引图表库。
 *
 * 需要的只有「时间横轴 + 一条带填充的折线 + 悬停读数」,自己画 200 行,比装一个 400 KB 的
 * 图表库更合这个页面的尺寸(几何计算在 `../chart.ts`,那里测)。
 *
 * 线宽用 `vector-effect` 保持 1.5px,不随卡片宽度缩放;颜色跟着 antd 的 token 走,所以暗色
 * 主题下不用另写一套。
 */

/** 与 antd 语义色对齐的一到四条线;超过四条循环用色(这个页面最多两条) */
const SERIES_KEYS = ["colorPrimary", "colorWarning", "colorSuccess", "colorError"] as const;

interface Props {
  series: Series[];
  /** 数值 → 文案(毫秒、百分比、QPS 各不相同,由调用方给) */
  format: (value: number) => string;
  height?: number;
  /** 比率与 QPS 的基线在 0 才看得出涨跌;延迟不该被压到 0 起步 */
  includeZero?: boolean;
  emptyText?: string;
}

const clockOf = (ms: number): string =>
  new Date(ms).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });

const clockWithSeconds = (ms: number): string =>
  new Date(ms).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit", second: "2-digit" });

/** 一条序列最后一个有值的样本:图例上显示的是「现在」,不是「最后一个采样点恰好是空」 */
function lastValue(item: Series): number | null {
  for (let i = item.points.length - 1; i >= 0; i -= 1) {
    if (item.points[i].v !== null) return item.points[i].v;
  }
  return null;
}

export default function TrendChart({
  series,
  format,
  height = 160,
  includeZero = true,
  emptyText = "这段时间没有样本",
}: Props) {
  const { token } = antdTheme.useToken();
  const box = useRef<HTMLDivElement | null>(null);
  const [width, setWidth] = useState(640);
  const [hover, setHover] = useState<{ x: number; time: number } | null>(null);

  useLayoutEffect(() => {
    const node = box.current;
    if (!node) return;
    const ro = new ResizeObserver(([entry]) => setWidth(Math.max(240, entry.contentRect.width)));
    ro.observe(node);
    return () => ro.disconnect();
  }, []);

  const geom = useMemo(() => geometry(series, { width, height }, { includeZero }), [series, width, height, includeZero]);
  // 刚打开这一页时横轴只有几十秒,只写「时:分」会出现三个 22:07;跨度不到十分钟就带上秒
  const spanMs = geom.xTicks.length
    ? geom.xTicks[geom.xTicks.length - 1].time - geom.xTicks[0].time
    : 0;
  const clock = spanMs < 10 * 60_000 ? clockWithSeconds : clockOf;
  const colors = series.map((_, i) => token[SERIES_KEYS[i % SERIES_KEYS.length]]);
  const readout = hover ? nearest(series, hover.time) : null;

  return (
    <div ref={box}>
      <div style={{ display: "flex", flexWrap: "wrap", gap: 12, alignItems: "baseline" }}>
        {series.map((item, i) => {
          const value = lastValue(item);
          return (
            <span key={item.label} style={{ fontSize: 12 }}>
              <span
                style={{
                  display: "inline-block",
                  width: 10,
                  height: 2,
                  background: colors[i],
                  marginRight: 6,
                  verticalAlign: "middle",
                }}
              />
              <Typography.Text type="secondary">{item.label}</Typography.Text>{" "}
              <Typography.Text strong style={{ fontVariantNumeric: "tabular-nums" }}>
                {value === null ? "—" : format(value)}
              </Typography.Text>
            </span>
          );
        })}
      </div>
      {geom.empty ? (
        <div
          style={{
            height,
            display: "grid",
            placeItems: "center",
            color: token.colorTextTertiary,
            fontSize: 12,
          }}
        >
          {emptyText}
        </div>
      ) : (
        <div style={{ position: "relative" }}>
          <svg
            width={width}
            height={height}
            role="img"
            aria-label={series.map((item) => item.label).join("、")}
            onPointerMove={(e) => {
              const rect = e.currentTarget.getBoundingClientRect();
              setHover({ x: e.clientX - rect.left, time: geom.timeAt(e.clientX - rect.left) });
            }}
            onPointerLeave={() => setHover(null)}
          >
            {geom.yTicks.map((tick) => (
              <g key={tick.value}>
                <line
                  x1={geom.x(geom.xTicks[0].time)}
                  x2={width - 10}
                  y1={tick.y}
                  y2={tick.y}
                  stroke={token.colorBorderSecondary}
                />
                <text x={6} y={tick.y + 4} fontSize={11} fill={token.colorTextTertiary}>
                  {format(tick.value)}
                </text>
              </g>
            ))}
            {geom.area ? <path d={geom.area} fill={colors[0]} opacity={0.12} stroke="none" /> : null}
            {geom.lines.map((d, i) => (
              <path
                key={series[i].label}
                d={d}
                fill="none"
                stroke={colors[i]}
                strokeWidth={1.5}
                strokeLinejoin="round"
                strokeLinecap="round"
              />
            ))}
            {hover && readout?.length ? (
              <line
                x1={hover.x}
                x2={hover.x}
                y1={8}
                y2={height - 18}
                stroke={token.colorTextTertiary}
                strokeDasharray="3 3"
              />
            ) : null}
            {readout?.map((item, i) =>
              item.point.v === null ? null : (
                <circle
                  key={item.label}
                  cx={geom.x(item.point.t)}
                  cy={geom.y(item.point.v)}
                  r={2.5}
                  fill={colors[i]}
                />
              ),
            )}
            {geom.xTicks.map((tick, i) => (
              <text
                key={tick.time}
                x={i === 0 ? 44 : i === geom.xTicks.length - 1 ? width - 10 : tick.x}
                y={height - 4}
                fontSize={11}
                fill={token.colorTextTertiary}
                textAnchor={i === 0 ? "start" : i === geom.xTicks.length - 1 ? "end" : "middle"}
              >
                {clock(tick.time)}
              </text>
            ))}
          </svg>
          {hover && readout?.length ? (
            <div
              style={{
                position: "absolute",
                top: 4,
                left: Math.min(Math.max(hover.x - 60, 0), Math.max(0, width - 140)),
                padding: "4px 8px",
                borderRadius: token.borderRadiusSM,
                background: token.colorBgElevated,
                border: `1px solid ${token.colorBorderSecondary}`,
                fontSize: 12,
                pointerEvents: "none",
                whiteSpace: "nowrap",
              }}
            >
              <div style={{ color: token.colorTextTertiary }}>{clockWithSeconds(hover.time)}</div>
              {readout.map((item, i) => (
                <div key={item.label} style={{ color: colors[i], fontVariantNumeric: "tabular-nums" }}>
                  {item.label} {item.point.v === null ? "—" : format(item.point.v)}
                </div>
              ))}
            </div>
          ) : null}
        </div>
      )}
    </div>
  );
}
