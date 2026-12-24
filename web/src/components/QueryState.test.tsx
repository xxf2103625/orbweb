import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AxiosError } from "axios";
import { ApiError } from "../api/http";
import QueryState, { QueryError, errorText, type QueryLike } from "./QueryState";

// React 19 要求显式声明"这是 act 驱动的环境"，否则 render 直接报错；
// @types/react 19 没把这个全局声明出来，只能自己补一行
declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean;
}

function fakeQuery(over: Partial<QueryLike> = {}): QueryLike {
  return {
    data: undefined,
    isPending: false,
    isError: true,
    isFetching: false,
    error: new ApiError(500, "配置不存在"),
    refetch: vi.fn(),
    ...over,
  };
}

let host: HTMLDivElement;
let root: Root;

function render(node: ReactNode) {
  act(() => root.render(node));
}

/** 重试按钮（Alert 的 action 里那一个） */
function retryButton(): HTMLButtonElement {
  const btn = host.querySelector<HTMLButtonElement>("button");
  if (!btn) throw new Error("没有渲染出重试按钮");
  return btn;
}

beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

describe("QueryError", () => {
  it("失败态给出中文说明与可点击的重试，点一次就 refetch 一次", () => {
    const query = fakeQuery();
    render(<QueryError query={query} />);

    expect(host.textContent).toContain("加载失败");
    expect(host.textContent).toContain("配置不存在"); // 后端的中文 msg 原样给出
    const btn = retryButton();
    expect(btn.textContent).toContain("重试");
    expect(btn.disabled).toBe(false);

    act(() => btn.click());
    expect(query.refetch).toHaveBeenCalledTimes(1);
  });

  it("重试进行中按钮进 loading 态，且不再重复触发", () => {
    const query = fakeQuery();
    render(<QueryError query={query} />);
    expect(retryButton().className).not.toContain("ant-btn-loading");

    // 同一条查询转为"正在重取"（react-query 的 isFetching），按钮必须转圈并挡住重复点击
    render(<QueryError query={fakeQuery({ refetch: query.refetch, isFetching: true })} />);
    const btn = retryButton();
    expect(btn.className).toContain("ant-btn-loading");
    act(() => btn.click());
    expect(query.refetch).toHaveBeenCalledTimes(0);
  });

  it("次要数据失败用更轻的标题并说清影响", () => {
    render(
      <QueryError
        query={fakeQuery({ error: new Error("boom") })}
        title="角色字典加载失败"
        impact="下面的选项可能是空的。"
        type="warning"
      />,
    );
    expect(host.querySelector(".ant-alert-warning")).not.toBeNull();
    expect(host.textContent).toContain("角色字典加载失败");
    expect(host.textContent).toContain("下面的选项可能是空的。");
  });
});

describe("QueryState", () => {
  it("首次加载渲染占位，不提前弹错误", () => {
    render(
      <QueryState query={fakeQuery({ isError: false, isPending: true })} loading={<div>占位</div>}>
        <div>表单</div>
      </QueryState>,
    );
    expect(host.textContent).toContain("占位");
    expect(host.textContent).not.toContain("表单");
    expect(host.querySelector("button")).toBeNull();
  });

  it("不传占位时给骨架屏（页面原来的观感不变）", () => {
    render(
      <QueryState query={fakeQuery({ isError: false, isPending: true })}>
        <div>表单</div>
      </QueryState>,
    );
    expect(host.querySelector(".ant-skeleton")).not.toBeNull();
  });

  it("成功渲染 children，没有 Alert", () => {
    render(
      <QueryState query={fakeQuery({ isError: false, data: { a: 1 } })}>
        <div>表单</div>
      </QueryState>,
    );
    expect(host.textContent).toBe("表单");
    expect(host.querySelector(".ant-alert")).toBeNull();
  });

  it("刷新失败但还有上一次的数据：保留内容 + 一条警告，而不是整页变错误页", () => {
    const query = fakeQuery({ data: { a: 1 } });
    render(
      <QueryState query={query}>
        <div>表单</div>
      </QueryState>,
    );
    expect(host.textContent).toContain("表单"); // 已经填好的表单不能被错误页吞掉
    expect(host.querySelector(".ant-alert-warning")).not.toBeNull();
    expect(host.textContent).toContain("刷新失败");
    act(() => retryButton().click());
    expect(query.refetch).toHaveBeenCalledTimes(1);
  });

  it("什么都没有又失败了：整页错误态，重试能救回来", () => {
    render(
      <QueryState query={fakeQuery()}>
        <div>表单</div>
      </QueryState>,
    );
    expect(host.textContent).not.toContain("表单");
    expect(host.querySelector(".ant-alert-error")).not.toBeNull();
    expect(retryButton().disabled).toBe(false);
  });
});

describe("errorText", () => {
  it("后端错误直接用后端给的那句话，不重写成前端自己的说法", () => {
    expect(errorText(new ApiError(404, "没有名叫 app 的站点"))).toBe("没有名叫 app 的站点");
  });

  it("网络层错误翻成中文，不把 Network Error 甩给用户", () => {
    expect(errorText(new AxiosError("Network Error", "ERR_NETWORK"))).toBe(
      "网络异常,orbweb 没有应答",
    );
    const withResp = new AxiosError("Request failed with status code 500", "ERR_BAD_RESPONSE");
    withResp.response = { status: 500 } as never;
    expect(errorText(withResp)).toBe("请求失败(HTTP 500)");
  });

  it("空消息 / 非 Error 抛出物也有话说（不能渲染出一条空描述）", () => {
    expect(errorText(new Error("   "))).toBe("服务没有返回内容，请检查网络后重试。");
    expect(errorText("boom")).toBe("服务没有返回内容，请检查网络后重试。");
    expect(errorText(undefined)).toBe("服务没有返回内容，请检查网络后重试。");
  });
});
