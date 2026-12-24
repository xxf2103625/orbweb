import { Button } from "antd";
import { DesktopOutlined, MoonFilled, SunFilled } from "@ant-design/icons";
import type { ReactNode } from "react";
import Hint from "./Hint";
import { useTheme, type ThemeMode } from "../store/theme";

/** 提示只说这是干什么的；当前是哪一档由图标本身表达 */
const HINT = "明暗主题";

const ICONS: Record<ThemeMode, ReactNode> = {
  light: <SunFilled />,
  dark: <MoonFilled />,
  system: <DesktopOutlined />,
};

/** 单按钮的轮换顺序：浅色 → 深色 → 跟随系统 → 浅色 */
const NEXT: Record<ThemeMode, ThemeMode> = {
  light: "dark",
  dark: "system",
  system: "light",
};

/**
 * 主题开关：一个图标按钮，点着轮换 浅色 → 深色 → 跟随系统。
 *
 * 图标画的是**偏好**（`mode`）而不是生效档：跟随系统且 OS 当前是暗的时候，图标仍是
 * "显示器"，点一下才跳到固定浅色。提示只写「明暗主题」——这一档是什么状态，看图标就够了，
 * 每次 hover 播报一遍当前档 + 下一档只是噪音。触屏不挂 Tooltip（见 `Hint`），无障碍名照样在。
 */
export default function ThemeToggle() {
  const mode = useTheme((s) => s.mode);
  const setMode = useTheme((s) => s.setMode);

  return (
    <Hint title={HINT}>
      {/* size 与旁边的「切换导航」按钮一致，顶栏两个图标按钮同高 */}
      <Button
        type="text"
        size="large"
        aria-label={HINT}
        icon={ICONS[mode]}
        onClick={() => setMode(NEXT[mode])}
      />
    </Hint>
  );
}
