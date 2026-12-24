import { StrictMode, useEffect } from "react";
import { createRoot } from "react-dom/client";
import { RouterProvider } from "react-router";
import { App as AntdApp, ConfigProvider } from "antd";
import zhCN from "antd/locale/zh_CN";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import dayjs from "dayjs";
import "dayjs/locale/zh-cn";
import { router } from "./router";
import { MessageBridge } from "./MessageBridge";
import { useResolvedTheme } from "./store/theme";
import { adminlteTheme } from "./styles/theme";
import "./styles/global.css";

dayjs.locale("zh-cn");

const queryClient = new QueryClient({
  defaultOptions: {
    queries: { retry: 1, refetchOnWindowFocus: false },
  },
});

/** 把 antd <App> 上下文的 message 实例交给 http 拦截器 */
function Bridge() {
  return (
    <>
      <MessageBridge />
      <RouterProvider router={router} />
    </>
  );
}

function ThemedApp() {
  // 生效档（跟随系统时跟着 OS 走）；首帧的 data-theme 由 index.html 的内联脚本提前挂好
  const mode = useResolvedTheme();

  // 装饰层（渐变等 CSS）按 data-theme 切换
  useEffect(() => {
    document.documentElement.dataset.theme = mode;
  }, [mode]);

  return (
    <ConfigProvider locale={zhCN} theme={adminlteTheme(mode)}>
      <AntdApp>
        <QueryClientProvider client={queryClient}>
          <Bridge />
        </QueryClientProvider>
      </AntdApp>
    </ConfigProvider>
  );
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <ThemedApp />
  </StrictMode>,
);
