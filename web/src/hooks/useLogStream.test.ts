import { describe, expect, it } from "vitest";
import { parseFrame, parseLogId, splitFrames } from "./useLogStream";

/**
 * 这两个函数只有一件事可错:**一帧日志不能凭空消失,也不能变成半行**。而它们读的正是
 * `/logs/stream` 的字节,所以后端一改事件名、浏览器一-个 chunk 切在帧中间,都在这里见分晓。
 */

describe("parseLogId", () => {
  it("keeps generation-qualified cursors distinct and accepts legacy numeric cursors", () => {
    expect(parseLogId("0123456789abcdef0123456789abcdef:42")).toEqual({ generation: "0123456789abcdef0123456789abcdef", seq: 42 });
    expect(parseLogId("42")).toEqual({ generation: "", seq: 42 });
    expect(parseLogId("bad:42")).toBeNull();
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
