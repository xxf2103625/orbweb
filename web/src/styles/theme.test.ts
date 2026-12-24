import { describe, expect, it } from "vitest";
import { adminlteTheme, lte } from "./theme";

/** WCAG 相对亮度与对比度（色板是死值，用不着引库） */
const lum = (hex: string) => {
  const c = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255)
    .map((v) => (v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
  return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
};
const ratio = (a: string, b: string) => {
  const [x, y] = [lum(a), lum(b)].toSorted((m, n) => n - m);
  return (x + 0.05) / (y + 0.05);
};

/** 半透明前景压在某底色上的合成色（暗色正文是 rgba(248,249,250,.85)） */
const over = (fg: string, bg: string, alpha: number) => {
  const f = [1, 3, 5].map((i) => parseInt(fg.slice(i, i + 2), 16));
  const b = [1, 3, 5].map((i) => parseInt(bg.slice(i, i + 2), 16));
  return "#" + f.map((v, i) => Math.round(v * alpha + b[i] * (1 - alpha)).toString(16).padStart(2, "0")).join("");
};

/** OKLab 的明度与彩度：明度层级、彩度递增都得用感知均匀的量，HSL 那两个都会骗人 */
const oklab = (hex: string) => {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255)
    .map((v) => (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
  const l = 0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b;
  const m = 0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b;
  const s = 0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b;
  const [l_, m_, s_] = [l, m, s].map((v) => Math.cbrt(v));
  return {
    L: 0.2104542553 * l_ + 0.793617785 * m_ - 0.0040720468 * s_,
    a: 0.6048979148 * l_ - 1.1918719798 * m_ + 0.5813914589 * s_,
    b: 0.0640553679 * l_ + 0.8451477336 * m_ - 0.8918743837 * s_,
  };
};
const okL = (hex: string) => oklab(hex).L;
const okC = (hex: string) => Math.hypot(oklab(hex).a, oklab(hex).b);

/**
 * sRGB 色相角（HSL 的 h）：Alert 的浅色档是"往白里兑"得到的，兑白只改这个角不变的量，
 * 而 OKLCH 角在红色一族上本身就偏橙（种子红是 80°），拿它当"同族"判据会把砖茶色放过。
 */
const hue = (hex: string) => {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255);
  const max = Math.max(r, g, b);
  const min = Math.min(r, g, b);
  const d = max - min;
  if (!d) return -1;
  const h = max === r ? ((g - b) / d) % 6 : max === g ? (b - r) / d + 2 : (r - g) / d + 4;
  return (((h * 60) % 360) + 360) % 360;
};
const hueDist = (a: string, b: string) => {
  const [x, y] = [hue(a), hue(b)];
  if (x < 0 || y < 0) return 0;
  const d = Math.abs(x - y);
  return Math.min(d, 360 - d);
};

/** 会当实心面用（按钮、选中项、Tag、进度条）的那批，必须配白字读得下来 */
const solidSurfaces: [string, string][] = [
  ["sky", lte.sky],
  ["indigo", lte.indigo],
  ["violet", lte.violet],
  ["fuchsia", lte.fuchsia],
  ["pink", lte.pink],
  ["orange", lte.orange],
  ["amber", lte.amber],
  ["olive", lte.olive],
  ["teal", lte.teal],
  ["success", lte.success],
  ["danger", lte.danger],
  ["navy", lte.navy],
  ["steel", lte.steel],
  ["graphite", lte.graphite],
  ["midnight", lte.midnight],
];

/** Alert 用到的四档语义：种子色 + 暗色下图标该换的提亮档 */
const semantics: [string, string, string][] = [
  ["warning", lte.amber, lte.amberText],
  ["info", lte.teal, lte.tealText],
  ["success", lte.success, lte.successText],
  ["error", lte.danger, lte.dangerText],
];
const cap = (s: string) => s[0].toUpperCase() + s.slice(1);
const alertTokens = (mode: "light" | "dark") => adminlteTheme(mode).components!.Alert!;
const tintOf = (mode: "light" | "dark", name: string, role: "Bg" | "Border") =>
  alertTokens(mode)[`color${cap(name)}${role}` as "colorInfoBg"] as string;

describe("AdminLTE 色板", () => {
  it.each(solidSurfaces)("%s 配白字过 WCAG AA 4.5:1", (_name, hex) => {
    expect(ratio(hex, "#ffffff")).toBeGreaterThanOrEqual(4.5);
  });

  it("Bootstrap 的 warning/info 配白字不过关，所以 colorWarning/colorInfo 换成 amber/teal", () => {
    expect(ratio(lte.warning, "#ffffff")).toBeLessThan(2.1); // #ffc107 是给深色字的背景
    expect(ratio(lte.info, "#ffffff")).toBeLessThan(2.1);
    expect(adminlteTheme("light").token?.colorWarning).toBe(lte.amber);
    expect(adminlteTheme("light").token?.colorInfo).toBe(lte.teal);
  });

  it("暗色的文字档压在暗色容器上仍过 4.5:1", () => {
    const onContainer: [string, string][] = [
      ["skyText", lte.skyText],
      ["tealText", lte.tealText],
      ["amberText", lte.amberText],
      ["successText", lte.successText],
      ["dangerText", lte.dangerText],
    ];
    for (const [name, hex] of onContainer) {
      expect(ratio(hex, "#212529"), `${name} 在 #212529 上只有 ${ratio(hex, "#212529")}`).toBeGreaterThanOrEqual(4.5);
    }
  });

  it("亮色的链接与语义文字压在白底上过 4.5:1", () => {
    const light = adminlteTheme("light").token!;
    for (const [name, key] of [
      ["colorLink", "colorLink"],
      ["colorPrimary", "colorPrimary"],
      ["colorSuccess", "colorSuccess"],
      ["colorWarning", "colorWarning"],
      ["colorError", "colorError"],
      ["colorInfo", "colorInfo"],
    ] as const) {
      const hex = light[key] as string;
      expect(ratio(hex, "#ffffff"), `${name}(${hex}) 在白底上只有 ${ratio(hex, "#ffffff")}`).toBeGreaterThanOrEqual(4.5);
    }
  });

  it("圆角是 Bootstrap 的 .375/.5/.25/.125rem 刻度，两个模式一致", () => {
    for (const mode of ["light", "dark"] as const) {
      const t = adminlteTheme(mode).token!;
      expect([t.borderRadius, t.borderRadiusLG, t.borderRadiusSM, t.borderRadiusXS]).toEqual([6, 8, 4, 2]);
    }
  });

  it("语义实心值两个模式同一批，只有文字档随模式变", () => {
    const l = adminlteTheme("light").token!;
    const d = adminlteTheme("dark").token!;
    for (const key of ["colorPrimary", "colorSuccess", "colorWarning", "colorError", "colorInfo"] as const) {
      expect(d[key], `${key} 不该在暗色里换色`).toBe(l[key]);
    }
    expect(d.colorLink).not.toBe(l.colorLink);
    // 暗色的侧栏仍是 navy 一族，只是压暗一档与容器分开
    expect(adminlteTheme("dark").components?.Layout?.siderBg).not.toBe(
      adminlteTheme("light").components?.Layout?.siderBg,
    );
  });
});

const presetNames = ["red", "volcano", "orange", "gold", "yellow", "lime", "green", "cyan", "blue", "geekblue", "purple", "magenta", "pink"];
const tagTokens = (mode: "light" | "dark") => adminlteTheme(mode).components!.Tag as unknown as Record<string, string>;

describe("标签色阶", () => {
  it.each(presetNames)("%s：标签字压在标签底上过 4.8:1，实心档存在可读字色", (name) => {
    for (const mode of ["light", "dark"] as const) {
      const t = tagTokens(mode);
      const [bg, text, solid] = [`${name}1`, `${name}7`, `${name}6`].map((k) => t[k]);
      expect(ratio(text, bg), `${mode} ${name} 的字 ${text} 压在 ${bg} 上只有 ${ratio(text, bg).toFixed(2)}:1`).toBeGreaterThanOrEqual(4.8);
      // 实心档 antd 只配白字（colorTextLightSolid），所以种子该压得住白字；亮种子由 presetTagTokens
      // 同色相压暗。volcano 是唯一没有 AdminLTE 对应色、留 antd 原值的一支，本来就 4.3:1
      if (name !== "volcano") {
        expect(ratio("#ffffff", solid), `${mode} ${name} 的实心底 ${solid} 配白字只有 ${ratio("#ffffff", solid).toFixed(2)}:1`).toBeGreaterThanOrEqual(4.5);
      }
      // 淡出的色相仍跟着种子（同 Alert 那条规则）
      expect(hueDist(bg, solid), `${mode} ${name} 的底 ${bg} 与种子 ${solid} 不同色相`).toBeLessThanOrEqual(12);
    }
  });

  it("状态标签与预设标签同一层级：success 的底就是 green 预设的底", () => {
    for (const mode of ["light", "dark"] as const) {
      const t = tagTokens(mode);
      expect(t.colorSuccessBg).toBe(t.green1);
      expect(t.colorErrorBg).toBe(t.red1);
      expect(t.colorWarningBg).toBe(t.gold1);
      expect(t.colorInfoBg).toBe(t.cyan1);
      expect(t.colorSuccess).toBe(t.green7);
      // 实心状态标签的字：亮色档是深色底配白字（antd 默认就是），暗色档是浅色底配深墨
      // （global.css 里那条 .ant-tag-solid:is(...) 规则）
      const ink = mode === "dark" ? lte.darkBase : "#ffffff";
      for (const key of ["colorError", "colorSuccess", "colorWarning", "colorInfo"] as const) {
        expect(ratio(ink, t[key]), `${mode} 实心状态标签 ${key}=${t[key]} 配 ${ink} 只有 ${ratio(ink, t[key]).toFixed(2)}:1`).toBeGreaterThanOrEqual(4.5);
      }
    }
  });

  it("亮色标签是干净的浅色片，暗色标签压得够暗好让字站住", () => {
    for (const name of presetNames) {
      expect(okL(tagTokens("light")[`${name}1`]), `${name} 亮色底太深`).toBeGreaterThanOrEqual(0.93);
      // 暗色标签的底必须与容器（#273341，实测的 Card 底色）分得开，否则整片标签像没上色
      expect(ratio(tagTokens("dark")[`${name}1`], "#273341"), `${name} 暗色底压不过容器`).toBeGreaterThanOrEqual(1.12);
    }
  });
});

describe("Alert 的底色与描边", () => {
  it.each(semantics)("%s 的底色与种子同色相（往白/黑兑出来的，不是换个色相）", (name, seed) => {
    for (const mode of ["light", "dark"] as const) {
      for (const role of ["Bg", "Border"] as const) {
        const hex = tintOf(mode, name, role);
        expect(hueDist(hex, seed), `${mode} ${name} 的 ${role} ${hex} 与种子 ${seed} 不同色相`).toBeLessThanOrEqual(12);
      }
    }
  });

  it.each(semantics)("%s 的彩度按 底 < 边 < 图标 递增（色块表语义、边框管边界、图标管强调）", (name, seed, bright) => {
    for (const mode of ["light", "dark"] as const) {
      const bg = okC(tintOf(mode, name, "Bg"));
      const border = okC(tintOf(mode, name, "Border"));
      const icon = okC(mode === "dark" ? bright : seed);
      expect(border, `${mode} ${name} 边框彩度 ${border} 该高于底色 ${bg}`).toBeGreaterThan(bg);
      expect(icon, `${mode} ${name} 图标彩度 ${icon} 该高于边框 ${border}`).toBeGreaterThan(border);
    }
  });

  it("亮色 Alert 是白卡上一片浅色调（L 0.955 附近），不是中明度的脏印子", () => {
    for (const [name, seed] of semantics) {
      const bg = tintOf("light", name, "Bg");
      const border = tintOf("light", name, "Border");
      expect(okL(bg), `${name} 亮色底 ${bg} 明度 ${okL(bg).toFixed(2)}，太深就压成脏印子`).toBeGreaterThanOrEqual(0.94);
      expect(okL(bg), `${name} 亮色底 ${bg} 明度 ${okL(bg).toFixed(2)}，太浅等于没有`).toBeLessThanOrEqual(0.97);
      expect(okL(border), `${name} 亮色边 ${border} 该比底色暗一档才读得出边界`).toBeLessThan(okL(bg) - 0.05);
      // 正文走 antd 的 colorText（亮色 #212529）
      expect(ratio("#212529", bg), `${name} 亮色正文只有 ${ratio("#212529", bg)}:1`).toBeGreaterThanOrEqual(7);
      // 图标是实心种子（非文字元素，按 3:1）
      expect(ratio(seed, bg), `${name} 亮色图标 ${seed} 在 ${bg} 上只有 ${ratio(seed, bg)}:1`).toBeGreaterThanOrEqual(3);
    }
  });

  it("暗色 Alert 比容器亮一档（不挖洞），边框读得出边界", () => {
    const page = "#16191d"; // token.colorBgLayout
    const container = "#273341"; // 暗色下 Card 的实测底色
    for (const [name, seed, bright] of semantics) {
      const bg = tintOf("dark", name, "Bg");
      const border = tintOf("dark", name, "Border");
      expect(okL(bg), `${name} 暗色底 ${bg} 比页面底 ${okL(page).toFixed(2)} 还暗，压成洞了`).toBeGreaterThan(okL(page) + 0.1);
      expect(okL(bg), `${name} 暗色底 ${bg} 该比容器 ${container} 亮一档`).toBeGreaterThan(okL(container));
      expect(okL(bg), `${name} 暗色底 ${bg} 太亮会抢过实心按钮`).toBeLessThanOrEqual(0.42);
      expect(ratio(border, container), `${name} 暗色边 ${border} 对容器看不见`).toBeGreaterThanOrEqual(1.4);
      expect(ratio(bright, bg), `${name} 暗色图标 ${bright} 在 ${bg} 上只有 ${ratio(bright, bg)}:1`).toBeGreaterThanOrEqual(3);
      // 图标必须是提亮档：实心种子压在自己的色块上只有 2.2~2.4:1
      expect(ratio(seed, bg), `${name} 暗色下实心种子 ${seed} 该读不出`).toBeLessThan(3);
      expect(alertTokens("dark")[`color${cap(name)}` as "colorInfo"], `${name} 暗色图标该换成提亮档`).toBe(bright);
      // 正文是 85% 白，按合成后的实色算
      expect(ratio(over("#f8f9fa", bg, 0.85), bg), `${name} 暗色正文对比不足`).toBeGreaterThanOrEqual(4.5);
    }
  });

  it("亮色不改图标色，只有暗色换成提亮档", () => {
    for (const [name] of semantics) {
      expect(alertTokens("light")[`color${cap(name)}` as "colorInfo"], `${name} 亮色图标该沿用种子`).toBeUndefined();
    }
    expect(alertTokens("light").colorInfoBg).not.toBe(alertTokens("dark").colorInfoBg);
  });
});

describe("暗色的文字档与次要文字", () => {
  it("五支文字档压在容器 #273341 与弹层 #2f3d4e 上都过 4.5:1（不是只压 #212529）", () => {
    // 弹层是 Modal/Drawer/Popover 的 colorBgElevated，比卡片浅一档：只按卡片定档的话，
    // 最暗的那支（dangerText）在弹窗里就掉到 4.14:1
    for (const [name, , bright] of semantics) {
      for (const surface of ["#273341", "#2f3d4e"]) {
        expect(ratio(bright, surface), `${name} 暗色文字档 ${bright} 压 ${surface} 只有 ${ratio(bright, surface).toFixed(2)}:1`).toBeGreaterThanOrEqual(4.5);
      }
    }
  });

  it("次要文字、占位符、禁用态按 Bootstrap 的不透明度档位", () => {
    for (const mode of ["light", "dark"] as const) {
      const t = adminlteTheme(mode).token!;
      expect(t.colorTextDescription).toMatch(/0\.75\)$/);
      expect(t.colorTextPlaceholder).toMatch(/0\.65\)$/);
      expect(t.colorTextDisabled).toMatch(/0\.5\)$/);
      const ink = mode === "dark" ? "#f8f9fa" : "#212529";
      const surface = mode === "dark" ? "#273341" : "#ffffff";
      expect(ratio(over(ink, surface, 0.75), surface), `${mode} 次要文字读不下来`).toBeGreaterThanOrEqual(4.5);
      expect(ratio(over(ink, surface, 0.65), surface), `${mode} 占位符读不下来`).toBeGreaterThanOrEqual(4);
      // antd 默认的 45% / 25% 就是这个组件读不下来的原因
      expect(ratio(over(ink, surface, 0.45), surface)).toBeLessThan(4);
    }
  });
});
