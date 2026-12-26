import { describe, expect, it } from "vitest";
import { appendEntry } from "./appendEntry";
import { copyBlock, copyInto, reindent, sitesItemIndent } from "./copySite";

/** `GET /sites/{name}` 给的就是这种形状:文件里的那几行,条目缩进 2 */
const shop = [
  '  - name: "demo-shop"',
  "    server_names: [shop.test]",
  "    listen: [web]",
  "    locations:",
  "      - path: /",
  '        upstream: echo',
].join("\n");

describe("copyBlock", () => {
  it("只换 name,其余每一行原样留着(块末尾带一个换行,那是给 appendEntry 的形状)", () => {
    expect(copyBlock(shop, { name: "demo-shop-2" })).toBe(
      `${shop.replace('name: "demo-shop"', 'name: "demo-shop-2"')}\n`,
    );
  });

  it("值原来不带引号就照旧不带,带了就照旧带", () => {
    const bare = ["  - name: one", "    listen: [web]"].join("\n");
    expect(copyBlock(bare, { name: "two" })).toBe(['  - name: two', "    listen: [web]", ""].join("\n"));
    // 名字里有空格或冒号就得加引号,否则写出来的不是同一个标量
    expect(copyBlock(bare, { name: "the shop" })).toBe(['  - name: "the shop"', "    listen: [web]", ""].join("\n"));
  });

  it("行尾注释是条目自己的,换值的时候留着", () => {
    const withComment = ['  - name: "one"  # 别删,这是给运维看的', "    listen: [web]"].join("\n");
    expect(copyBlock(withComment, { name: "two" })).toBe(
      ['  - name: "two"  # 别删,这是给运维看的', "    listen: [web]", ""].join("\n"),
    );
  });

  it("改了 Host 就换 server_names 的值", () => {
    expect(copyBlock(shop, { name: "b", serverNames: ["b.test", "www.b.test"] })).toContain(
      '    server_names: ["b.test", "www.b.test"]',
    );
  });

  it("Host 写成块式的,整段换成一行 flow(那是本项目新建时写的形状)", () => {
    const blockHosts = [
      "  - name: one",
      "    server_names:",
      "      - shop.test",
      "      # 原来手写的一行",
      "      - www.shop.test",
      "    listen: [web]",
    ].join("\n");
    expect(copyBlock(blockHosts, { name: "two", serverNames: ["b.test"] })).toBe(
      ['  - name: two', '    server_names: ["b.test"]', "    listen: [web]", ""].join("\n"),
    );
  });

  it("原条目没写 Host 就在 name 后面补一行,缩进跟着 name", () => {
    const out = copyBlock(['  - name: "one"', "    listen: [web]"].join("\n"), {
      name: "two",
      serverNames: ["b.test"],
    });
    expect(out).toBe(['  - name: "two"', '    server_names: ["b.test"]', "    listen: [web]", ""].join("\n"));
  });

  it("Host 留空就是沿用原条目写的,不是把那一行删掉", () => {
    expect(copyBlock(shop, { name: "b", serverNames: [] })).toContain("    server_names: [shop.test]");
  });

  it("dash 单独一行的写法(键在下面)也认", () => {
    const dashed = ["  -", "    name: one", "    server_names: [one.test]", "    listen: [web]"].join("\n");
    expect(copyBlock(dashed, { name: "two", serverNames: ["two.test"] })).toBe(
      ["  -", "    name: two", '    server_names: ["two.test"]', "    listen: [web]", ""].join("\n"),
    );
  });

  it("单行流式条目里换 name 与 Host,别的键不动", () => {
    const flow = '  - { name: "one", server_names: [one.test], listen: [web] }';
    expect(copyBlock(flow, { name: "two", serverNames: ["two.test"] })).toBe(
      '  - { name: "two", server_names: ["two.test"], listen: [web] }\n',
    );
  });

  it("单行流式条目里没有 server_names 就追加一个", () => {
    const flow = "  - { name: one, listen: [web] }";
    expect(copyBlock(flow, { name: "two", serverNames: ["two.test"] })).toBe(
      '  - { name: two, listen: [web], server_names: ["two.test"] }\n',
    );
  });

  it("副本不能冒充原条目:第一行的 &anchor 要去掉", () => {
    const anchored = ["  - &shop", '    name: "demo-shop"', "    listen: [web]"].join("\n");
    expect(copyBlock(anchored, { name: "copy" })).toBe(
      ["  -", '    name: "copy"', "    listen: [web]", ""].join("\n"),
    );
    // dash 后面跟着一行的写法也一样,而且不能留下行尾空格
    expect(copyBlock('  - &shop name: "demo-shop"\n    listen: [web]', { name: "copy" })).toBe(
      ['  - name: "copy"', "    listen: [web]", ""].join("\n"),
    );
  });

  it("这几行里没有 name 就抛错,不静默改一半", () => {
    expect(() => copyBlock("    listen: [web]", { name: "x" })).toThrow(/没有 `name:`/);
  });
});

describe("sitesItemIndent", () => {
  it("按 sites 下第一个条目的 dash 那一列", () => {
    expect(sitesItemIndent('server:\n  daemon: false\n\nsites:\n  - name: one\n    listen: [web]\n')).toBe(2);
    expect(sitesItemIndent("sites:\n- name: one\n  listen: [web]\n")).toBe(0);
  });

  it("段是空的或没有这个段就按 2 空格(本项目的写法)", () => {
    expect(sitesItemIndent("sites:\n\nupstreams: {}\n")).toBe(2);
    expect(sitesItemIndent("server:\n  daemon: false\n")).toBe(2);
  });
});

describe("reindent", () => {
  it("往左往右都整块平移,空行不跟着加空格", () => {
    const block = ['  - name: "one"', "    listen: [web]", "", "    locations: []", ""].join("\n");
    expect(reindent(block, 0)).toBe(['- name: "one"', "  listen: [web]", "", "  locations: []", ""].join("\n"));
    expect(reindent(reindent(block, 0), 4)).toBe(
      ['    - name: "one"', "      listen: [web]", "", "      locations: []", ""].join("\n"),
    );
  });

  it("比目标缩进更浅的行不会被切掉", () => {
    expect(reindent('- name: "one"\n  listen: [web]\n', 2)).toBe(['  - name: "one"', "    listen: [web]", ""].join("\n"));
  });
});

describe("copyInto", () => {
  it("给的是整份文件:原来的站点还在,副本接在 `sites:` 段尾", () => {
    const fragmentBlock = ["- name: frag", "  server_names: [frag.test]", "  listen: [web]", ""].join("\n");
    const entry = 'server:\n  daemon: false\n\nsites:\n  - name: "one"\n    listen: [web]\n';
    const out = copyInto(entry, fragmentBlock, { name: "frag-2" });
    expect(out).toContain('  - name: "one"\n    listen: [web]');
    expect(out).toContain(['  - name: frag-2', "    server_names: [frag.test]", "    listen: [web]"].join("\n"));
    // 分片里的条目(缩进 0)跟着入口文件的缩进走,而且与 appendEntry 放在同一段里
    expect(out).toBe(
      appendEntry(entry, "sites", ['  - name: frag-2', "    server_names: [frag.test]", "    listen: [web]", ""].join("\n")),
    );
  });

  it("文件里还没有 `sites:` 段(站点全在分片里)也能加", () => {
    const out = copyInto("server:\n  daemon: false\n", ['  - name: "one"', "    listen: [web]", ""].join("\n"), {
      name: "two",
    });
    // 引号风格跟着原条目(原文是 `"one"`,副本就是 `"two"`)
    expect(out).toBe('server:\n  daemon: false\n\nsites:\n  - name: "two"\n    listen: [web]\n');
  });
});
