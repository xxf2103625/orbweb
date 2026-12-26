import { Grid } from "antd";

const QUERY = { lg: "(min-width: 992px)", md: "(min-width: 768px)" } as const;

/**
 * 视口是否 ≥ 某个 Bootstrap 断点(lg=992 是 AdminLTE 出厂的 `sidebar-expand-lg`,那一档以上侧栏
 * 常驻;md=768 是它隐藏顶栏次要项的那一档)。配色与断点都跟 rtemp 那套后台模版同源。
 *
 * `Grid.useBreakpoint` 首帧返回空对象,那一下直接问 `matchMedia`:否则会按"宽屏"渲染一帧,手机上
 * 就闪一下常驻侧栏 —— 250px 的侧栏在 375px 的屏幕上会把内容挤成一条,闪完才收进抽屉。
 */
export function useAtLeast(breakpoint: keyof typeof QUERY): boolean {
  const screens = Grid.useBreakpoint();
  return screens[breakpoint] ?? window.matchMedia(QUERY[breakpoint]).matches;
}
