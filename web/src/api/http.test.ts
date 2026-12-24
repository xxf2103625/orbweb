import { describe, expect, it } from "vitest";
import { csrfFromCookie } from "./http";

/**
 * 写请求要带的 `X-CSRF-Token` 只有一个来源:登录时服务端发的可读 cookie `orbweb_csrf`
 * (docs/07-admin-api.md 的「会话与 CSRF」)。刷新页面之后 store 里什么都没有,这个解析函数就是
 * 唯一的入口,所以它得能把值从一堆 cookie 里挑出来,并且把「过期留下的空值」当成没登录。
 */
const expire = () => {
  document.cookie = "orbweb_csrf=; path=/; expires=Thu, 01 Jan 1970 00:00:00 GMT";
};

describe("csrfFromCookie", () => {
  it("is null when no session cookie is there", () => {
    expire();
    expect(csrfFromCookie()).toBeNull();
  });

  it("picks its own value out of a jar with other cookies", () => {
    document.cookie = "orbweb_theme=dark; path=/";
    document.cookie = "orbweb_csrf=9f2c1e; path=/";
    expect(csrfFromCookie()).toBe("9f2c1e");
  });

  it("treats the empty value a logout leaves behind as no proof", () => {
    document.cookie = "orbweb_csrf=; path=/";
    expect(csrfFromCookie()).toBeNull();
  });
});
