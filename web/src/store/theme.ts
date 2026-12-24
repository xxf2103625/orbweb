import { useSyncExternalStore } from "react";
import { create } from "zustand";
import { persist } from "zustand/middleware";

/**
 * 主题偏好与生效档。
 *
 * 首帧不能等 React：`global.css` 里 `html/body` 的底色是写死的亮色，`data-theme` 由
 * `main.tsx` 的 effect 挂上，暗色用户刷新就会闪一帧亮底。所以 `index.html` 里有一段内联脚本
 * 在样式生效前把档定下来——它读的是这里的存储契约（`PERSIST_KEY` + `{ state: { mode } }`）和
 * 同一套 `resolveMode` 判定，改这两样必须连那段脚本一起改（`theme.test.ts` 钉住了 key）。
 */

/** 用户偏好：`system` 表示由 OS 的 `prefers-color-scheme` 决定 */
export type ThemeMode = "light" | "dark" | "system";

/** 真正生效的档位：antd 算法、`data-theme`、`siderBg`/`headerBg` 都只吃这个 */
export type ResolvedMode = "light" | "dark";

/** zustand persist 的键，`index.html` 的首帧脚本直接读它 */
export const PERSIST_KEY = "orbweb-theme";

const DARK_QUERY = "(prefers-color-scheme: dark)";

/** OS 是否偏好暗色；`matchMedia` 不可用时按亮色 */
export function systemPrefersDark() {
  return typeof window !== "undefined" && !!window.matchMedia?.(DARK_QUERY).matches;
}

/** 偏好 → 生效档 */
export function resolveMode(mode: ThemeMode): ResolvedMode {
  return mode === "system" ? (systemPrefersDark() ? "dark" : "light") : mode;
}

interface ThemeState {
  mode: ThemeMode;
  setMode: (mode: ThemeMode) => void;
}

export const useTheme = create<ThemeState>()(
  persist(
    (set) => ({
      // 没有缓存（首次访问、清过存储）时默认跟随系统，而不是把用户钉死在亮色上。
      // 同一个默认值在 public/theme-boot.js 里还有一份，两处必须一起改：只改这边会出现
      // "首帧亮、挂载后闪成暗"（theme.test.ts 钉着这条一致性）。
      mode: "system",
      setMode: (mode) => set({ mode }),
    }),
    { name: PERSIST_KEY },
  ),
);

const subscribeSystem = (cb: () => void) => {
  const mq = window.matchMedia(DARK_QUERY);
  mq.addEventListener("change", cb);
  return () => mq.removeEventListener("change", cb);
};

const noSubscribe = () => () => {};

/**
 * 生效档。固定档就是常量；跟随系统时订阅 OS 变更，改系统设置立刻换肤，不用刷新。
 * 快照直接问 `matchMedia`，所以首帧就落在正确的档上。
 */
export function useResolvedTheme(): ResolvedMode {
  const mode = useTheme((s) => s.mode);
  const dark = useSyncExternalStore(
    mode === "system" ? subscribeSystem : noSubscribe,
    () => (mode === "system" ? systemPrefersDark() : mode === "dark"),
  );
  return dark ? "dark" : "light";
}
