import { describe, expect, it } from "vitest";
import { diffLines } from "./diff";

const text = (lines: string[]): string => `${lines.join("\n")}\n`;

describe("diffLines", () => {
  it("文本没变就不给一堆 same 行", () => {
    const before = text(["sites:", "  - name: a", "    enabled: true"]);
    const view = diffLines(before, before);
    expect(view.unchanged).toBe(true);
    expect(view.rows).toEqual([]);
    expect(view.added).toBe(0);
    expect(view.removed).toBe(0);
  });

  it("末尾少一个换行不算改动", () => {
    expect(diffLines("a\nb", "a\nb\n").unchanged).toBe(true);
  });

  it("改一行只列出改动上下三行,其余收成一行 gap", () => {
    const before = Array.from({ length: 20 }, (_, i) => `line${i}`);
    const after = [...before];
    after[10] = "changed";
    const view = diffLines(text(before), text(after));
    expect(view.unchanged).toBe(false);
    expect(view.added).toBe(1);
    expect(view.removed).toBe(1);
    const changes = view.rows.filter((r) => r.kind === "add" || r.kind === "del");
    expect(changes).toHaveLength(2);
    // line7..line13 加两行 gap:改动上下各 3 行留着,中间那 13 行折叠掉
    const shown = view.rows.filter((r) => r.kind === "same").map((r) => r.text);
    expect(shown).toEqual(["line7", "line8", "line9", "line11", "line12", "line13"]);
    const gaps = view.rows.filter((r) => r.kind === "gap");
    expect(gaps).toHaveLength(2);
    expect(gaps[0].text).toContain("7");
  });

  it("行号指向各自那一侧的原文", () => {
    const view = diffLines(text(["a", "b", "c"]), text(["a", "x", "c"]));
    const del = view.rows.find((r) => r.kind === "del");
    const add = view.rows.find((r) => r.kind === "add");
    expect(del).toMatchObject({ text: "b", left: 1, right: null });
    expect(add).toMatchObject({ text: "x", left: null, right: 1 });
  });

  it("整段重写时新增与删除都数得出来", () => {
    const view = diffLines(text(["a", "b"]), text(["x", "y", "z"]));
    expect(view.removed).toBe(2);
    expect(view.added).toBe(3);
    expect(view.unchanged).toBe(false);
  });

  it("空文件到全文、全文到空文件都不炸", () => {
    expect(diffLines("", text(["a", "b"]))).toMatchObject({ added: 2, removed: 0 });
    expect(diffLines(text(["a", "b"]), "")).toMatchObject({ added: 0, removed: 2 });
  });

  it("大到不划算时不再逐行配对:整段当作删光再加", () => {
    const size = 2_100;
    const view = diffLines(
      text(Array.from({ length: size }, (_, i) => `b${i}`)),
      text(Array.from({ length: size }, (_, i) => `a${i}`)),
    );
    const kinds = view.rows.filter((r) => r.kind !== "gap").map((r) => r.kind);
    expect(kinds).toHaveLength(size * 2);
    expect(kinds.slice(0, size).every((kind) => kind === "del")).toBe(true);
    expect(kinds.slice(size).every((kind) => kind === "add")).toBe(true);
  });

  it("两处改动各自带上下文,中间那段没动的收成 gap", () => {
    const before = Array.from({ length: 30 }, (_, i) => `line${i}`);
    const after = [...before];
    after[2] = "changed2";
    after[25] = "changed25";
    const view = diffLines(text(before), text(after));
    expect(view.rows.filter((r) => r.kind === "add" || r.kind === "del")).toHaveLength(4);
    expect(view.rows.filter((r) => r.kind === "same").map((r) => r.text)).toEqual([
      "line0",
      "line1",
      "line3",
      "line4",
      "line5",
      "line22",
      "line23",
      "line24",
      "line26",
      "line27",
      "line28",
    ]);
    expect(view.rows.filter((r) => r.kind === "gap").length).toBeGreaterThan(0);
  });
});
