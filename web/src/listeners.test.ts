import { describe, expect, it } from "vitest";
import {
  appendListen,
  DEFAULT_LISTENERS,
  listenBlock,
  listenerOption,
  parseListeners,
  pendingListeners,
  protocolOf,
  setListenAddr,
  setListenH2,
  setListenThreads,
  threadsLabel,
} from "./listeners";

const yaml = (lines: string[]): string => lines.join("\n");
/** 单行流式写法的一条监听口,整份配置就它一条 */
const flow = (inner: string): string => yaml(["listen:", `  - ${inner}`, "sites: []"]);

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
    { listen: "web", addr: "127.0.0.1:18080", sites: 3, tls: false, h2: false, threads: 4 },
    { listen: "web-tls", addr: "127.0.0.1:18443", sites: 3, tls: true, h2: true, threads: 4 },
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

  it("文件里点了 threads 而 `/status` 报的不是那个数,就是「写了没生效」", () => {
    const defs = parseListeners(twoListeners).map((l) => (l.id === "web" ? { ...l, threads: 6 } : l));
    expect(pendingListeners(defs, live)).toEqual([{ id: "web", kind: "threads", fileThreads: 6, liveThreads: 4 }]);
  });

  it("没写 threads 就不比:摊到几个只有后端的 `worker_shares` 知道,页面不猜", () => {
    expect(pendingListeners(parseListeners(twoListeners), live.map((l) => ({ ...l, threads: 1 })))).toEqual([]);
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

/**
 * `listen[].threads`:`server.threads` 是所有 listener 加起来的预算,写了这一行的口先扣掉自己那份。
 * 页面既不能把它读成 0,也不能自己把摊出来的那个数编一个 —— 那两个都会让屏幕上说的话与 `/status` 不一致。
 */
describe("threads(每口的 worker 线程数)", () => {
  const threeListeners = yaml([
    "listen:",
    "  - id: 80端口",
    "    addr: 0.0.0.0:80",
    "    threads: 1 # 只做 redirect_https",
    "  - id: 443端口",
    "    addr: 0.0.0.0:443",
    "    threads: 3",
    "    tls:",
    "      cert: ../conf/certs/example.crt",
    "      key: ../conf/certs/example.key",
    "  - id: admin",
    "    addr: 127.0.0.1:9090",
    "",
    "sites: []",
    "",
  ]);

  it("块式读得出写了的数与行号,没写的那一条是 undefined 而不是 0", () => {
    const [one, three, none] = parseListeners(threeListeners);
    expect([one.threads, one.threadsLine]).toEqual([1, 3]);
    expect([three.threads, three.threadsLine]).toEqual([3, 6]);
    expect(none.threads).toBeUndefined();
    expect(none.threadsLine).toBeUndefined();
  });

  it("`threads:` 写在 `tls:` 块之后也认,证书那几行不会被带坏", () => {
    const config = yaml([
      "listen:",
      "  - id: web",
      "    addr: :443",
      "    tls:",
      "      cert: a.crt",
      "    threads: 2",
      "sites: []",
    ]);
    const [item] = parseListeners(config);
    expect([item.threads, item.cert, item.tls]).toEqual([2, "a.crt", true]);
    expect(setListenThreads(config, "web", 5)).toBe(config.replace("    threads: 2", "    threads: 5"));
  });

  it("单行流式写法也读得出", () => {
    const config = yaml(['listen:', '  - {id: web, addr: "127.0.0.1:80", threads: 2}', "sites: []"]);
    expect(parseListeners(config)[0].threads).toBe(2);
    expect(parseListeners(yaml(['listen:', '  - {id: web, addr: ":80"}', "sites: []"]))[0].threads).toBeUndefined();
  });

  it("listenBlock 只在显式给了数时写这一行(把摊出来的数写死是噪音)", () => {
    expect(listenBlock({ id: "web", addr: "0.0.0.0:80", tls: false })).toBe(
      yaml(["  - id: web", "    addr: 0.0.0.0:80", ""]),
    );
    expect(listenBlock({ id: "web", addr: "0.0.0.0:80", tls: false, threads: 1 })).toBe(
      yaml(["  - id: web", "    addr: 0.0.0.0:80", "    threads: 1", ""]),
    );
    expect(listenBlock({ id: "t", addr: "0.0.0.0:443", tls: true, cert: "a.crt", key: "a.key", threads: 5 })).toBe(
      yaml(
        [
          "  - id: t",
          "    addr: 0.0.0.0:443",
          "    threads: 5",
          "    tls:",
          "      cert: a.crt",
          "      key: a.key",
          "",
        ],
      ),
    );
  });

  it("已有那一行就换掉它:行尾注释留着,邻居一个字不动", () => {
    expect(setListenThreads(threeListeners, "80端口", 2)).toBe(
      threeListeners.replace("    threads: 1 # 只做 redirect_https", "    threads: 2 # 只做 redirect_https"),
    );
  });

  it("没写过就插在 `addr:` 之后,`tls:` 块与下一条不动", () => {
    const out = setListenThreads(threeListeners, "admin", 2);
    expect(out).toContain("  - id: admin\n    addr: 127.0.0.1:9090\n    threads: 2\n\nsites: []");
    expect(out).toContain("    threads: 1 # 只做 redirect_https");
    expect(out).toContain("      key: ../conf/certs/example.key");
    expect(parseListeners(out).map((l) => [l.id, l.threads])).toEqual([
      ["80端口", 1],
      ["443端口", 3],
      ["admin", 2],
    ]);
  });

  it("传 null 删掉那一行回到摊预算;本来没写就一个字不动", () => {
    const out = setListenThreads(threeListeners, "443端口", null);
    expect(out).toBe(threeListeners.replace("    threads: 3\n", ""));
    expect(parseListeners(out).find((l) => l.id === "443端口")?.threads).toBeUndefined();
    expect(parseListeners(out).find((l) => l.id === "443端口")?.cert).toBe("../conf/certs/example.crt");
    expect(setListenThreads(threeListeners, "admin", null)).toBe(threeListeners);
  });

  it("流式那一条改的是那一段里的字段:已有就换、没有就补在 `addr` 之后、null 就摘掉", () => {
    expect(setListenThreads(flow('{id: web, addr: ":80", threads: 1}'), "web", 4)).toBe(
      flow('{id: web, addr: ":80", threads: 4}'),
    );
    expect(setListenThreads(flow('{id: web, addr: ":80"}'), "web", 2)).toBe(flow('{id: web, addr: ":80", threads: 2}'));
    expect(setListenThreads(flow('{id: web, addr: ":80", threads: 2}'), "web", null)).toBe(flow('{id: web, addr: ":80"}'));
    expect(setListenThreads(flow('{threads: 2, id: web, addr: ":80"}'), "web", null)).toBe(
      flow('{id: web, addr: ":80"}'),
    );
    // 嵌套的 `tls: {…}` 里那些逗号不是分隔符,不能跟着被重写
    expect(setListenThreads(flow('{id: web, addr: ":443", threads: 1, tls: {cert: a, key: b}}'), "web", 3)).toBe(
      flow('{id: web, addr: ":443", threads: 3, tls: {cert: a, key: b}}'),
    );
  });

  it("明文口也能改线程数(它不是 `tls` 的键);名字打错了是错", () => {
    expect(setListenThreads(twoListeners, "web", 1)).toContain("  - id: web\n    addr: 127.0.0.1:18080\n    threads: 1");
    expect(() => setListenThreads(twoListeners, "no-such", 2)).toThrow(/no-such/);
  });

  it("没写数的时候说「摊 server.threads」而不是编一个数", () => {
    expect(threadsLabel(undefined)).toBe("摊 server.threads");
    expect(threadsLabel(0)).toBe("0 个线程");
    expect(listenerOption({ listen: "443端口", addr: "0.0.0.0:443", sites: 2, tls: true, h2: true, threads: 5 })).toBe(
      "443端口 · HTTPS · 5 线程",
    );
    expect(listenerOption({ listen: "80端口", addr: "0.0.0.0:80", sites: 2, tls: false, h2: false, threads: 1 })).toBe(
      "80端口 · 1 线程",
    );
  });
});

describe("protocolOf", () => {
  it("明文口只说 h1:pingora 的 h2c 没打开,别声称一个它不收的能力", () => {
    // 实测:明文口收到 h2 连接预置回 `HTTP/1.1 400 Bad Request`(clientsim 第 17 条)
    expect(protocolOf({ tls: false })).toBe("h1");
    // `h2` 在明文口上没有意义,给了也不能变成页面承诺
    expect(protocolOf({ tls: false, h2: true })).toBe("h1");
  });

  it("TLS 口看 tls.h2,没写按默认开算", () => {
    expect(protocolOf({ tls: true })).toBe("h2 + h1");
    expect(protocolOf({ tls: true, h2: true })).toBe("h2 + h1");
    expect(protocolOf({ tls: true, h2: false })).toBe("只有 h1");
  });
});
