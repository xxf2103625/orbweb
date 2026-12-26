/**
 * 页面的显示信息:标题 + 上级分组。侧栏菜单、面包屑、标题区(`components/PageHeader`)都读
 * 这一份,免得三处各写一遍对不上。
 *
 * 这里也没有 rtemp 那份的 `requires`:orbweb 只有一个账号,登录与否是唯一的大门
 * (`router/BasicLayout.tsx` 读 `store/session.ts` 的 `who`),没有按页面分的权限。没登录时连菜单
 * 都不渲染,所以每个路由要么整个看得到,要么整个进不去。
 */
export interface RouteMeta {
  title: string;
  /** 上级分组的路径,面包屑里插在当前页前面;分组没有路由,所以只显示文字不给链接 */
  parent?: string;
}

export const HOME_PATH = "/overview";

export const ROUTE_META: Record<string, RouteMeta> = {
  "/overview": { title: "概览" },
  "/sites": { title: "站点" },
  "/upstreams": { title: "后端" },
  "/listeners": { title: "监听口" },
  "/certs": { title: "证书" },
  "/config": { title: "配置" },
  "/logs": { title: "日志" },
  "/metrics": { title: "指标" },
};

/** `/site/<名字>` 是动态段,站点名可以带点、横线,所以按前缀认 */
const SITE_EDIT: RouteMeta = { title: "站点编辑", parent: "/sites" };

export function metaFor(path: string): RouteMeta | null {
  if (path.startsWith("/site/")) return SITE_EDIT;
  return ROUTE_META[path] ?? null;
}

/** 菜单/标题文案;没登记的路径返回空串(PageHeader 据此整块不渲染) */
export function titleOf(path: string): string {
  return metaFor(path)?.title ?? "";
}

export interface Crumb {
  key: string;
  title: string;
  /** 有值则渲染成站内链接,没有就是纯文字(分组、当前页) */
  href?: string;
}

/**
 * 面包屑:站点 → 上级分组 → 当前页。路径没登记(404)返回 null,标题区整块不渲染。
 * 编辑某一页时把站点名放在最后一级的文字里,读者才知道自己改的是哪一个。
 */
export function crumbsFor(path: string, siteName?: string): Crumb[] | null {
  const meta = metaFor(path);
  if (!meta) return null;
  const crumbs: Crumb[] = [];
  if (path !== HOME_PATH) crumbs.push({ key: "home", title: titleOf(HOME_PATH), href: HOME_PATH });
  if (meta.parent) crumbs.push({ key: meta.parent, title: titleOf(meta.parent), href: meta.parent });
  crumbs.push({
    key: "current",
    title: meta.parent && siteName ? `${meta.title}：${siteName}` : meta.title,
  });
  return crumbs;
}
