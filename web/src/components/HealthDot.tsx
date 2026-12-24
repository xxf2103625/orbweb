import { Tag } from "antd";
import type { BackendRow } from "../api/types";
import { duration } from "../format";
import Hint from "./Hint";

/**
 * 一个后端此刻能不能被选中,以及「为什么不是绿的」。
 *
 * 三种红法要分开说,因为处置完全不同:`marked_down` 是被动摘除(连接失败攒够 `passive.fall` 次,
 * 冷却 `passive.fail_timeout` 后自动回来,不用人管);`healthy: false` 是主动健康检查没过(要么后端
 * 真挂了,要么 `health_check` 配错了路径);只有 `passive_fails` 非零则是还在观察。
 * 文案里的数字全部来自 `GET /status`,页面自己不猜。
 */
export interface BackendNote {
  tone: "success" | "warning" | "error";
  text: string;
  label: string;
}

export function backendNote(row: BackendRow): BackendNote {
  if (row.marked_down) {
    const cooldown =
      row.passive_down_secs_left === null
        ? ""
        : `、${duration(row.passive_down_secs_left)}后重新参与选择`;
    return {
      tone: "error",
      label: "已摘除",
      text: `被动摘除中:连接失败累计到 passive.fall(冷却${cooldown.replace("、", " ")})`,
    };
  }
  if (!row.healthy) {
    return { tone: "error", label: "检查失败", text: "主动健康检查没通过(health_check)" };
  }
  if (row.passive_fails > 0) {
    return {
      tone: "warning",
      label: "有失败",
      text: `已记 ${row.passive_fails} 次连接失败,成功一次即清零`,
    };
  }
  return { tone: "success", label: "正常", text: "在轮换里,可被选中" };
}

const COLORS = { success: "green", warning: "gold", error: "red" } as const;

export default function HealthDot({ row }: { row: BackendRow }) {
  const note = backendNote(row);
  const tag = <Tag color={COLORS[note.tone]}>{note.label}</Tag>;
  return <Hint title={note.text}>{tag}</Hint>;
}
