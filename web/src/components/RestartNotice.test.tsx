import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it } from "vitest";
import RestartNotice from "./RestartNotice";

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean;
}

it("shows pending listener changes and warns that applying them interrupts connections", () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  try {
    act(() => root.render(<RestartNotice changes={["web:地址没生效", "api:只在文件里"]} />));
    expect(host.textContent).toContain("web:地址没生效");
    expect(host.textContent).toContain("api:只在文件里");
    expect(host.textContent).toContain("重启服务");
    expect(host.textContent).toContain("中断连接");
    expect(host.textContent).not.toContain("--upgrade");
  } finally {
    act(() => root.unmount());
    host.remove();
  }
});
