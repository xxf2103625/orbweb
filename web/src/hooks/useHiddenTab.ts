import { useEffect, useState } from "react";

/**
 * 标签页切走就停轮询:管理页面整天开着是常态,不该一直每几秒问一次后端。
 * 顶栏与页面共用这一份,免得两边的「暂停」判据各写一遍对不上。
 */
export default function useHiddenTab(): boolean {
  const [hidden, setHidden] = useState(() => document.visibilityState === "hidden");
  useEffect(() => {
    const on = () => setHidden(document.visibilityState === "hidden");
    document.addEventListener("visibilitychange", on);
    return () => document.removeEventListener("visibilitychange", on);
  }, []);
  return hidden;
}
