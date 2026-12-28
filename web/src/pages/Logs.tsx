import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Alert, Button, Card, Segmented, Select, Space, Switch, Tag, Typography, theme as antdTheme } from "antd";
import { useQuery } from "@tanstack/react-query";
import { ArrowDownOutlined, ReloadOutlined } from "@ant-design/icons";
import { getSites } from "../api/orbweb";
import type { LogLine } from "../api/types";
import useLogStream, { type LogKind, type LogLevelFilter } from "../hooks/useLogStream";
import useHiddenTab from "../hooks/useHiddenTab";
import { useApiReady } from "../store/session";
import Hint from "../components/Hint";

const MONO = 'ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, "Liberation Mono", monospace';

/** 一行的颜色档:5xx 与 ERROR 是坏事,4xx 与 WARN 值得看一眼,其余是正常流量 */
type Tone = "plain" | "muted" | "note" | "warn" | "bad";

/** 访问行里的状态码:`… "GET /x HTTP/1.1" 404 23 "-" …` */
const ACCESS_STATUS = /"\s(\d{3})\s/;
/** 错误行里的级别:`[时间 WARN  target] …` */
const ERROR_LEVEL = /^\[[^\]]*?\s([A-Z]+)\s/;

function toneOf(line: LogLine): Tone {
  if (line.kind === "access") {
    const status = Number(ACCESS_STATUS.exec(line.text)?.[1] ?? "");
    if (!status) return "plain";
    if (status >= 500) return "bad";
    if (status >= 400) return "warn";
    if (status >= 300) return "note";
    return "plain";
  }
  switch (ERROR_LEVEL.exec(line.text)?.[1]) {
    case "ERROR":
      return "bad";
    case "WARN":
      return "warn";
    case "DEBUG":
    case "TRACE":
      return "muted";
    default:
      return "plain";
  }
}

/**
 * 系统日志的等级阈值候选。次序按响度而不是字母序,因为它是阈值:选 `WARN` 就同时看见 WARN 与
 * ERROR。访问日志的行没有等级,所以这个筛选只在看得见系统日志的时候出现。
 */
const LEVEL_OPTIONS: { value: LogLevelFilter; label: string }[] = [
  { value: "all", label: "全部" },
  { value: "debug", label: "DEBUG" },
  { value: "info", label: "INFO" },
  { value: "warn", label: "WARN" },
  { value: "error", label: "ERROR" },
];

/** 访问行尾部的 ` site=<名字> `;错误行没有这一段,所以选了站点之后它们会被滤掉 */
function siteOf(line: LogLine): string | null {
  const found = /(?:^|\s)site=(\S+)(?:\s|$)/.exec(line.text);
  return found ? found[1] : null;
}

/**
 * 日志页:这个进程刚写了什么。
 *
 * 数据来自 `GET /logs/stream`(docs/07-admin-api.md),**不是** tail 文件:访问日志没配 `file`
 * 时那些行只出现在 stderr,系统日志(接口里的 `kind=error`)压根没有自己的文件,两种情况都不该在
 * 页面上消失。后端在内存
 * 里为每种日志留最近 500 行,这条流从那里开始,然后一行一行推过来。
 *
 * 三件容易做错的事在这里都有明确说法:
 * - 标签页切走就断开(与其他页面停轮询同理),回来带 `Last-Event-ID` 续上,所以后台那段时间只要
 *   还在环形缓冲里就一行不丢;
 * - 缓冲写满导致真丢了,后端发一个 `gap` 事件,页面把它说出来,而不是给一段悄悄少了几行的列表
 *   假装连续;
 * - 用户往上翻历史时不抢滚动条,否则新行永远把他顶走。
 */
export default function Logs() {
  const ready = useApiReady();
  const hidden = useHiddenTab();
  const { token: theme } = antdTheme.useToken();
  const [kind, setKind] = useState<LogKind>("access");
  const [follow, setFollow] = useState(true);
  const [site, setSite] = useState<string>("");
  // 切回纯访问视图时不清零这个选择:控件只是不显示,回来还能看见自己刚才筛到哪一级
  const [level, setLevel] = useState<LogLevelFilter>("all");
  const stream = useLogStream({ kind, level, follow, tail: 200, enabled: ready && !hidden });

  // 站点下拉的候选来自配置而不是日志:访问行里的 site= 是渲染时才知道的字符串,而且此刻屏幕上
  // 可能一行都还没有
  const sites = useQuery({
    queryKey: ["sites"],
    queryFn: getSites,
    enabled: ready,
    refetchInterval: hidden ? false : 60_000,
    refetchIntervalInBackground: false,
  });
  const siteOptions = useMemo(
    () => [{ value: "", label: "全部站点" }, ...(sites.data?.sites ?? []).map((entry) => ({ value: entry.name, label: entry.name }))],
    [sites.data],
  );
  const shown = useMemo(() => (site ? stream.lines.filter((line) => siteOf(line) === site) : stream.lines), [stream.lines, site]);

  // ---- 滚动:贴在底部才跟着新行走;用户翻上去之后就把控制权还给他 ----
  const box = useRef<HTMLDivElement>(null);
  const stuck = useRef(true);
  /** 上一次的行数,好知道这一波来了几行 */
  const count = useRef(0);
  const [behind, setBehind] = useState(0);
  const onScroll = useCallback(() => {
    const el = box.current;
    if (!el) return;
    const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
    stuck.current = atBottom;
    if (atBottom) setBehind(0);
  }, []);
  useEffect(() => {
    const arrived = shown.length - count.current;
    count.current = shown.length;
    const el = box.current;
    if (!el) return;
    if (stuck.current) {
      el.scrollTop = el.scrollHeight;
      return;
    }
    // 没贴在底部:数着新来的行,「跳到最新」才有数字可报
    if (arrived > 0) setBehind((held) => held + arrived);
  }, [shown.length]);
  const jump = useCallback(() => {
    const el = box.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
    stuck.current = true;
    setBehind(0);
  }, []);

  const toneColor = (tone: Tone): string =>
    ({
      plain: theme.colorText,
      muted: theme.colorTextTertiary,
      note: theme.colorTextSecondary,
      warn: theme.colorWarning,
      bad: theme.colorError,
    })[tone];

  const status = (() => {
    if (!ready) return { color: "default", text: "未连接", note: "先登录" };
    if (hidden) return { color: "default", text: "后台暂停", note: "标签页切走了,回来自动续上" };
    switch (stream.state) {
      case "open":
        return { color: "success", text: follow ? "实时" : "已读完", note: "" };
      case "connecting":
        return { color: "processing", text: "连接中", note: "" };
      case "error":
        return { color: "error", text: "断开", note: stream.problem ?? "" };
      default:
        return { color: "default", text: "未连接", note: "" };
    }
  })();

  return (
    <Space direction="vertical" size={12} style={{ width: "100%" }}>
      <Card size="small">
        <Space wrap size={12}>
          <Segmented
            value={kind}
            onChange={(next) => setKind(next as LogKind)}
            options={[
              { value: "access", label: "访问日志" },
              // 接口里那个 kind 还叫 `error`,但这条流装的是 `logger.rs` 收下的**全部**日志:
              // info、warn、error 与慢请求的 `slow` 行都在里面,前台就是 stderr。叫「错误日志」会让人
              // 以为只有出事才有内容,于是出事时才去看
              { value: "error", label: "系统日志" },
              { value: "both", label: "两者" },
            ]}
          />
          {kind === "access" ? null : (
            <Hint title="按等级阈值筛系统日志那些行:选 WARN 就只看 WARN 与 ERROR。访问日志没有等级,不受影响">
              <Select value={level} onChange={setLevel} options={LEVEL_OPTIONS} style={{ minWidth: 110 }} />
            </Hint>
          )}
          <Hint title="按访问行尾部的 site= 过滤;系统日志不分站点,所以选站点时只筛访问行">
            <Select value={site} onChange={setSite} options={siteOptions} style={{ minWidth: 160 }} disabled={kind === "error"} />
          </Hint>
          <Space size={6}>
            <Switch checked={follow} onChange={setFollow} size="small" />
            <Typography.Text>跟随</Typography.Text>
          </Space>
          <Button size="small" icon={<ReloadOutlined />} onClick={stream.restart}>
            重连
          </Button>
          <Button size="small" onClick={stream.clear} disabled={shown.length === 0}>
            清空
          </Button>
          <Tag color={status.color}>{status.text}</Tag>
          {status.note ? <Typography.Text type="secondary">{status.note}</Typography.Text> : null}
        </Space>
      </Card>

      {stream.generationReset ? (
        <Alert type="warning" showIcon title="日志进程已更换,旧进程的实时日志无法续传" />
      ) : null}
      {stream.dropped > 0 ? (
        <Alert
          type="warning"
          showIcon
          title="日志流有缺口,部分事件未能补回"
          description="完整的在日志文件里:访问日志看 server.access_log.file,系统日志看 stderr(或 daemon 模式下的 server.error_log)。"
        />
      ) : null}

      <div style={{ position: "relative" }}>
        <div
          ref={box}
          onScroll={onScroll}
          style={{
            height: "calc(100vh - 320px)",
            minHeight: 320,
            overflow: "auto",
            background: theme.colorFillQuaternary,
            border: `1px solid ${theme.colorBorderSecondary}`,
            borderRadius: theme.borderRadius,
            padding: "8px 12px",
            fontFamily: MONO,
            fontSize: 12.5,
            lineHeight: 1.7,
          }}
        >
          {shown.length === 0 ? (
            <Typography.Text type="secondary" style={{ fontFamily: MONO }}>
              {stream.state === "open" ? (follow ? "连上了,在等下一行。" : "这个进程此刻没有可给的行。") : "……"}
            </Typography.Text>
          ) : (
            shown.map((line) => (
              <div key={line.id ?? line.seq} style={{ color: toneColor(toneOf(line)), whiteSpace: "pre-wrap", wordBreak: "break-all" }}>
                {line.text}
              </div>
            ))
          )}
        </div>
        {behind > 0 ? (
          <Button size="small" icon={<ArrowDownOutlined />} onClick={jump} style={{ position: "absolute", right: 12, bottom: 12 }}>
            跳到最新(+{behind})
          </Button>
        ) : null}
      </div>

      <Typography.Text type="secondary" style={{ fontSize: 12.5 }}>
        orbweb 在内存里为每种日志留最近 {stream.hello?.capacity ?? 500} 行
        {stream.hello
          ? `(此刻:访问 ${stream.hello.held.access} 行、系统 ${stream.hello.held.error} 行)。这条流从那里开始,更早的在日志文件里。`
          : ";这条流还没报过它手里有多少。"}
      </Typography.Text>
    </Space>
  );
}
