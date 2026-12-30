import { describe, expect, it } from "vitest";
import { appendSite, hasTlsListener, normalizePath, siteBlock } from "./newSite";

const site = { name: "shop", serverNames: ["shop.test"], listen: ["web"], upstream: "app-a" };

describe("siteBlock", () => {
  it("有 upstream 就直接转发", () => {
    expect(siteBlock(site)).toBe(
      ['  - name: "shop"', '    server_names: ["shop.test"]', "    listen: [web]", "    locations:", "      - path: /", '        upstream: "app-a"', ""].join("\n"),
    );
  });

  it("没有 upstream 也没有 root 就先回 404,不留一个指不到东西的 location", () => {
    const block = siteBlock({ ...site, upstream: undefined });
    expect(block).toContain("        return:");
    expect(block).not.toContain("upstream");
  });

  it("静态目录就是 root 一行:index 的默认值已经是 index.html,不重复写", () => {
    expect(siteBlock({ ...site, upstream: undefined, root: "/var/www/shop" })).toBe(
      ['  - name: "shop"', '    server_names: ["shop.test"]', "    listen: [web]", "    locations:", "      - path: /", '        root: "/var/www/shop"', ""].join("\n"),
    );
  });

  it("AI 网关写出 `ai_proxy:` 整块;没给的环境变量名不写那一行", () => {
    const block = siteBlock({ ...site, upstream: undefined, ai: { baseUrl: "https://gw.example.com/v1", clientKeyEnv: "AI_CLIENT_KEY" } });
    expect(block).toContain('        ai_proxy:\n          base_url: "https://gw.example.com/v1"\n          client_api_key_env: "AI_CLIENT_KEY"');
    expect(block).not.toContain("upstream:");
    expect(block).not.toContain("upstream_api_key_env");
  });

  it("后端与目录同时给时后端说话,不会写出一块两个出口的 location", () => {
    const block = siteBlock({ ...site, root: "/var/www/shop" });
    expect(block).toContain('        upstream: "app-a"');
    expect(block).not.toContain("root:");
  });

  it("前缀写进 path,`/api` 与 `/` 是两条不同的 location", () => {
    expect(siteBlock({ ...site, path: "api" })).toContain("      - path: /api");
    expect(siteBlock({ ...site, path: "" })).toContain("      - path: /");
  });
});

describe("normalizePath", () => {
  it("框外已经有个 `/` 了,所以用户填的前缀不带斜杠;手快多敲的要收掉", () => {
    expect(normalizePath("")).toBe("/");
    expect(normalizePath("/")).toBe("/");
    expect(normalizePath("api")).toBe("/api");
    expect(normalizePath("/api")).toBe("/api");
    expect(normalizePath("//api")).toBe("/api");
    expect(normalizePath("api/")).toBe("/api");
    expect(normalizePath("api/v1/")).toBe("/api/v1");
    expect(normalizePath("///")).toBe("/");
  });
});

describe("hasTlsListener", () => {
  const listeners = [
    { listen: "web", tls: false },
    { listen: "web-tls", tls: true },
  ];

  it("只看被选中的那些口,不看名字像不像 tls", () => {
    expect(hasTlsListener(listeners, ["web"])).toBe(false);
    expect(hasTlsListener(listeners, ["web", "web-tls"])).toBe(true);
    expect(hasTlsListener([{ listen: "https", tls: false }], ["https"])).toBe(false);
  });
});

describe("appendSite", () => {
  it("sites 是文件最后一段时接在末尾,前面的注释一个字不动", () => {
    const config = "# 入口\nsites:\n  - name: \"local\"\n    locations: []\n";
    const out = appendSite(config, site);
    expect(out.startsWith("# 入口\nsites:\n  - name: \"local\"\n    locations: []\n")).toBe(true);
    expect(out).toContain('  - name: "shop"');
    expect(out.endsWith('        upstream: "app-a"\n')).toBe(true);
  });

  it("sites 后面还有别的顶层键时插在它前面,而不是写到文件尾巴上", () => {
    const config = ["sites:", '  - name: "local"', "", "cache:", "  max_bytes: 256m", ""].join("\n");
    const out = appendSite(config, site);
    const lines = out.split("\n");
    expect(lines.indexOf('  - name: "shop"')).toBeLessThan(lines.indexOf("cache:"));
    // 段落之间还是只隔一个空行
    expect(out).not.toContain("\n\n\n");
    expect(out).toContain("cache:\n  max_bytes: 256m");
  });

  it("文件里还没有 sites 段时整段追加", () => {
    const out = appendSite("server:\n  threads: 4\n", site);
    expect(out).toContain("\nsites:\n" + siteBlock(site));
  });

  it("空文件也能得到一个能过 check 的形状", () => {
    expect(appendSite("", site)).toBe("sites:\n" + siteBlock(site));
  });
});
