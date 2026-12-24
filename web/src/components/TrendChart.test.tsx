import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import TrendChart from "./TrendChart";

// React 19 要求显式声明「这是 act 驱动的环境」(@types/react 19 没声明出来)
declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean;
}

// jsdom 没有 ResizeObserver;宽度取组件的默认值就够,这里要验的是画出来什么
class StubObserver {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

let host: HTMLDivElement;
let root: Root;

const ms = (v: number): string => `${Math.round(v * 1000)}ms`;

beforeEach(() => {
  vi.stubGlobal("ResizeObserver", StubObserver);
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

const render = (props: React.ComponentProps<typeof TrendChart>): void => {
  act(() => root.render(<TrendChart {...props} />));
};

const series = [
  { label: "P50", points: [{ t: 0, v: 0.001 }, { t: 1000, v: 0.002 }] },
  { label: "P99", points: [{ t: 0, v: 0.004 }, { t: 1000, v: 0.008 }] },
];

describe("TrendChart", () => {
  it("draws one line per series and shows each one's latest value in the legend", () => {
    render({ series, format: ms });
    const paths = [...host.querySelectorAll("path")].filter((p) => p.getAttribute("stroke") !== "none");
    expect(paths).toHaveLength(2);
    for (const path of paths) {
      expect(path.getAttribute("d")).toMatch(/^M/);
      expect(path.getAttribute("d")).not.toContain("NaN");
    }
    expect(host.textContent).toContain("P50");
    expect(host.textContent).toContain("2ms"); // 最后一点的 P50
    expect(host.textContent).toContain("8ms"); // 最后一点的 P99
  });

  it("labels the axis with the same formatter as the legend", () => {
    render({ series, format: ms });
    // 纵轴刻度也是 ms,不然读图的人得自己换算
    expect([...host.querySelectorAll("text")].some((t) => /^\d+ms$/.test(t.textContent ?? ""))).toBe(true);
  });

  it("says why it is empty instead of drawing an empty coordinate system", () => {
    render({ series: [{ label: "P99", points: [] }], format: ms, emptyText: "这段时间没有请求进来" });
    expect(host.textContent).toContain("这段时间没有请求进来");
    expect(host.querySelectorAll("path")).toHaveLength(0);
  });

  it("names every series for assistive tech, since the picture carries no text of its own", () => {
    render({ series, format: ms });
    expect(host.querySelector("svg")?.getAttribute("aria-label")).toBe("P50、P99");
  });
});
