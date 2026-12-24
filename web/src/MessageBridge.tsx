import { useEffect } from "react";
import { App } from "antd";
import { setMessageApi } from "./api/http";

/** 挂载在 antd <App> 内，把上下文 message 实例注册给 http 拦截器 */
export function MessageBridge() {
  const { message } = App.useApp();
  useEffect(() => {
    setMessageApi(message);
    return () => setMessageApi(null);
  }, [message]);
  return null;
}
