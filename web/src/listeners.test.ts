import { describe, expect, it } from "vitest";
import {
  appendListen,
  DEFAULT_LISTENERS,
  listenBlock,
  parseListeners,
  pendingListeners,
  setListenAddr,
  setListenH2,
} from "./listeners";

const yaml = (lines: string[]): string => lines.join("\n");

const twoListeners = yaml([
  "listen:",
  "  - id: web",
  "    addr: 127.0.0.1:18080",
  "  # 这个口终止 TLS",
  "  - id: web-tls",
  "    addr: 127.0.0.1:18443",
  "    tls:",
  "      cert: ../conf/certs/example.crt",
  "      key: ../conf/certs/example.key",
  "      h2: true",
  "",
  "sites: []",
  "",
]);

describe("parseListeners", () => {
  it("块式的两条都读出来,带 tls 块的那条算 TLS 口", () => {
    expect(parseListeners(twoListeners)).toEqual([
      { id: "web", addr: "127.0.0.1:18080", tls: false, line: 1, addrLine: 2 },
      {
        id: "web-tls",
        addr: "127.0.0.1:18443",
        tls: true,
        cert: "../conf/certs/example.crt",
        key: "../conf/certs/example.key",
        h2: true,
        h2Line: 9,
        line: 4,
        addrLine: 5,
      },
    ]);
  });

  it("注释与空行不算条目,下一个顶层键到此为止", () => {
    const config = yaml([
      "listen:",
      "  - id: web",
      "    addr: :80",
      "",
      "  # 底下这几行是别的段,别当条目",
      "  - id: web-tls",
      "    addr: :443",
      "    tls: null",
      "sites: []",
      "  - id: 缩进在段外的不算",
    ]);
    expect(parseListeners(config).map((l) => [l.id, l.addr, l.tls])).toEqual([
      ["web", ":80", false],
      ["web-tls", ":443", false],
    ]);
  });

  it("单行流式写法也认", () => {
    const config = yaml(['listen:', '  - {id: web, addr: "127.0.0.1:8080"}', "sites: []"]);
    expect(parseListeners(config)).toEqual([
      { id: "web", addr: "127.0.0.1:8080", tls: false, line: 1, addrLine: 1 },
    ]);
  });

  it("文件里没有 listen: 段就是空,不猜", () => {
    expect(parseListeners(yaml(["sites: []"]))).toEqual([]);
  });
});

describe("listenBlock / appendListen", () => {
  it("明文口就两行,不添没写过的键", () => {
    expect(listenBlock({ id: "web-extra", addr: "0.0.0.0:8081", tls: false })).toBe(
      yaml(["  - id: web-extra", "    addr: 0.0.0.0:8081", ""]),
    );
  });

  it("TLS 口带出 tls 块,h2 只在显式关掉时才写(默认就是 true)", () => {
    expect(listenBlock({ id: "web-tls", addr: "0.0.0.0:443", tls: true, cert: "a.crt", key: "a.key" })).toBe(
      yaml(["  - id: web-tls", "    addr: 0.0.0.0:443", "    tls:", "      cert: a.crt", "      key: a.key", ""]),
    );
    expect(listenBlock({ id: "t", addr: ":443", tls: true, cert: "a.crt", key: "a.key", h2: false })).toContain(
      "      h2: false",
    );
  });

  it("接在 listen: 段末尾,后面的顶层键与注释一个字不动", () => {
    const config = yaml([...twoListeners.split("\n").slice(0, 10), "", "sites: []", "include: [conf.d]", ""]);
    const out = appendListen(config, { id: "web-extra", addr: "0.0.0.0:8081", tls: false });
    expect(out).toContain("      h2: true\n  - id: web-extra\n    addr: 0.0.0.0:8081\n\nsites: []\ninclude: [conf.d]");
    expect(out).toContain("  # 这个口终止 TLS\n  - id: web-tls");
    expect(parseListeners(out).map((l) => l.id)).toEqual(["web", "web-tls", "web-extra"]);
  });

  it("文件里还没有 listen: 段就整段建出来", () => {
    const out = appendListen(yaml(["sites: []"]), { id: "web", addr: "0.0.0.0:80", tls: false });
    expect(out).toContain("listen:\n  - id: web\n    addr: 0.0.0.0:80");
    expect(parseListeners(out).map((l) => l.id)).toEqual(["web"]);
  });

  it("默认两条就是明文 :80 与 TLS :443,两条都建得出", () => {
    const out = DEFAULT_LISTENERS.reduce((acc, listener) => appendListen(acc, listener), yaml(["sites: []"]));
    expect(parseListeners(out).map((l) => [l.id, l.addr, l.tls])).toEqual([
      ["80端口", "0.0.0.0:80", false],
      ["443端口", "0.0.0.0:443", true],
    ]);
  });
});

describe("setListenAddr", () => {
  it("只换那一条的 addr: 那一行,裸写的不会被加引号,邻居与注释不动", () => {
    const out = setListenAddr(twoListeners, "web", "0.0.0.0:80");
    expect(out).toBe(
      yaml([
        "listen:",
        "  - id: web",
        "    addr: 0.0.0.0:80",
        "  # 这个口终止 TLS",
        "  - id: web-tls",
        "    addr: 127.0.0.1:18443",
        "    tls:",
        "      cert: ../conf/certs/example.crt",
        "      key: ../conf/certs/example.key",
        "      h2: true",
        "",
        "sites: []",
        "",
      ]),
    );
  });

  it("带引号的写法保持带引号,行尾注释留着", () => {
    const config = yaml(['listen:', '  - id: "web"', '    addr: ":80" # 换端口时改这里', "sites: []"]);
    expect(setListenAddr(config, "web", ":8080")).toBe(
      yaml(['listen:', '  - id: "web"', '    addr: ":8080" # 换端口时改这里', "sites: []"]),
    );
  });

  it("流式那一条改的是那一段里的值", () => {
    const config = yaml(['listen:', '  - {id: web, addr: "127.0.0.1:8080"}', "sites: []"]);
    expect(setListenAddr(config, "web", "0.0.0.0:80")).toBe(yaml(['listen:', '  - {id: web, addr: "0.0.0.0:80"}', "sites: []"]));
  });

  it("中文名(默认那两条就是)读得出也改得动", () => {
    const config = DEFAULT_LISTENERS.reduce((acc, listener) => appendListen(acc, listener), yaml(["sites: []"]));
    expect(setListenAddr(config, "443端口", "0.0.0.0:8443")).toContain("  - id: 443端口\n    addr: 0.0.0.0:8443");
    expect(parseListeners(setListenAddr(config, "80端口", ":8080")).map((l) => [l.id, l.addr])).toEqual([
      ["80端口", ":8080"],
      ["443端口", "0.0.0.0:443"],
    ]);
  });

  it("文件里没那条就直说,不悄悄什么都不改", () => {
    expect(() => setListenAddr(twoListeners, "nope", ":80")).toThrow("`nope`");
  });
});

describe("pendingListeners", () => {
  const live = [
    { listen: "web", addr: "127.0.0.1:18080", sites: 3, tls: false, h2: false },
    { listen: "web-tls", addr: "127.0.0.1:18443", sites: 3, tls: true, h2: true },
  ];

  it("文件与在听的一样就没有待生效", () => {
    expect(pendingListeners(parseListeners(twoListeners), live)).toEqual([]);
  });

  it("只在文件里的算新增,地址不一样的算搬家并给出两个地址", () => {
    const defs = parseListeners(twoListeners).map((l) =>
      l.id === "web-tls" ? { ...l, addr: "0.0.0.0:443" } : l,
    );
    expect(pendingListeners(defs, live)).toEqual([
      { id: "web-tls", kind: "moved", file: "0.0.0.0:443", live: "127.0.0.1:18443" },
    ]);
    expect(pendingListeners([...parseListeners(twoListeners), { id: "extra", addr: ":8081", tls: false, line: 9 }], live)).toEqual([
      { id: "extra", kind: "added", file: ":8081" },
    ]);
  });

  it("文件里删掉的那条还在听,要等重启才真停", () => {
    expect(pendingListeners([{ id: "web", addr: "127.0.0.1:18080", tls: false, line: 1 }], live)).toEqual([
      { id: "web-tls", kind: "removed", live: "127.0.0.1:18443" },
    ]);
  });
});

describe("parseListeners 的 h2", () => {
  it("块式里写了 h2 就按写的读,没写就是 undefined(= 默认开)", () => {
    const [plain, tls] = parseListeners(twoListeners);
    expect(plain.h2).toBeUndefined();
    expect(tls.h2).toBe(true);
    expect(tls.h2Line).toBe(9);
    expect(parseListeners(twoListeners.replace("      h2: true", "      h2: false"))[1].h2).toBe(false);
  });

  it("tls 写成单行流式时也读得出 h2", () => {
    const [item] = parseListeners(
      yaml(["listen:", "  - {id: web, addr: \":443\", tls: {cert: a.crt, key: a.key, h2: false}}", "sites: []"]),
    );
    expect(item.tls).toBe(true);
    expect(item.h2).toBe(false);
  });
});

describe("setListenH2", () => {
  it("块式已有那一行就换掉它,注释与邻居一个字不动", () => {
    expect(setListenH2(twoListeners, "web-tls", false)).toBe(twoListeners.replace("      h2: true", "      h2: false"));
  });

  it("tls 块里没写过就插在块尾,下一条与顶层键不动", () => {
    const config = yaml([
      "listen:",
      "  - id: web",
      "    addr: 127.0.0.1:18080",
      "  - id: web-tls",
      "    addr: 127.0.0.1:18443",
      "    tls:",
      "      cert: a.crt",
      "      key: a.key",
      "",
      "sites: []",
      "",
    ]);
    expect(setListenH2(config, "web-tls", false)).toBe(
      yaml([
        "listen:",
        "  - id: web",
        "    addr: 127.0.0.1:18080",
        "  - id: web-tls",
        "    addr: 127.0.0.1:18443",
        "    tls:",
        "      cert: a.crt",
        "      key: a.key",
        "      h2: false",
        "",
        "sites: []",
        "",
      ]),
    );
  });

  it("tls 的单行流式写法:补一个 h2,已有就换而不是再补一个", () => {
    const added = setListenH2(
      yaml(["listen:", "  - {id: web, addr: \":443\", tls: {cert: a, key: b}}", "sites: []"]),
      "web",
      false,
    );
    expect(added).toContain("tls: {cert: a, key: b, h2: false}");
    const replaced = setListenH2(
      yaml(["listen:", "  - {id: web, addr: \":443\", tls: {cert: a, h2: false}}", "sites: []"]),
      "web",
      true,
    );
    expect(replaced).toContain("tls: {cert: a, h2: true}");
    expect(replaced.match(/h2:/g)?.length).toBe(1);
  });

  it("明文口没有 ALPN 可谈,调它就是错;名字打错了也是错", () => {
    expect(() => setListenH2(twoListeners, "web", false)).toThrow(/tls/);
    expect(() => setListenH2(twoListeners, "no-such", false)).toThrow(/no-such/);
  });
});
