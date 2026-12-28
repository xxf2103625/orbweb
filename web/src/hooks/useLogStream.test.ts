import { describe, expect, it } from "vitest";
import { connectRequest, parseFrame, parseLogId, splitFrames } from "./useLogStream";

/**
 * 这些函数只有一件事可错:**一帧日志不能凭空消失,也不能变成半行;筛选条件不能悄悄少带一个**。
 * 而它们经手的正是 `/logs/stream` 的字节与查询串,所以后端一改事件名、浏览器一个 chunk 切在帧
 * 中间、或者重连时把参数写漏,都在这里见分晓。
 */

/** 查询串读成键值对,断言才不用管参数的先后次序 */
function queryOf(url: string): URLSearchParams {
  return new URL(url, "http://orbweb.test/").searchParams;
}

describe("parseLogId", () => {
  it("keeps generation-qualified cursors distinct and accepts legacy numeric cursors", () => {
    expect(parseLogId("0123456789abcdef0123456789abcdef:42")).toEqual({ generation: "0123456789abcdef0123456789abcdef", seq: 42 });
    expect(parseLogId("42")).toEqual({ generation: "", seq: 42 });
    expect(parseLogId("bad:42")).toBeNull();
  });
});
describe("connectRequest", () => {
  const base = { kind: "error" as const, level: "all" as const, follow: true, tail: 200, lastId: null };

  it("选了等级就写进查询串,后端才知道要按阈值滤系统日志那些行", () => {
    const { url } = connectRequest({ ...base, kind: "both", level: "warn" });
    const query = queryOf(url);
    expect(query.get("level")).toBe("warn");
    // 等级是加在原有参数上的,不能把 kind/tail 挤掉:两者一起决定这条流从哪儿开始给
    expect(query.get("kind")).toBe("both");
    expect(query.get("tail")).toBe("200");
    expect(url.startsWith("/logs/stream?")).toBe(true);
  });

  it("缺省的 all 不写进查询串:后端本来就按 all 办,写出来只会多一个能写错的值", () => {
    expect(queryOf(connectRequest({ ...base }).url).has("level")).toBe(false);
  });

  it("纯访问日志不带等级:那些行没有等级,带着会让人以为它们也被筛过", () => {
    const query = queryOf(connectRequest({ ...base, kind: "access", level: "error" }).url);
    expect(query.has("level")).toBe(false);
    expect(query.get("kind")).toBe("access");
  });

  it("断线重连:带 Last-Event-ID 的同时等级不能掉,否则屏幕会从阈值悄悄变回全量", () => {
    const { url, headers } = connectRequest({ ...base, level: "warn", lastId: "0123456789abcdef0123456789abcdef:42" });
    expect(headers["last-event-id"]).toBe("0123456789abcdef0123456789abcdef:42");
    expect(queryOf(url).get("level")).toBe("warn");
  });

  it("第一次连接不带 Last-Event-ID:要的是尾巴,不是从进程写下的第一行开始", () => {
    expect(connectRequest({ ...base, level: "warn" }).headers["last-event-id"]).toBeUndefined();
  });
});

describe("parseFrame", () => {
  it("读出一行日志的事件名、行号与正文", () => {
    const frame = parseFrame('event: access\nid: 42\ndata: [2026-12-24 20:21:53 +0800] 127.0.0.1 - - "GET /x HTTP/1.1" 404 23 "-" "curl/8.7.1"');
    expect(frame).toEqual({
      event: "access",
      id: "42",
      data: '[2026-12-24 20:21:53 +0800] 127.0.0.1 - - "GET /x HTTP/1.1" 404 23 "-" "curl/8.7.1"',
    });
  });

  it("把保活注释当空气,不然它会在日志列表里挂出一行空行", () => {
    expect(parseFrame(": ping")).toBeNull();
    // 只有 event 没有 data 的帧同理:没有内容就没有行
    expect(parseFrame("event: hello")).toBeNull();
  });

  it("多行 data 拼回一行(SSE 用多个 data 字段表示同一行的换行)", () => {
    expect(parseFrame("event: error\ndata: 第一行\ndata: 第二行")).toEqual({
      event: "error",
      id: null,
      data: "第一行\n第二行",
    });
  });

  it("只吃掉冒号后的那一个空格,正文自己的缩进得留着", () => {
    // 三个空格:吃掉一个属于分隔符的,剩下两个是正文自己的
    expect(parseFrame("data:   缩进两格")?.data).toBe("  缩进两格");
  });
});

describe("splitFrames", () => {
  it("切出完整的帧,把没写完的半帧留给下一次", () => {
    const [frames, rest] = splitFrames("event: access\nid: 1\ndata: a\n\nevent: access\nid: 2\ndata: b\n\nev");
    expect(frames).toEqual(["event: access\nid: 1\ndata: a", "event: access\nid: 2\ndata: b"]);
    expect(rest).toBe("ev");
  });

  it("chunk 切在帧中间也不丢行:两次读取合起来还是两行", () => {
    const stream = "event: access\nid: 1\ndata: 一\n\nevent: error\nid: 2\ndata: 二\n\n";
    const first = stream.slice(0, 20);
    const [frames, rest] = splitFrames(first);
    const [more, tail] = splitFrames(rest + stream.slice(20));
    expect([...frames, ...more].map(parseFrame)).toEqual([
      { event: "access", id: "1", data: "一" },
      { event: "error", id: "2", data: "二" },
    ]);
    expect(tail).toBe("");
  });

  it("认 CRLF 换行", () => {
    const [frames] = splitFrames("event: access\r\nid: 7\r\ndata: crlf\r\n\r\n");
    expect(parseFrame(frames[0])).toEqual({ event: "access", id: "7", data: "crlf" });
  });

  it("does not split a CRLF pair across chunks into an empty line", () => {
    const [first, rest] = splitFrames("event: access\r");
    expect(first).toEqual([]);
    const [frames, tail] = splitFrames(rest + "\nid: 7\r\ndata: crlf\r\n\r\n");
    expect(frames.map(parseFrame)).toEqual([{ event: "access", id: "7", data: "crlf" }]);
    expect(tail).toBe("");
  });
});
