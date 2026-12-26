import { useQuery, type UseQueryResult } from "@tanstack/react-query";
import { getStatus } from "../api/orbweb";
import type { Status } from "../api/types";
import { useApiReady } from "../store/session";
import useHiddenTab from "./useHiddenTab";

/**
 * `GET /status` 的唯一一份轮询。
 *
 * 顶栏的运行时间/站点数、概览的回退横幅与后端页读的是同一个快照,共用 `["status"]` 这个 query key
 * 之后一次网络往返喂给所有订阅者(docs/09-web-ui.md 的实时视图一节)。10s 是折中:健康状态本身
 * 以 `health_check.interval` 为尺度变化,更快只是空转;标签页切走直接停(`useHiddenTab`)。
 * 摘除/恢复后想立刻看到结果的视图(站点、后端)自己传 5s。
 */
export function useStatus(pause = useHiddenTab(), intervalMs = 10_000): UseQueryResult<Status> {
  const ready = useApiReady();
  return useQuery({
    queryKey: ["status"],
    enabled: ready,
    queryFn: getStatus,
    refetchInterval: pause ? false : intervalMs,
    refetchIntervalInBackground: false,
  });
}
