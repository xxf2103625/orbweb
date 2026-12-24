import { useCallback, useEffect, useRef, useState } from "react";
import { transportErrorText } from "../api/http";
import type { LogHello, LogLine } from "../api/types";
import { useSession } from "../store/session";

/** `?kind=` 的三种取值,照 docs/07-admin-api.md 的口径 */
export type LogKind = "access" | "error" | "both";
/** 这条连接此刻在不在读 */
export type StreamState = "idle" | "connecting" | "open" | "closed" | "error";

/**
 * 屏幕上最多留多少行。后端每种日志只留 500 行,这里留得多一截,是为了让断线重连补回来的行不至于
 * 把用户已经看到的行挤掉;再多就该去翻文件了。
 */
const KEEP = 4000;

/** 重连间隔(毫秒),用完最后一档就停在那儿:日志页不该变成打点器 */
const BACKOFF = [500, 1000, 2000, 5000, 10000];

interface Options {
  kind: LogKind;
  /** false = 只要这一波尾巴,读完就断(「跟随」关掉) */
  follow: boolean;
  /** 第一次打开往回要多少行 */
  tail: number;
  /** false 就不建连接:没填 token、标签页在后台 */
  enabled: boolean;
}

export interface LogStream {
  lines: LogLine[];
  state: StreamState;
  /** 最近一次失败的原因;连上之后清掉 */
  problem: string | null;
  /** 这次连接里被告知丢掉的行数(环形缓冲写满,或者这条流读不过来) */
  dropped: number;
  hello: LogHello | null;
  /** 立刻重连:接着上次的行号要,所以既不重复也不漏 */
  restart: () => void;
  /** 只清屏幕上的行,不动行号 —— 下一次重连仍然从刚才那儿接着来 */
  clear: () => void;
}

interface Frame {
  event: string;
  id: string | null;
  data: string;
}

/** 一帧 SSE。注释帧(`: ping`)与没有 data 的帧返回 null */
export function parseFrame(raw: string): Frame | null {
  let event = "message";
  let id: string | null = null;
  const data: string[] = [];
  for (const line of raw.split("\n")) {
    if (!line || line.startsWith(":")) continue;
    const colon = line.indexOf(":");
    const field = colon < 0 ? line : line.slice(0, colon);
    let value = colon < 0 ? "" : line.slice(colon + 1);
    // 规范说冒号后面那一个空格属于分隔符,不属于值
    if (value.startsWith(" ")) value = value.slice(1);
    if (field === "event") event = value;
    else if (field === "id") id = value;
    else if (field === "data") data.push(value);
  }
  if (data.length === 0) return null;
  return { event, id, data: data.join("\n") };
}

/** 按空行切帧;换行符可能是 CRLF,所以先统一。第二个返回值是没切完的半帧 */
export function splitFrames(buffer: string): [string[], string] {
  const text = buffer.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  const frames = text.split("\n\n");
  return [frames.slice(0, -1), frames[frames.length - 1]];
}

async function problemOf(res: Response): Promise<string> {
  const body: unknown = await res.json().catch(() => null);
  const sentence = (body as { error?: unknown } | null)?.error;
  if (typeof sentence === "string" && sentence.trim()) return sentence;
  return transportErrorText(res.status);
}

/**
 * `GET /logs/stream` 的读取端。
 *
 * 为什么不用 `EventSource`:它不能带请求头,而 orbweb 的凭据是 `Authorization: Bearer`
 * (docs/07-admin-api.md)。把 token 塞进 URL 也能跑,但那样 token 会进访问日志、进代理日志、进
 * 浏览器历史 —— 为一个前端的方便把凭据写进这三处不值。所以这里用 `fetch` 自己读流,顺带把重连
 * 与 `Last-Event-ID` 也握在自己手里。
 */
export default function useLogStream({ kind, follow, tail, enabled }: Options): LogStream {
  const token = useSession((state) => state.token);
  const clearSession = useSession((state) => state.clear);
  const [lines, setLines] = useState<LogLine[]>([]);
  const [state, setState] = useState<StreamState>("idle");
  const [problem, setProblem] = useState<string | null>(null);
  const [dropped, setDropped] = useState(0);
  const [hello, setHello] = useState<LogHello | null>(null);
  const [nonce, setNonce] = useState(0);
  /** 已经显示到第几行:重连时作为 `Last-Event-ID` 交回去 */
  const lastSeq = useRef(0);

  // 换一种日志就是换一条流:上一种的行留在屏幕上,只会让人以为它们属于这一种
  useEffect(() => {
    setLines([]);
    setHello(null);
    setDropped(0);
    setProblem(null);
    lastSeq.current = 0;
  }, [kind]);

  useEffect(() => {
    if (!enabled) {
      setState("idle");
      return;
    }
    const controller = new AbortController();
    let stopped = false;
    let timer: number | undefined;
    let tries = 0;

    const onFrame = (frame: Frame) => {
      if (frame.event === "hello") {
        try {
          setHello(JSON.parse(frame.data) as LogHello);
        } catch {
          setProblem("orbweb 的 hello 事件不是 JSON");
        }
        // 重新对上了,之前那次「丢了几行」的提示就该退场
        setDropped(0);
        return;
      }
      if (frame.event === "gap") {
        try {
          const gap = JSON.parse(frame.data) as { dropped?: number };
          setDropped((held) => held + (gap.dropped ?? 0));
        } catch {
          setProblem("orbweb 的 gap 事件不是 JSON");
        }
        return;
      }
      // 事件名就是日志种类,所以这里不用猜一行日志属于哪一种(见 docs/07 的 /logs/stream)
      if (frame.event !== "access" && frame.event !== "error") return;
      const seq = Number(frame.id);
      if (!Number.isFinite(seq) || seq <= lastSeq.current) return;
      lastSeq.current = seq;
      const line: LogLine = { seq, kind: frame.event, text: frame.data };
      // 每次都给 React 一个新数组:往当前那个数组上 push,引用没变,渲染就被跳过了
      // —— 行号一路前进,屏幕却停在旧行数,是最难看出来的一种坏法。
      setLines((held) => {
        const start = held.length + 1 > KEEP ? held.length + 1 - KEEP : 0;
        return [...held.slice(start), line];
      });
    };

    const connect = async () => {
      setState("connecting");
      const headers: Record<string, string> = { accept: "text/event-stream" };
      if (token) headers.authorization = `Bearer ${token}`;
      // 只有重连才带:第一次打开要的是尾巴,不是从进程写下的第一行开始
      if (lastSeq.current > 0) headers["last-event-id"] = String(lastSeq.current);
      const query = new URLSearchParams({ kind, tail: String(tail) });
      if (!follow) query.set("follow", "0");
      try {
        const res = await fetch(`/logs/stream?${query.toString()}`, { headers, signal: controller.signal });
        if (!res.ok) {
          // token 失效由服务端说了算:清掉之后顶栏的输入框会回来,查询也跟着停(enabled 变 false)
          if (res.status === 401) clearSession();
          setProblem(await problemOf(res));
          setState("error");
        } else if (!res.body) {
          setProblem("这个浏览器不支持流式读取(response 没有正文)");
          setState("error");
        } else {
          setProblem(null);
          setState("open");
          const reader = res.body.getReader();
          const decoder = new TextDecoder();
          let buffer = "";
          for (;;) {
            const { done, value } = await reader.read();
            if (done) break;
            buffer += decoder.decode(value, { stream: true });
            const [frames, rest] = splitFrames(buffer);
            buffer = rest;
            for (const frame of frames) {
              const parsed = parseFrame(frame);
              if (parsed) onFrame(parsed);
            }
          }
          if (!stopped) setState("closed");
        }
      } catch (err) {
        if (stopped) return;
        // 主动取消(换种类、切标签页、组件卸载)不是故障,不该在屏幕上留一条红字
        if (err instanceof DOMException && err.name === "AbortError") return;
        setProblem(`读日志流失败:${err instanceof Error ? err.message : String(err)}`);
        setState("error");
      }
      if (stopped || !follow) return;
      // 断了不算完:等一会儿带上行号再来,漏掉的行由后端的环形缓冲补
      tries += 1;
      timer = setTimeout(connect, BACKOFF[Math.min(tries - 1, BACKOFF.length - 1)]);
    };

    void connect();
    return () => {
      stopped = true;
      clearTimeout(timer);
      controller.abort();
    };
  }, [kind, follow, tail, enabled, token, nonce, clearSession]);

  const restart = useCallback(() => {
    setProblem(null);
    setNonce((held) => held + 1);
  }, []);
  const clear = useCallback(() => setLines([]), []);

  return { lines, state, problem, dropped, hello, restart, clear };
}
