import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { Status } from "../api/types";
import FallbackNotice from "./FallbackNotice";

// React 19 要求显式声明"这是 act 驱动的环境"，否则 render 直接报错；
// @types/react 19 没把这个全局声明出来，只能自己补一行
declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean;
}

function statusWith(over: Partial<Status> = {}): Status {
  return {
    version: 7,
    pid: 4242,
    uptime_secs: 600,
    config: "/etc/orbweb/orbweb.yaml",
    fallback: null,
    sites: 1,
    listeners: [],
    upstreams: [],
    cache: null,
    ...over,
  };
}

let host: HTMLDivElement;
let root: Root;

function render(node: ReactNode) {
  act(() => root.render(node));
}

beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

describe("FallbackNotice", () => {
  it("正常启动(fallback 为 null)与还没读到 status 时什么都不显示", () => {
    render(<FallbackNotice status={statusWith()} />);
    expect(host.textContent).toBe("");
    act(() => root.render(<FallbackNotice />));
    expect(host.textContent).toBe("");
  });

  it("回退中:警告横幅同时点出入口文件与顶上它的那份缓存文件", () => {
    const lastGood = "/etc/orbweb/.last-good.yaml";
    render(<FallbackNotice status={statusWith({ fallback: lastGood })} />);

    const alert = host.querySelector(".ant-alert");
    expect(alert?.className).toContain("ant-alert-warning");
    expect(host.textContent).toContain("配置回退中");
    expect(host.textContent).toContain("/etc/orbweb/orbweb.yaml"); // 起不来的那份
    expect(host.textContent).toContain(lastGood); // 正在顶着的那份
    expect(host.textContent).toContain("orbweb reload");
    expect(host.textContent).not.toMatch(/v\d+/); // 版本号不再出现在界面上
  });
});
