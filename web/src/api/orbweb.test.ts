import { describe, expect, it } from "vitest";
import { noteHeader } from "./orbweb";

/**
 * 「为什么改」走 `X-Orbweb-Note` 请求头(docs/07-admin-api.md 的「备注」)。两个地方值得钉住:
 * 一是**空就别发** —— 后端把「有这个头」当成有人真写了话,发一个空头等于在审计里留一条空备注;
 * 二是**必须 percent-encode** —— HTTP 头只能装 Latin-1,中文原样塞进去,axios 会在浏览器里直接
 * 抛 `Invalid character`,那次保存连请求都发不出去。
 */
const header = (note?: string) => noteHeader(note)?.["X-Orbweb-Note"];

describe("noteHeader", () => {
  it("sends no header at all for a note nobody filled in", () => {
    expect(noteHeader()).toBeUndefined();
    expect(noteHeader("")).toBeUndefined();
    expect(noteHeader("   ")).toBeUndefined();
    expect(noteHeader("\n  \t")).toBeUndefined();
  });

  it("percent-encodes chinese so the request can even go out", () => {
    const sent = header("回滚昨晚的证书改动");
    expect(sent).toBe(encodeURIComponent("回滚昨晚的证书改动"));
    expect(sent).not.toContain("回");
    expect(decodeURIComponent(sent ?? "")).toBe("回滚昨晚的证书改动");
  });

  it("drops the whitespace around what the operator typed", () => {
    expect(decodeURIComponent(header("  换证书  ") ?? "")).toBe("换证书");
  });

  it("encodes a pasted newline instead of breaking the header", () => {
    const sent = header("第一行\n第二行");
    expect(sent).toContain("%0A");
    expect(sent).not.toContain("\n");
  });
});
