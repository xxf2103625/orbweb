import { describe, expect, it } from "vitest";
import { appendSite, siteBlock } from "./newSite";

const site = { name: "shop", serverNames: ["shop.test"], listen: ["web"], upstream: "app-a" };

describe("siteBlock", () => {
  it("有 upstream 就直接转发", () => {
    expect(siteBlock(site)).toBe(
      ['  - name: "shop"', '    server_names: ["shop.test"]', "    listen: [web]", "    locations:", "      - path: /", '        upstream: "app-a"', ""].join("\n"),
    );
  });

  it("没有 upstream 就先回 404,不留一个指不到东西的 location", () => {
    const block = siteBlock({ ...site, upstream: undefined });
    expect(block).toContain("        return:");
    expect(block).not.toContain("upstream");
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
