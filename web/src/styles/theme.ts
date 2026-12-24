import { theme as antdTheme, type ThemeConfig } from "antd";
import type { ResolvedMode } from "../store/theme";

/**
 * 配色取自 AdminLTE 4 的扩展色板（https://adminlte.io/themes/v4/docs/colors.html）：
 * 九个彩色 + 五个中性色在 OKLCH 里生成，每个彩色配白字都 ≥ 4.5:1，语义色沿用
 * Bootstrap 5.3 的 theme colors。圆角是 Bootstrap 的 .375/.5/.25/.125rem 刻度，
 * 也就是 antd 的 6/8/4/2。
 *
 * 两个模式的分工（照 AdminLTE 自己的规则 + antd 暗色算法的实际行为，实测值见
 * styles/theme.test.ts）：
 * - **实心面**（按钮、选中项、进度条、Tag）用同一批种子色。antd 的暗色算法会再
 *   压暗一档（sky→`#126c98`、danger→`#be303e`），压完配白字仍是 5.0 / 4.6:1。
 * - **当文字/链接用**时暗色下换成同色相的提亮档（Bootstrap 的 `*-text-emphasis`
 *   思路）：`colorLink` 给 `#6cbcee` 渲染成 `#5fa3cd`，压在 `#16191d` 上 6.4:1；
 *   `color*Text` 四档实测 4.6 ~ 5.7:1。不这么做的话 `#127caf` 当文字只有 3.3:1。
 * - 一处没救：`type="link"` 的 danger 走的是实心 `colorError`（暗色 3.1:1），
 *   Bootstrap 暗色的 `.text-danger` 同样如此；要稳就用实心 Tag/按钮配白字。
 */
export const lte = {
  // 彩色（白字均 ≥ 4.5:1）
  sky: "#127caf", // 经典 AdminLTE 蓝，本版重做到白字可读
  indigo: "#6f60ea",
  violet: "#9553db",
  fuchsia: "#b347be",
  pink: "#cd388d",
  orange: "#c84e10",
  amber: "#a56710",
  olive: "#5f7f0f",
  teal: "#12827d",
  // 中性色（侧栏那一族，冷调）
  navy: "#1d2d4c",
  steel: "#3a4860",
  slate: "#566577",
  graphite: "#32363c",
  midnight: "#1e1d2d",
  // Bootstrap 5.3 theme colors
  success: "#198754",
  warning: "#ffc107",
  danger: "#dc3545",
  info: "#0dcaf0",
  // 暗色的文字档：Bootstrap 暗色 `*-text-emphasis` 的同一档位--色相角跟着种子
  // （sRGB/HSL 角，与实心面同族），HSL 明度从 0.70 起、饱和度收到 ≤ 0.62（再高就是霓虹灯），
  // 不够就把明度往上推，直到压在**容器** #273341 与**弹层** #2f3d4e（Modal/Drawer/Popover 的
  // colorBgElevated，比卡片浅一档）上都 ≥ 4.8:1。之前按 #212529 定的 #3fa79f/#3fa877 压在真正
  // 的卡片色 #273341 上只有 4.3:1，差的就是这一档；dangerText 也栽在只按卡片定档——它是五支里
  // 最暗的一支，压卡片 4.80 刚好过，压弹层只剩 4.14，于是再提一档到 #e8969d（弹层 4.89）。
  skyText: "#83c3e2",
  tealText: "#83e2de",
  amberText: "#e2ba83",
  successText: "#83e2b6",
  dangerText: "#e8969d",
  // Bootstrap 5.3 的表面与描边
  lightLayout: "#f8f9fa", // gray-100 / body-tertiary
  lightBorder: "#dee2e6", // gray-200~300
  lightBorderSoft: "#e9ecef",
  lightInk: "#212529", // gray-900，Bootstrap 亮色正文色
  darkBase: "#1b1f24", // 比 body-bg 再深一档，容器才能被算法抬到 #212529
  darkInk: "#f8f9fa",
  darkBorder: "rgba(255, 255, 255, 0.15)",
  darkTableHead: "#2c3034", // body-secondary
  siderLight: "#1d2d4c", // navy：AdminLTE 的 semi-dark 侧栏
  siderDark: "#16233c", // navy 压暗一档，暗色下仍与容器分得开
} as const;

/** 侧栏在两个模式下都是深色（AdminLTE 的 semi-dark skin），菜单色只算一份 */
const menuOnNavy = {
  darkItemBg: "transparent",
  darkSubMenuItemBg: "rgba(0, 0, 0, 0.18)",
  darkItemColor: "rgba(255, 255, 255, 0.75)", // Bootstrap 深色面上的 nav-link
  darkItemHoverBg: "rgba(255, 255, 255, 0.08)",
  darkItemHoverColor: "#ffffff",
  darkItemSelectedBg: lte.sky,
  darkItemSelectedColor: "#ffffff",
  itemBorderRadius: 6,
  itemMarginInline: 8,
  itemHeight: 40,
  itemPaddingInline: 12,
};

/**
 * Alert 的底色与描边自己给，不用 antd 从种子色推导的那套（实测值都在下面）。
 *
 * 推导值两个模式都跑偏：
 * - 亮色 info 底 `#b6c2bf`（OKLab L 0.80）、warning 底 `#e6e0cf`（L 0.91）。种子色本身
 *   只有 L 0.55，跟白做 alpha 混合只能得到**中明度、彩度被冲光**的灰调：压在白卡片
 *   （L 1.0）上像两块脏印子，而暖米与冷灰同页摆放还会互相染色（同时对比把米色推黄、
 *   把灰色推青），于是"看着不舒服"。
 * - 暗色 info 底 `#111919`（L 0.21）比页面底 `#16191d`（L 0.21）还暗，边框 `#133534`
 *   对容器只有 1.03:1：边界看不见、色相全丢，只剩一个洞。
 *
 * 换成 Bootstrap `*-bg-subtle / *-border-subtle` 那两层。配方（数值由 styles/theme.test.ts
 * 逐条钉住）：
 *
 * | 档 | OKLab 明度 L | 彩度 C |
 * | --- | --- | --- |
 * | 亮色底 | 0.955（白卡 1.0 与页面底 0.98 之上偏浅） | 种子的 ~0.34 倍 |
 * | 亮色边 | 0.87 | 种子的 ~0.54 倍 |
 * | 暗色底 | 0.37（页面底 0.21、容器 0.32 之上） | 种子的 ~0.43 倍 |
 * | 暗色边 | 0.50 | 种子的 ~0.63 倍 |
 *
 * 三条讲究：
 *
 * 1. **色相跟的是 sRGB 色相角，不是 OKLCH 色相角**。种子红 `#dc3545` 的 OKLCH 角是 80°
 *    （偏橙），沿等色相角提亮会淡成砖茶色--那正是"脏"的另一半成因；保持 sRGB 角等价于
 *    "往白里兑"，也就是人给这支颜色起的名字（红/琥珀/青/绿），淡下来仍是同一档语义。
 * 2. **彩度三档递增**：色块最低（只够读出是哪档语义）、边框居中（负责边界可读）、图标
 *    最高（暗色下把 Alert 作用域里的 `colorX` 换成提亮档，实心种子压在自己的色块上只有
 *    2.2~2.4:1，换完 4.0~6.8:1）。正文沿用 antd 的 `colorText`：亮 13.5:1、暗 7.5:1。
 * 3. **暗色的"加色"是提亮不是压暗**，所以 Alert 底恒比它所在的容器亮一档（对页面底
 *    1.65~1.74:1），不再往容器里挖洞。
 */
const alertTint = {
  light: {
    warning: { bg: "#feeddd", border: "#eeceae" },
    info: { bg: "#dcf7f4", border: "#abe0dc" },
    success: { bg: "#e2f6e9", border: "#b7e0c6" },
    error: { bg: "#ffe9e8", border: "#f7c7c5" },
  },
  dark: {
    warning: { bg: "#523a22", border: "#805a32" },
    info: { bg: "#1a4846", border: "#21716d" },
    success: { bg: "#284835", border: "#3c7052" },
    error: { bg: "#573534", border: "#895151" },
  },
} as const;

/**
 * antd 的 13 支预设色种子（`<Tag color="red">` 那批）。名字必须和 antd 的 PresetColors 对得上，
 * 换的就是这里；volcano 在 AdminLTE 里没有对应色，留 antd 的那支。
 */
const presetSeeds = {
  red: lte.danger,
  volcano: "#d9480f",
  orange: lte.orange,
  gold: lte.amber,
  yellow: lte.warning,
  lime: lte.olive,
  green: lte.success,
  cyan: lte.teal,
  blue: lte.sky,
  geekblue: lte.indigo,
  purple: lte.violet,
  magenta: lte.fuchsia,
  pink: lte.pink,
} as const;

/** HSL <-> hex：淡出与加深只动明度和饱和度，色相角跟着种子（alertTint 的第 1 条讲究） */
function hslOf(hex: string) {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255);
  const max = Math.max(r, g, b);
  const min = Math.min(r, g, b);
  const d = max - min;
  if (!d) return { h: 0, s: 0, l: max };
  const h = max === r ? ((g - b) / d) % 6 : max === g ? (b - r) / d + 2 : (r - g) / d + 4;
  return { h: (((h * 60) % 360) + 360) % 360, s: d / (1 - Math.abs(max + min - 1)), l: (max + min) / 2 };
}

function hslHex(h: number, s: number, l: number) {
  const c = (1 - Math.abs(2 * l - 1)) * s;
  const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
  const m = l - c / 2;
  const seg: [number, number, number][] = [[c, x, 0], [x, c, 0], [0, c, x], [0, x, c], [x, 0, c], [c, 0, x]];
  const [r, g, b] = seg[Math.floor((((h % 360) + 360) % 360) / 60) % 6];
  return "#" + [r + m, g + m, b + m].map((v) => Math.round(Math.min(1, Math.max(0, v)) * 255).toString(16).padStart(2, "0")).join("");
}

const wcagLum = (hex: string) => {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255)
    .map((v) => (v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};
const onBg = (fg: string, bg: string) => {
  const [x, y] = [wcagLum(fg), wcagLum(bg)].toSorted((m, n) => n - m);
  return (x + 0.05) / (y + 0.05);
};
const clamp = (v: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, v));

/**
 * 标签色阶：一支种子算出 底 / 边 / 字 三档。antd 自己那套是从种子的 palette[1]/[3]/[7] 取的，
 * 而 AdminLTE 这批种子又暗又灰（green #198754 的 palette[1] 是 #bbc7bf 那种灰绿），淡出来
 * 正是"脏"；文字用 palette[7] 压在浅底上只有 3.4~4.3:1。所以按 Alert 那套层级重算：
 *
 * | 档 | 亮色 | 暗色 |
 * | --- | --- | --- |
 * | 底 | HSL 明度 0.955 | 0.13 |
 * | 边 | 0.87 | 0.26 |
 * | 字 | 从 0.36 起往下压，直到对底色 ≥ 4.8:1 | 从 0.70 起往上提，同上 |
 *
 * 饱和度按种子收在 0.30~0.62（亮色的字放到 0.45~0.80，否则压到那么暗就糊成一团黑）。
 * 标签的底比 Alert 的底暗得多（0.13 vs 0.37）是有意的：Alert 是块，要浮在容器上；标签是片，
 * 底越暗，同色相的字越有地方站。实心标签不在这套里，直接用种子配白字（种子本来就是按
 * 白字 ≥ 4.5:1 挑的）。
 */
function tagScale(seed: string, dark: boolean) {
  const { h, s } = hslOf(seed);
  const bgS = clamp(s, 0.3, dark ? 0.55 : 0.6);
  let bgL = dark ? 0.13 : 0.955;
  let bg = hslHex(h, bgS, bgL);
  // 黄色一族在同一个 HSL 明度下亮得多（yellow 的 HSL 0.13 压不过容器），继续压暗到分得开
  if (dark) {
    while (onBg(bg, "#273341") < 1.12 && bgL > 0.04) {
      bgL -= 0.005;
      bg = hslHex(h, bgS, bgL);
    }
  }
  const border = hslHex(h, clamp(s, 0.3, dark ? 0.55 : 0.68), dark ? 0.26 : 0.87);
  let text = hslHex(h, clamp(s, dark ? 0.3 : 0.45, dark ? 0.62 : 0.8), dark ? 0.7 : 0.36);
  for (let step = 0; step < 120 && onBg(text, bg) < 4.8; step++) {
    const l = (dark ? 0.7 : 0.36) + (dark ? 1 : -1) * 0.005 * (step + 1);
    if (l < 0.1 || l > 0.88) break;
    text = hslHex(h, clamp(s, dark ? 0.3 : 0.45, dark ? 0.62 : 0.8), l);
  }
  return { bg, border, text };
}

/**
 * 预设标签的 token 补丁。antd 的预设标签读 `red1`（底）/`red3`（边）/`red6`（实心底）/`red7`（字），
 * 这几档在色板表里、不在 AliasToken 类型里，所以整块断言一次。
 */
function presetTagTokens(dark: boolean) {
  const patch: Record<string, string> = {};
  for (const [name, seed] of Object.entries(presetSeeds)) {
    const t = tagScale(seed, dark);
    // 实心档 antd 只配白字（colorTextLightSolid），yellow 这类亮种子压不住，同色相压暗到配得上白字
    const { h, s, l } = hslOf(seed);
    let solid: string = seed;
    for (let lv = l; onBg("#ffffff", solid) < 4.5 && lv > 0.1; lv -= 0.01) {
      solid = hslHex(h, s, lv);
    }
    patch[`${name}1`] = t.bg;
    patch[`${name}3`] = t.border;
    patch[`${name}6`] = solid;
    patch[`${name}7`] = t.text;
  }
  return patch as NonNullable<NonNullable<ThemeConfig["components"]>["Tag"]>;
}

/**
 * 侧栏底色：两个模式都是 navy（AdminLTE 的 semi-dark skin：深色侧栏 + 浅色头部）。
 * 窄屏那个离屏导航抽屉复用同一份，免得抽屉和常驻侧栏差出一档颜色。
 */
export function siderBg(mode: ResolvedMode) {
  return mode === "dark" ? lte.siderDark : lte.siderLight;
}

/**
 * 顶栏底色。AdminLTE 的 `.app-header` 是 `bg-body` + 一条 `border-bottom`，不是透明悬浮，
 * 所以顶栏要是不透明，页面滚过去时不会从底下透上来；这里把值给出去，BasicLayout 的
 * sticky 顶栏直接用它。
 */
export function headerBg(mode: ResolvedMode) {
  return mode === "dark" ? "#212529" : "#ffffff";
}

export function adminlteTheme(mode: ResolvedMode): ThemeConfig {
  const dark = mode === "dark";
  const tint = alertTint[mode];
  return {
    algorithm: dark ? antdTheme.darkAlgorithm : antdTheme.defaultAlgorithm,
    cssVar: {},
    token: {
      // 语义色：实心面两个模式同一批值（白字均过 4.5:1）
      colorPrimary: lte.sky,
      colorSuccess: lte.success,
      colorWarning: lte.amber, // 不用 Bootstrap 的 #ffc107：它在 antd 里既当背景也当文字，
      colorError: lte.danger, //  黄底压白字只有 1.6:1；amber 是 AdminLTE 给 pending 用的那支
      colorInfo: lte.teal,
      // 文字档：暗色下必须提亮，否则链接/文字型按钮压在 #212529 上只有 3.3:1
      colorLink: dark ? lte.skyText : lte.sky,
      colorLinkHover: dark ? "#7cc0e6" : lte.sky,
      ...(dark
        ? {
            colorPrimaryText: lte.skyText,
            colorPrimaryTextHover: "#7cc0e6",
            colorPrimaryTextActive: lte.sky,
            colorSuccessText: lte.successText,
            colorWarningText: lte.amberText,
            colorErrorText: lte.dangerText,
            colorInfoText: lte.tealText,
          }
        : {}),
      // 表面与描边取 Bootstrap 的值
      colorTextBase: dark ? lte.darkInk : lte.lightInk,
      colorBgBase: dark ? lte.darkBase : "#ffffff",
      colorBgLayout: dark ? "#16191d" : lte.lightLayout,
      colorBorder: dark ? lte.darkBorder : lte.lightBorder,
      colorBorderSecondary: dark ? "rgba(255, 255, 255, 0.1)" : lte.lightBorderSoft,
      // 预设色板的种子换成 AdminLTE 的对应色（antd 默认 blue #1677ff、green #52c41a、
      // red #cf1322 跟上面的语义色是两套色相，同一页里"红"会出现两种红）。
      // 标签用到的 1/3/6/7 四档另算，见 presetTagTokens。
      ...presetSeeds,
      // 次要文字：antd 用 45% 不透明度，Bootstrap 的 --bs-secondary-color 是 75%。45% 压在
      // 容器上只有 2.7:1（亮）/ 3.8:1（暗），而 Statistic 标题、Form 说明文字、Empty 描述、
      // Result 副标题全是它，整页像蒙了层灰。占位符按 Bootstrap 的 tertiary 提到 65%。
      colorTextDescription: dark ? "rgba(248, 249, 250, 0.75)" : "rgba(33, 37, 41, 0.75)",
      colorTextPlaceholder: dark ? "rgba(248, 249, 250, 0.65)" : "rgba(33, 37, 41, 0.65)",
      // 禁用态同理：antd 用 25%（"批量启用"没选中行时像被擦掉），Bootstrap 是整个控件
      // opacity .65。取 50%：仍然明显比可用态淡，但读得出来（4:1 上下，禁用态本来豁免 WCAG）
      colorTextDisabled: dark ? "rgba(248, 249, 250, 0.5)" : "rgba(33, 37, 41, 0.5)",
      // 圆角：Bootstrap 的 .375rem / .5rem / .25rem / .125rem
      borderRadius: 6,
      borderRadiusLG: 8,
      borderRadiusSM: 4,
      borderRadiusXS: 2,
    },
    components: {
      Layout: {
        siderBg: siderBg(mode),
        headerBg: headerBg(mode),
        bodyBg: dark ? "#16191d" : lte.lightLayout,
        triggerBg: dark ? "#111b2e" : "#16233c",
        triggerColor: "rgba(255, 255, 255, 0.65)",
      },
      Menu: menuOnNavy,
      Table: {
        headerBg: dark ? lte.darkTableHead : lte.lightLayout,
        rowHoverBg: dark ? "rgba(255, 255, 255, 0.05)" : "rgba(18, 124, 175, 0.06)",
        borderColor: dark ? "rgba(255, 255, 255, 0.1)" : lte.lightBorderSoft,
        headerSplitColor: dark ? "rgba(255, 255, 255, 0.1)" : lte.lightBorderSoft,
      },
      // 这几条只作用于 Alert 自己的样式作用域（Alert 的底色读 colorXBg、描边读 colorXBorder、
      // 图标读 colorX；Alert 正文读全局 colorText，所以不在这里动）
      Alert: {
        colorWarningBg: tint.warning.bg,
        colorWarningBorder: tint.warning.border,
        colorInfoBg: tint.info.bg,
        colorInfoBorder: tint.info.border,
        colorSuccessBg: tint.success.bg,
        colorSuccessBorder: tint.success.border,
        colorErrorBg: tint.error.bg,
        colorErrorBorder: tint.error.border,
        // 暗色下图标换成同色相提亮档：实心种子色压在自己的色块上只有 2.2~2.4:1，
        // 提亮档 4.0~6.8:1（非文字元素按 3:1 要求）
        ...(dark
          ? {
              colorWarning: lte.amberText,
              colorInfo: lte.tealText,
              colorSuccess: lte.successText,
              colorError: lte.dangerText,
            }
          : {}),
      },
      // 暗色下算法会把 colorPrimary 再压暗一档（sky→#126c98）：当实心面配白字没问题
      // （5.0:1），当**文字**用就不够（分页当前页 2.2:1）。分页那一格是纯文字，换提亮档。
      Pagination: dark ? { itemActiveColor: lte.skyText, itemActiveColorHover: "#9ccfea" } : {},
      // danger 按钮同理：暗色下描边/文字/链接型 danger 的字读 colorError（暗色算法推出来是
      // #be303e），压在容器上只有 2.25:1，而这三型才是模板里 danger 的主用法（行内"删除"、
      // 批量删除）。换成提亮档后实心那一型的底也跟着变亮（#e8969d），antd 给实心配的字仍是
      // 白（colorTextLightSolid），白字压亮红只有 2.3:1，所以把 dangerColor 一并换成深墨
      // （7.7:1）--Bootstrap 的 .btn-warning 也是亮底配深字。primary 反不过来：实心的
      // primary 才是主用法（#126c98 配白字 5.8:1 够用），动它等于把主按钮做成亮蓝。
      Button: dark
        ? {
            colorError: lte.dangerText,
            colorErrorHover: "#ec9ea6",
            colorErrorActive: "#d97d86",
            dangerColor: "#2b1214",
          }
        : {},
      // 校验错误文字（.ant-form-item-explain-error）读的是 colorError，不是 colorErrorText
      // （form/style/index.js:244），暗色下 #dc3545 压卡片底只有 2.84:1。换提亮档；同一个 token
      // 还算 labelRequiredMarkColor（:457），必填星号一并修好。
      Form: dark ? { colorError: lte.dangerText } : {},
      // 标签：预设色（red/blue/...）与状态色（success/error/warning/processing）走同一套
      // 色阶，两个模式、四种变体（filled/outlined/solid）的字都压在 4.8:1 以上。
      // 状态标签的字直接读 colorX（antd 拿实心种子当文字用，亮色压在浅底上只有 3.9:1），
      // 所以这里连 colorX 一起换。副作用是实心状态标签的底也变成这一档：亮色档本来就是深色，
      // antd 配的白字正好；暗色档是浅色，白字只有 1.5:1，由 global.css 里那条规则换成深墨
      // （antd 没有能分开这两者的 token，.ant-tag-solid 一律配 colorTextLightSolid）。
      Tag: (() => {
        const st = (seed: string) => tagScale(seed, dark);
        const warn = st(lte.amber);
        const info = st(lte.teal);
        const ok = st(lte.success);
        const bad = st(lte.danger);
        return {
          ...presetTagTokens(dark),
          colorWarningBg: warn.bg,
          colorWarningBorder: warn.border,
          colorWarning: warn.text,
          colorInfoBg: info.bg,
          colorInfoBorder: info.border,
          colorInfo: info.text,
          colorSuccessBg: ok.bg,
          colorSuccessBorder: ok.border,
          colorSuccess: ok.text,
          colorErrorBg: bad.bg,
          colorErrorBorder: bad.border,
          colorError: bad.text,
        };
      })(),
    },
  };
}
