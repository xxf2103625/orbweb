import { describe, expect, it } from "vitest";
import { definedEntries } from "./appendEntry";
import { appendUpstream, setUpstreamH2, toServers, upstreamBlock } from "./newUpstream";

const up = { name: "shop-api", servers: [{ addr: "127.0.0.1:8080" }, { addr: "10.0.0.2:8080" }] };

describe("upstreamBlock", () => {
  it("没有权重就收成一行 flow 风格,那是配置里最常见的形状", () => {
    expect(upstreamBlock(up)).toBe(['  "shop-api":', '    servers: ["127.0.0.1:8080", "10.0.0.2:8080"]', ""].join("\n"));
  });

  it("有权重就展开成块,没权重的那几台仍用字符串写法", () => {
    expect(upstreamBlock({ name: "shop-api", servers: [{ addr: "a:1", weight: 3 }, { addr: "b:1" }] })).toBe(
      ['  "shop-api":', "    servers:", '      - addr: "a:1"', "        weight: 3", '      - "b:1"', ""].join("\n"),
    );
  });
});

describe("toServers", () => {
  it("空行不算一台,权重 1 不写进文件(那是默认值)", () => {
    expect(toServers([{ addr: " a:1 " }, { addr: "" }, { addr: "b:1", weight: 1 }, { addr: "c:1", weight: 4 }])).toEqual([
      { addr: "a:1", weight: undefined },
      { addr: "b:1", weight: undefined },
      { addr: "c:1", weight: 4 },
    ]);
  });
});

describe("appendUpstream", () => {
  it("已经有 upstreams 段时接在段尾,后面的顶层键与注释一个字不动", () => {
    const config = ["upstreams:", '  echo:', '    servers: ["127.0.0.1:18090"]', "", "# 站点写在别的文件里", "include: [conf.d]", ""].join("\n");
    const out = appendUpstream(config, up);
    const lines = out.split("\n");
    expect(lines.indexOf('  "shop-api":')).toBeLessThan(lines.indexOf("include: [conf.d]"));
    expect(out).toContain("# 站点写在别的文件里");
    expect(out).toContain('  echo:\n    servers: ["127.0.0.1:18090"]');
    // 段落之间还是只隔一个空行
    expect(out).not.toContain("\n\n\n");
  });

  it("文件里还没有 upstreams 段时整段追加,哪怕 sites 才是最后一段", () => {
    const out = appendUpstream("sites:\n  - name: \"one\"\n    locations: []\n", up);
    expect(out).toBe('sites:\n  - name: "one"\n    locations: []\n\nupstreams:\n' + upstreamBlock(up));
  });
});

describe("definedEntries", () => {
  const config = [
    "upstreams:",
    "  echo:",
    "    servers: [x]",
    '  "quoted":',
    "    servers: [y]",
    "  # 手写的一行注释不算名字",
    "",
    "sites:",
    "  - name: one",
    "",
  ].join("\n");

  it("认下段里那些名字,好让弹窗说「这名字已经有了」", () => {
    expect(definedEntries(config, "upstreams")).toEqual(["echo", "quoted"]);
  });

  it("没有那一段就是没有,而不是把整份文件的键都捞一遍", () => {
    expect(definedEntries("sites:\n  - name: one\n", "upstreams")).toEqual([]);
    expect(definedEntries("listen:\n  - id: web\n", "upstreams")).toEqual([]);
  });
});

describe("setUpstreamH2", () => {
  const twoUpstreams = [
    "upstreams:",
    "  echo:",
    '    servers: ["127.0.0.1:18090"]',
    '  "quoted":',
    '    servers: ["127.0.0.1:18091"]',
    "    h2: false",
    "",
    "sites: []",
    "",
  ].join("\n");

  it("已有那一行就换掉它,带引号的名字也认", () => {
    expect(setUpstreamH2(twoUpstreams, "quoted", true)).toBe(twoUpstreams.replace("    h2: false", "    h2: true"));
  });

  it("没写过就插在这一个条目的末尾,下一个条目与顶层键不动", () => {
    expect(setUpstreamH2(twoUpstreams, "echo", false)).toBe(
      [
        "upstreams:",
        "  echo:",
        '    servers: ["127.0.0.1:18090"]',
        "    h2: false",
        '  "quoted":',
        '    servers: ["127.0.0.1:18091"]',
        "    h2: false",
        "",
        "sites: []",
        "",
      ].join("\n"),
    );
  });

  it("名字对不上、或者根本没有那一段,都直说而不是悄悄什么都不改", () => {
    expect(() => setUpstreamH2(twoUpstreams, "nope", true)).toThrow("`nope`");
    expect(() => setUpstreamH2("sites: []", "echo", true)).toThrow("upstreams");
  });
});
