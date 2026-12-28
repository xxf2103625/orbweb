import { useCallback, useEffect, useRef, useState } from "react";
import { transportErrorText } from "../api/http";
import type { LogHello, LogLine } from "../api/types";
import { useSession } from "../store/session";

/** `?kind=` 的三种取值,照 docs/07-admin-api.md 的口径 */
export type LogKind = "access" | "error" | "both";
/**
 * `?level=` 的取值,照 docs/07-admin-api.md 的口径。它是**阈值**而不是「只看这一级」:选 `warn`
 * 就同时看见 ERROR 与 WARN,所以页面上标签的次序与响度一致,不是字典序。
 */
export type LogLevelFilter = "all" | "debug" | "info" | "warn" | "error";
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
  /** 系统日志的等级阈值,`all` = 不过滤;访问日志的行没有等级,纯访问视图根本不带这个参数 */
  level: LogLevelFilter;
  /** false = 只要这一波尾巴,读完就断(「跟随」关掉) */
  follow: boolean;
  /** 第一次打开往回要多少行 */
  tail: number;
  /** false 就不建连接:没登录、标签页在后台 */
  enabled: boolean;
}

export interface LogStream {
  lines: LogLine[];
  state: StreamState;
  /** 最近一次失败的原因;连上之后清掉 */
  problem: string | null;
  /** 这次连接里被告知丢掉的行数(环形缓冲写满,或者这条流读不过来) */
  dropped: number;
  generationReset: boolean;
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

/** New servers include a process generation; old numeric ids remain readable during upgrades. */
export function parseLogId(id: string | null): { generation: string; seq: number } | null {
  if (!id) return null;
  const match = /^(?:([0-9a-f]{32}):)?([0-9]+)$/.exec(id);
  if (!match) return null;
  const seq = Number(match[2]);
  return Number.isSafeInteger(seq) ? { generation: match[1] ?? "", seq } : null;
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
  // A CR at the end of a chunk might be the first half of CRLF; keep it until the next chunk.
  const text = buffer.replace(/\r\n/g, "\n").replace(/\r(?!$)/g, "\n");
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
 * 一次连接要发出去的 URL 与请求头。
 *
 * 单独拿出来是因为「重连必须和第一次带同样的筛选条件」这件事最容易写漏:续传只认
 * `Last-Event-ID`,等级却得每次都在查询串上 —— 少带一次,屏幕就从阈值筛选悄悄变回全量,
 * 行变多了没人会去数。
 */
export function connectRequest(input: {
  kind: LogKind;
  level: LogLevelFilter;
  follow: boolean;
  tail: number;
  /** 重连时的续传游标;第一次连接是 null */
  lastId: string | null;
}): { url: string; headers: Record<string, string> } {
  const query = new URLSearchParams({ kind: input.kind, tail: String(input.tail) });
  // 等级只作用于系统日志那部分行:纯访问视图带一个不起作用的筛选条件,会让人以为访问行也被筛过。
  // 缺省的 `all` 同样不写 —— 后端本来就按 all 办,URL 短一点,报 422 时贴出来也好读。
  if (input.kind !== "access" && input.level !== "all") query.set("level", input.level);
  if (!input.follow) query.set("follow", "0");
  const headers: Record<string, string> = { accept: "text/event-stream" };
  // 只有重连才带:第一次打开要的是尾巴,不是从进程写下的第一行开始
  if (input.lastId) headers["last-event-id"] = input.lastId;
  return { url: `/logs/stream?${query.toString()}`, headers };
}

/**
 * `GET /logs/stream` 的读取端。
 *
 * 为什么用 `fetch` 而不是 `EventSource`:凭据是登录换来的会话 cookie(docs/07-admin-api.md),
 * 两种请求都会带上它,但重连的节奏、从第几行续(`Last-Event-ID`)、401 时把会话清掉这三件事
 * `EventSource` 都不肯交出来。把密码塞进 URL 倒是能用 `EventSource`,代价是密码进访问日志、
 * 进代理日志、进浏览器历史 —— 为一个前端的方便不值。
 */
export default function useLogStream({ kind, level, follow, tail, enabled }: Options): LogStream {
  const clearSession = useSession((state) => state.clear);
  const [lines, setLines] = useState<LogLine[]>([]);
  const [state, setState] = useState<StreamState>("idle");
  const [problem, setProblem] = useState<string | null>(null);
  const [dropped, setDropped] = useState(0);
  const [generationReset, setGenerationReset] = useState(false);
  const [hello, setHello] = useState<LogHello | null>(null);
  const [nonce, setNonce] = useState(0);
  /** 完整游标包含进程代际,不能只用进程内序号重连。 */
  const lastId = useRef<string | null>(null);

  // 换一种日志或换一个等级就是换一条流:旧行留在屏幕上,只会让人以为它们属于新的筛选条件;
  // 续传游标也必须清掉,否则新流会从旧游标接着来,把筛选之前看过的行当成已经给过了
  useEffect(() => {
    setLines([]);
    setHello(null);
    setDropped(0);
    setGenerationReset(false);
    setProblem(null);
    lastId.current = null;
  }, [kind, level]);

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
          const gap = JSON.parse(frame.data) as { dropped?: number; reason?: string };
          if (gap.reason === "generation") {
            setGenerationReset(true);
            lastId.current = parseLogId(frame.id) ? frame.id : null;
          }
          setDropped((held) => held + (gap.dropped ?? 0));
        } catch {
          setProblem("orbweb 的 gap 事件不是 JSON");
        }
        return;
      }
      // 事件名就是日志种类,所以这里不用猜一行日志属于哪一种(见 docs/07 的 /logs/stream)
      if (frame.event !== "access" && frame.event !== "error") return;
      const cursor = parseLogId(frame.id);
      if (!cursor || !frame.id) return;
      const previous = parseLogId(lastId.current);
      if (previous && previous.generation === cursor.generation && cursor.seq <= previous.seq) return;
      lastId.current = frame.id;
      const line: LogLine = { id: frame.id, seq: cursor.seq, kind: frame.event, text: frame.data };
      // 每次都给 React 一个新数组:往当前那个数组上 push,引用没变,渲染就被跳过了
      // —— 行号一路前进,屏幕却停在旧行数,是最难看出来的一种坏法。
      setLines((held) => {
        const start = held.length + 1 > KEEP ? held.length + 1 - KEEP : 0;
        return [...held.slice(start), line];
      });
    };

    const connect = async () => {
      setState("connecting");
      const { url, headers } = connectRequest({ kind, level, follow, tail, lastId: lastId.current });
      try {
        const res = await fetch(url, { headers, signal: controller.signal });
        if (!res.ok) {
          // 会话失效由服务端说了算:清掉之后登录屏会回来,查询也跟着停(enabled 变 false)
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
  }, [kind, level, follow, tail, enabled, nonce, clearSession]);

  const restart = useCallback(() => {
    setProblem(null);
    setNonce((held) => held + 1);
  }, []);
  const clear = useCallback(() => setLines([]), []);

  return { lines, state, problem, dropped, generationReset, hello, restart, clear };
}
