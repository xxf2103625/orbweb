import { describe, expect, it } from "vitest";
import {
  clipCheck,
  effectTone,
  flatten,
  inlineSegments,
  kilo,
  plain,
  searchFields,
  sectionAnchorId,
} from "./configDocs";
import type { ConfigFieldGroup } from "./api/types";

function field(over: Partial<ConfigFieldGroup["rows"][number]> & { path: string }) {
  const key = over.path.split(".").pop() ?? over.path;
  return {
    key,
    kind: "时长",
    default: "",
    check: "无",
    effect: "热加载",
    anchor: `s1-r0`,
    ...over,
  };
}

const GROUPS: ConfigFieldGroup[] = [
  {
    id: "s2",
    title: "`server:`",
    label: "server:",
    rows: [
      field({ path: "server.threads", kind: "整数", default: "`4`", check: "无上下限校验", effect: "启动", anchor: "s2-r0" }),
      field({ path: "server.grace_period", default: "30s", anchor: "s2-r1" }),
    ],
  },
  {
    id: "s17",
    title: "`locations[].cache`",
    label: "locations[].cache",
    rows: [
      field({ path: "sites[].locations[].cache.max_ttl", default: "86400s(一天)", anchor: "s17-r0" }),
      field({ path: "sites[].locations[].cache.default_ttl", default: "未配 = 不存", check: "大于 max_ttl → error", anchor: "s17-r1" }),
    ],
  },
];

describe("行内标记", () => {
  it("反引号与粗体各自成片,其余是正文", () => {
    expect(inlineSegments("用 `threads` 起,**必须**重启")).toEqual([
      { t: "text", v: "用 " },
      { t: "code", v: "threads" },
      { t: "text", v: " 起," },
      { t: "strong", v: "必须" },
      { t: "text", v: "重启" },
    ]);
  });

  it("没有标记就是一整段", () => {
    expect(inlineSegments("整句没有标记")).toEqual([{ t: "text", v: "整句没有标记" }]);
  });

  it("点不开的路径不当链接", () => {
    expect(inlineSegments("见 [docs/05-operations.md](05-operations.md)")).toEqual([
      { t: "text", v: "见 " },
      { t: "code", v: "docs/05-operations.md (05-operations.md)" },
    ]);
    expect(inlineSegments("[orbweb](https://example.com)")).toEqual([
      { t: "link", v: "orbweb", href: "https://example.com" },
    ]);
  });
});

describe("目录与搜索", () => {
  it("摊平带上所属分组,锚点原样带过去", () => {
    const flat = flatten(GROUPS);
    expect(flat).toHaveLength(4);
    expect(flat[2].anchor).toBe("s17-r0");
    expect(flat[2].groupLabel).toBe("locations[].cache");
    expect(sectionAnchorId("s17")).toBe("sec-s17");
  });

  it("空查询返回全部", () => {
    expect(searchFields(flatten(GROUPS), "  ")).toHaveLength(4);
  });

  it("空格分词要全部命中", () => {
    expect(searchFields(flatten(GROUPS), "cache ttl").map((r) => r.path)).toEqual([
      "sites[].locations[].cache.default_ttl",
      "sites[].locations[].cache.max_ttl",
    ]);
  });

  it("整条路径命中的排前面,大小写不敏感", () => {
    expect(searchFields(flatten(GROUPS), "SERVER.THREADS").map((r) => r.path)).toEqual([
      "server.threads",
    ]);
    expect(searchFields(flatten(GROUPS), "不存在的键")).toEqual([]);
  });

  it("生效方式与取值里的字也搜得到", () => {
    expect(searchFields(flatten(GROUPS), "启动").map((r) => r.path)).toEqual(["server.threads"]);
    expect(searchFields(flatten(GROUPS), "max_ttl → error").map((r) => r.path)).toEqual([
      "sites[].locations[].cache.default_ttl",
    ]);
  });
});

describe("展示口径", () => {
  it("去掉反引号,字节数换成 KB", () => {
    expect(plain("`server.grace_period`")).toBe("server.grace_period");
    expect(kilo(77651)).toBe("76 KB");
  });

  it("取值那一列只给第一句,其余收起来", () => {
    expect(clipCheck("1..=1000,越界(含 0)→ error")).toEqual({
      shown: "1..=1000,越界(含 0)→ error",
      rest: "",
    });
    expect(clipCheck("无上下限校验。等有界在途请求的上限:在途计数归零就提前结束")).toEqual({
      shown: "无上下限校验。",
      rest: "等有界在途请求的上限:在途计数归零就提前结束",
    });
    const long = "无。" + "字".repeat(300);
    const clipped = clipCheck(long);
    expect(clipped.shown.length).toBeLessThanOrEqual(121);
    expect(clipped.rest.length).toBeGreaterThan(0);
  });

  it("生效方式按要不要换进程分档", () => {
    expect(effectTone("热加载")).toBe("success");
    expect(effectTone("正常重启")).toBe("warning");
    expect(effectTone("启动")).toBe("error");
  });
});
