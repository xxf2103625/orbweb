import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import ThemeToggle from "./ThemeToggle";
import { PERSIST_KEY, useTheme } from "../store/theme";

// React 19 要求显式声明"这是 act 驱动的环境"（@types/react 19 没声明出来）
declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean;
}

let host: HTMLDivElement;
let root: Root;

function button(): HTMLButtonElement {
  const btn = host.querySelector<HTMLButtonElement>("button");
  if (!btn) throw new Error("没渲染出主题按钮");
  return btn;
}

/** 单按钮没有可见文字，当前档只能从无障碍名读出来 */
function label(): string {
  return button().getAttribute("aria-label") ?? "";
}

function setMode(mode: "light" | "dark" | "system") {
  act(() => useTheme.setState({ mode }));
}

beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  localStorage.removeItem(PERSIST_KEY);
  useTheme.setState({ mode: "light" });
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  act(() => root.render(<ThemeToggle />));
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
  localStorage.removeItem(PERSIST_KEY);
});

describe("ThemeToggle", () => {
  it("点一次换一档，按 浅色 → 深色 → 跟随系统 循环回到起点", () => {
    expect(useTheme.getState().mode).toBe("light");
    act(() => button().click());
    expect(useTheme.getState().mode).toBe("dark");
    act(() => button().click());
    expect(useTheme.getState().mode).toBe("system");
    act(() => button().click());
    expect(useTheme.getState().mode).toBe("light");
  });

  it("偏好即时落盘（刷新后还是这一档）", () => {
    act(() => button().click());
    expect(JSON.parse(localStorage.getItem(PERSIST_KEY)!).state.mode).toBe("dark");
  });

  // 单按钮没有可见文字，无障碍名必须存在且只说这是干什么的（不播报档位）
  it("无障碍名固定是「明暗主题」，不随档位变化", () => {
    expect(label()).toBe("明暗主题");
    setMode("system");
    expect(label()).toBe("明暗主题");
  });
});
