import { describe, expect, it } from "vitest";
import { lineRange, locateError, nthListItem } from "./locateError";

const site = ["name: demo-shop", "server_names: [shop.test]", "listen: [web]", "locations:", "  - path: /", "    upstream: echo"].join("\n");

describe("locateError", () => {
  it("用后端给的行号", () => {
    // 8 是扫描器放弃的位置,7 是那个没写冒号的键 —— 要的是后者
    const message = "the body is not a YAML document: could not find expected ':' at line 6 column 1, while scanning a simple key at line 5 column 1";
    expect(locateError(site, message)).toEqual({ line: 5, column: 1, via: "line" });
    expect(locateError(site, "the body is not a YAML document: mapping values are not allowed here at line 4 column 12")).toEqual({ line: 4, column: 12, via: "line" });
  });

  it("行号越界就不认它(保存时校验的是整份文件)", () => {
    expect(locateError(site, "tmp/x.yaml: bad thing at line 91 column 5")).toBeNull();
  });

  it("值命中优先于序号:location #1 里写坏的是它那一行 upstream,不是它的开头", () => {
    const text = [site, "  - path: /api", "    upstream: api"].join("\n");
    expect(locateError(text, "site `demo-shop` location #1: unknown upstream `api`")).toEqual({ line: 8, via: "value" });
  });

  it("值找不到时才轮到序号", () => {
    const text = [site, "  - path: /api", "    upstream: api"].join("\n");
    expect(locateError(text, "site `demo-shop` location #1: needs `path`, or something to match")).toEqual({ line: 7, via: "path" });
  });

  it("没有 location #K 时按错误里点名的值找", () => {
    expect(locateError(site, "site `demo-shop`: unknown upstream `echo`")).toEqual({ line: 6, via: "value" });
  });

  it("值不在正文里时退回条目开头,而不是什么都不指", () => {
    expect(locateError(site, "site `demo-shop`: unknown upstream `nosuch`")).toEqual({ line: 1, via: "subject" });
  });

  it("值要成词,不被更长的串吃掉", () => {
    const text = ["locations:", "  - path: /api", "    upstream: echo-api"].join("\n");
    expect(locateError(text, "unknown upstream `echo`")).toBeNull();
  });

  it("值在引号与方括号里也算", () => {
    expect(locateError(site, "duplicate server_names entry `shop.test`")).toEqual({ line: 2, via: "value" });
  });

  it("句子只点名字段时指到那个键", () => {
    expect(locateError(site, "site `demo-shop`: needs `listen`, or nothing at all")).toEqual({ line: 3, via: "key" });
  });

  it("点名的键在正文里时优先指它,而不是条目开头", () => {
    expect(locateError(site, "site `demo-shop`: needs `server_names`, or `default_site: true` to catch unmatched hosts")).toEqual({ line: 2, via: "key" });
  });

  it("sites[N] 指到第 N 个站点(0-based)", () => {
    const text = ["sites:", "  - name: a", "    listen: [web]", "  - name: b", "    listen: [web]"].join("\n");
    expect(locateError(text, "tmp/x.yaml: sites[1]: duplicate field `server_names` at line 99 column 5")).toEqual({ line: 4, via: "path" });
  });

  it("认不出来就返回 null,不猜一行", () => {
    expect(locateError(site, "配置里有互相矛盾的东西")).toBeNull();
    expect(locateError("", "whatever")).toBeNull();
  });

  it("注释行不算键", () => {
    const text = ["# listen: [web]", "locations:", "  - path: /"].join("\n");
    expect(locateError(text, "needs `listen`")).toBeNull();
  });
});

describe("nthListItem", () => {
  it("更深缩进的 dash 不算同级的条目", () => {
    const lines = ["locations:", "  - path: /", "    cache:", "      - path: /static", "        status: [200]", "  - path: /api"].join("\n").split("\n");
    expect(nthListItem(lines, "locations", 1)).toBe(6);
    expect(nthListItem(lines, "locations", 0)).toBe(2);
  });

  it("段不存在或序号越界就是找不到", () => {
    const lines = ["locations:", "  - path: /"].join("\n").split("\n");
    expect(nthListItem(lines, "locations", 5)).toBeNull();
    expect(nthListItem(lines, "servers", 0)).toBeNull();
  });
});

describe("lineRange", () => {
  it("给出一整行的字符区间", () => {
    expect(lineRange(site, 1)).toEqual({ start: 0, end: 15 });
    expect(lineRange(site, 6)).toEqual({ start: site.length - "    upstream: echo".length, end: site.length });
  });

  it("越界的行夹到最后一行", () => {
    expect(lineRange(site, 999).end).toBe(site.length);
  });
});
