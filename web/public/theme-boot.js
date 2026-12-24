// 主题首帧脚本。必须是无 type=module 的经典脚本、放在 <head> 里，React 挂载前就把
// data-theme 定下来：global.css 里 html/body 的底色是写死的亮色，data-theme 要等
// main.tsx 的 effect 才挂上，暗色用户刷新就会闪一帧亮底。
//
// 为什么是独立文件而不是 index.html 里的内联 <script>：响应的 CSP 是
// `script-src 'self'`（orbweb 的 admin 监听口发的安全头），内联脚本会被直接拦掉，
// 而且是静默拦掉——页面照常渲染，只是每次都闪白。
//
// 存储契约与 src/store/theme.ts 一致（键 orbweb-theme，值 { state: { mode } }），
// 判定也是那一份 resolveMode：system 交给 prefers-color-scheme。改那边要连这里一起改，
// src/store/theme.test.ts 钉住了键名与三档。
(function () {
  // 默认跟随系统，与 src/store/theme.ts 的初始 mode 同一个值（那边注释说明了为什么必须同步）
  var mode = "system";
  try {
    var saved = JSON.parse(localStorage.getItem("orbweb-theme") || "{}");
    var m = saved && saved.state && saved.state.mode;
    if (m === "light" || m === "dark" || m === "system") mode = m;
  } catch {
    // 存储被写坏（手改、旧版本）就退回默认档，别让页面白屏
  }
  if (mode === "system") {
    mode = window.matchMedia && matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
  }
  document.documentElement.dataset.theme = mode;
  // 排查用：控制台读 window.__themeBoot 就知道首帧定成了哪一档
  window.__themeBoot = mode;
})();
