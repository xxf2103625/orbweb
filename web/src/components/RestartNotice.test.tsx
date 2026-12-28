import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it } from "vitest";
import RestartNotice from "./RestartNotice";

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean;
}

it("shows pending changes, the Linux upgrade command and its security boundary", () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  try {
    act(() => root.render(<RestartNotice changes={["web:地址没生效", "api:只在文件里"]} configPath={"/etc/orb web/config's.yaml"} />));
    expect(host.textContent).toContain("web:地址没生效");
    expect(host.textContent).toContain("api:只在文件里");
    expect(host.textContent).toContain("orbweb run --upgrade -c '/etc/orb web/config'\\''s.yaml'");
    expect(host.textContent).toContain("Linux");
    expect(host.textContent).toContain("不认证对端");
    expect(host.textContent).toContain("非 Linux 不支持");
    expect(host.textContent).toContain("重启服务");
    expect(host.textContent).toContain("中断连接");
  } finally {
    act(() => root.unmount());
    host.remove();
  }
});
