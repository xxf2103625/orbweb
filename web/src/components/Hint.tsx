import { Tooltip } from "antd";
import type { ReactElement } from "react";

/**
 * 设备到底能不能悬停。触屏上点完按钮没有 mouseleave，而抽屉/弹窗一打开焦点就被抢走，
 * 连 blur 都收不到——antd 的 Tooltip 于是永远停在屏幕上（窄屏点「切换导航」时
 * "打开导航" 那层提示就是这么挂住的）。AdminLTE 的汉堡本身也只有一个 aria-label。
 */
const CAN_HOVER = typeof window !== "undefined" && window.matchMedia("(hover: hover)").matches;

/** 只在真有鼠标的设备上挂 Tooltip；触屏直接渲染子元素（无障碍名靠 aria-label） */
export default function Hint({ title, children }: { title: string; children: ReactElement }) {
  return CAN_HOVER ? <Tooltip title={title}>{children}</Tooltip> : children;
}
