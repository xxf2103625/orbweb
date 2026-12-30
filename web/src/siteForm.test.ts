import { describe, expect, it } from "vitest";
import { applySiteForm, readSiteForm, siteFormUnchanged, type SiteFormValues } from "./siteForm";

const yaml = (lines: string[]): string => lines.join("\n");

/** 预览文件里那三条的真实形状:flow 写法、中文监听口名、多条 location、`cache:` 里夹注释 */
const staticSite = yaml([
  "  # 名字挑 demo.local 是有讲究的:自签证的 SAN 就是它",
  "  - name: preview-static",
  "    server_names: [demo.local]",
  "    listen: [18080端口, 18443端口]",
  "    locations:",
  "      - path: /",
  "        root: ../conf/conf.d/htdocs",
  "        index: [index.html]",
  "        autoindex: true",
  "        gzip: true",
  "",
]);

const appSite = yaml([
  "  - name: preview-app",
  "    server_names: [app.demo.local]",
  "    listen: [18080端口, 18443端口]",
  "    locations:",
  "      - path: /down",
  "        upstream: down",
  "      - path: /",
  "        upstream: echo",
  "        cache:",
  "          # echo 后端不写 Cache-Control,所以要给一个假定的新鲜期",
  "          default_ttl: 30s",
  "        response_headers:",
  "          X-Served-By: orbweb",
  "",
]);

const values = (over: Partial<SiteFormValues>): SiteFormValues => ({
  serverNames: ["demo.local"],
  listen: ["18080端口", "18443端口"],
  location: 0,
  path: "/",
  serves: "root",
  root: "../conf/conf.d/htdocs",
  ...over,
});

describe("readSiteForm", () => {
  it("flow 写法的 Host 与中文监听口名都读出来", () => {
    const shape = readSiteForm(staticSite);
    expect(shape.serverNames).toEqual(["demo.local"]);
    expect(shape.listen).toEqual(["18080端口", "18443端口"]);
    expect(shape.flowStyle).toBe(false);
  });

  it("location 读成一条:前缀 `/`、回静态目录,`index`/`autoindex` 这些键表单不管", () => {
    expect(readSiteForm(staticSite).locations).toEqual([{ index: 0, path: "/", serves: "root", upstream: undefined, root: "../conf/conf.d/htdocs" }]);
  });

  it("两条 location 各自成一条,序号就是文件里的顺序", () => {
    const shape = readSiteForm(appSite);
    expect(shape.locations.map((item) => [item.index, item.path, item.serves, item.upstream])).toEqual([
      [0, "/down", "upstream", "down"],
      [1, "/", "upstream", "echo"],
    ]);
  });

  it("嵌套写法的 `server_names:`(一行一个 `- x`)与带引号的值都读得出来", () => {
    const block = yaml([
      "  - name: quoted",
      `    server_names:`,
      `      - "shop.demo.local"`,
      "      - www.demo.local",
      "    listen:",
      "      - 18080端口",
      "    locations:",
      "      - path: /",
      '        upstream: "echo"',
      "",
    ]);
    const shape = readSiteForm(block);
    expect(shape.serverNames).toEqual(["shop.demo.local", "www.demo.local"]);
    expect(shape.listen).toEqual(["18080端口"]);
    expect(shape.locations[0].upstream).toBe("echo");
  });

  it("`return:` 的那条读成「先回 404」", () => {
    const block = yaml([
      "  - name: fallback",
      "    server_names: [x.demo.local]",
      "    listen: [18080端口]",
      "    locations:",
      "      - path: /",
      "        return:",
      "          status: 404",
      '          body: "no route\\n"',
      "",
    ]);
    expect(readSiteForm(block).locations[0].serves).toBe("none");
  });

  it("单行 flow 写法标出来:没有行可以改,表单用不了", () => {
    expect(readSiteForm("  - {name: tiny, listen: [18080端口]}\n").flowStyle).toBe(true);
  });

  it("没有 `locations:` 的条目读成空列表,注释与空行不占序号", () => {
    const block = yaml([
      "  - name: bare",
      "    server_names: [b.demo.local]",
      "    listen: [18080端口]",
      "",
    ]);
    expect(readSiteForm(block).locations).toEqual([]);
    const commented = yaml([
      "  - name: two",
      "    listen: [18080端口]",
      "    locations:",
      "      # 先 API 后整站",
      "      - path: /api",
      "        upstream: echo",
      "",
      "      - path: /",
      "        upstream: echo",
      "",
    ]);
    expect(readSiteForm(commented).locations.map((item) => item.path)).toEqual(["/api", "/"]);
  });
});

describe("applySiteForm", () => {
  it("什么都没改时文本逐字相同", () => {
    expect(siteFormUnchanged(staticSite, values({}))).toBe(true);
    // 逐字:连结尾那个空行一起比(写回时那一行是文件末尾的换行,不能被吃掉)
    expect(applySiteForm(staticSite, values({}))).toBe(staticSite);
    expect(siteFormUnchanged(appSite, values({ serverNames: ["app.demo.local"], location: 1, serves: "upstream", upstream: "echo", root: undefined }))).toBe(true);
  });

  it("只改 Host:只有那一行变,条目开头的注释与后面的键一个字不动", () => {
    const next = applySiteForm(staticSite, values({ serverNames: ["demo.local", "www.demo.local"] }));
    expect(next.split("\n").filter((line, i) => line !== staticSite.split("\n")[i])).toEqual([`    server_names: ["demo.local", "www.demo.local"]`]);
  });

  it("只改前缀:那一行换成规范过的写法,`root:` 与 `index:` 不动", () => {
    const next = applySiteForm(staticSite, values({ path: "docs/" }));
    expect(next).toContain("      - path: /docs");
    expect(next).toContain("        root: ../conf/conf.d/htdocs");
    expect(next).toContain("        index: [index.html]");
  });

  it("前缀没变时那一行原样留着(连原来的引号写法)", () => {
    const quoted = yaml(["  - name: q", "    server_names: [demo.local]", "    listen: [18080端口]", "    locations:", `      - path: "/"`, "        upstream: echo", ""]);
    expect(applySiteForm(quoted, values({ listen: ["18080端口"], serves: "upstream", upstream: "echo" }))).toBe(quoted);
  });

  it("监听口中文名写出去不加引号(与新建站点同一写法)", () => {
    const next = applySiteForm(staticSite, values({ listen: ["18080端口"] }));
    expect(next).toContain("    listen: [18080端口]");
  });

  it("回后端改成回静态目录:`upstream:` 那行换成 `root:`,`cache:` 与 `response_headers:` 留着", () => {
    const next = applySiteForm(appSite, values({ serverNames: ["app.demo.local"], location: 1, serves: "root", root: "/srv/app", upstream: undefined }));
    expect(next).toContain("        root: \"/srv/app\"");
    expect(next).not.toContain("        upstream: echo");
    expect(next).toContain("        cache:");
    expect(next).toContain("          # echo 后端不写 Cache-Control,所以要给一个假定的新鲜期");
    expect(next).toContain("          X-Served-By: orbweb");
    // 第一条 location 一个字不动
    expect(next).toContain("        upstream: down");
  });

  it("回静态目录改成先回 404:写整块 `return:`,原 `root:` 行消失", () => {
    const next = applySiteForm(staticSite, values({ serves: "none", root: undefined }));
    expect(next).toContain("        return:");
    expect(next).toContain("          status: 404");
    expect(next).not.toContain("        root: ../conf/conf.d/htdocs");
    expect(next).toContain("        index: [index.html]");
  });

  it("先回 404 改成回后端:`return:` 那三行整块换成一行 `upstream:`", () => {
    const block = yaml([
      "  - name: fallback",
      "    server_names: [x.demo.local]",
      "    listen: [18080端口]",
      "    locations:",
      "      - path: /",
      "        return:",
      "          status: 404",
      '          body: "no route\\n"',
      "        gzip: true",
      "",
    ]);
    const next = applySiteForm(block, values({ serverNames: ["x.demo.local"], listen: ["18080端口"], serves: "upstream", upstream: "echo" }));
    expect(next).toContain("        upstream: \"echo\"");
    expect(next).not.toContain("return:");
    expect(next).not.toContain("status: 404");
    expect(next).toContain("        gzip: true");
  });

  it("多 location 时只动被选中的那条", () => {
    const next = applySiteForm(appSite, values({ serverNames: ["app.demo.local"], location: 0, path: "/down", serves: "upstream", upstream: "echo", root: undefined }));
    expect(next).toContain("      - path: /down\n        upstream: \"echo\"");
    // 第二条还是原样
    expect(next).toContain("        upstream: echo");
  });

  it("没有 `server_names:` 的兜底站点:那一行插在 `name:` 之后", () => {
    const block = yaml(["  - name: catchall", "    default_site: true", "    listen: [18080端口]", "    locations:", "      - path: /", "        upstream: echo", ""]);
    const next = applySiteForm(block, values({ serverNames: ["a.demo.local"], listen: ["18080端口"], serves: "upstream", upstream: "echo" }));
    expect(next.split("\n").slice(0, 3)).toEqual(["  - name: catchall", `    server_names: ["a.demo.local"]`, "    default_site: true"]);
  });

  it("改 Host 时把嵌套写法收成一行,值相同就不动", () => {
    const block = yaml(["  - name: nested", "    server_names:", "      - a.demo.local", "      - b.demo.local", "    listen: [18080端口]", "    locations:", "      - path: /", "        upstream: echo", ""]);
    expect(siteFormUnchanged(block, values({ serverNames: ["a.demo.local", "b.demo.local"], listen: ["18080端口"], serves: "upstream", upstream: "echo" }))).toBe(true);
    const next = applySiteForm(block, values({ serverNames: ["a.demo.local"], listen: ["18080端口"], serves: "upstream", upstream: "echo" }));
    expect(next).toContain(`    server_names: ["a.demo.local"]`);
    expect(next).not.toContain("      - b.demo.local");
  });
});

const aiSite = yaml([
  "  - name: ai",
  "    server_names: [ai.demo.local]",
  "    listen: [18080端口]",
  "    locations:",
  "      - path: /openai",
  "        ai_proxy:",
  "          base_url: https://gw.example.com/v1",
  "          upstream_api_key_env: AI_UP_KEY",
  "          client_api_key_env: AI_CLIENT_KEY",
  "        read_timeout: 5m",
  "",
]);

const aiValues = (over: Partial<SiteFormValues>): SiteFormValues =>
  values({
    serverNames: ["ai.demo.local"],
    listen: ["18080端口"],
    path: "openai",
    serves: "ai",
    upstream: undefined,
    root: undefined,
    ai: { baseUrl: "https://gw.example.com/v1", upstreamKeyEnv: "AI_UP_KEY", clientKeyEnv: "AI_CLIENT_KEY" },
    ...over,
  });

describe("ai_proxy 那条 location", () => {
  it("读成 AI 网关,三个键都读出来", () => {
    const item = readSiteForm(aiSite).locations[0];
    expect(item.serves).toBe("ai");
    expect(item.ai).toEqual({ baseUrl: "https://gw.example.com/v1", upstreamKeyEnv: "AI_UP_KEY", clientKeyEnv: "AI_CLIENT_KEY" });
  });

  it("只有 base_url 的透传写法:两个环境变量名是 undefined,不是空串", () => {
    const block = yaml(["  - name: relay", "    server_names: [r.demo.local]", "    listen: [18080端口]", "    locations:", "      - path: /v1/", "        ai_proxy:", "          base_url: https://gw.example.com/v1", ""]);
    expect(readSiteForm(block).locations[0].ai).toEqual({ baseUrl: "https://gw.example.com/v1", upstreamKeyEnv: undefined, clientKeyEnv: undefined });
  });

  it("原样保存一个字都不动:`ai_proxy:` 那几行与块外的 `read_timeout` 都留在原地", () => {
    expect(siteFormUnchanged(aiSite, aiValues({}))).toBe(true);
  });

  it("表单字段的顺序与文件里的键序不一致时也不算改过(文件里不带引号,渲染带引号,值相同就不动行)", () => {
    const reordered = aiValues({ ai: { clientKeyEnv: "AI_CLIENT_KEY", baseUrl: "https://gw.example.com/v1", upstreamKeyEnv: "AI_UP_KEY" } as never });
    expect(siteFormUnchanged(aiSite, reordered)).toBe(true);
    expect(applySiteForm(aiSite, reordered)).toBe(aiSite);
  });

  it("换 base_url 只重写那几行,块外的键一个不掉", () => {
    const next = applySiteForm(aiSite, aiValues({ ai: { baseUrl: "https://other.example.com/v1", upstreamKeyEnv: "AI_UP_KEY", clientKeyEnv: "AI_CLIENT_KEY" } }));
    expect(next).toContain('          base_url: "https://other.example.com/v1"');
    expect(next).toContain('          client_api_key_env: "AI_CLIENT_KEY"');
    expect(next).toContain("        read_timeout: 5m");
    expect(next.match(/base_url:/g)?.length).toBe(1);
  });

  it("换成后端时整块 `ai_proxy:` 都要掉:后端与网关并排是配置错误,不能让表单写出这种组合", () => {
    const next = applySiteForm(aiSite, aiValues({ serves: "upstream", upstream: "echo", ai: undefined }));
    expect(next).toContain('        upstream: "echo"');
    expect(next).not.toContain("ai_proxy");
    expect(next).not.toContain("base_url");
    expect(next).not.toContain("client_api_key_env");
    expect(next).toContain("        read_timeout: 5m");
  });

  it("把只回 404 的那条换成 AI 网关:写出整块,`return:` 那三行一起掉", () => {
    const block = yaml(["  - name: gw", "    server_names: [gw.demo.local]", "    listen: [18080端口]", "    locations:", "      - path: /v1/", "        return:", "          status: 404", '          body: "no route for this path\\n"', ""]);
    const next = applySiteForm(block, aiValues({ serverNames: ["gw.demo.local"], path: "v1", ai: { baseUrl: "https://gw.example.com/v1", clientKeyEnv: "AI_CLIENT_KEY" } }));
    expect(next).toContain('        ai_proxy:\n          base_url: "https://gw.example.com/v1"\n          client_api_key_env: "AI_CLIENT_KEY"');
    expect(next).not.toContain("status: 404");
  });
});
