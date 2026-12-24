import { Alert, Button, Skeleton } from "antd";
import { ReloadOutlined } from "@ant-design/icons";
import { isAxiosError } from "axios";
import type { CSSProperties, ReactNode } from "react";
import { ApiError, transportErrorText } from "../api/http";

/**
 * 页面级"加载失败"兜底。
 *
 * 全局 toast（`api/http.ts`）只弹一次就消失，失败后页面本身常常是空白或空表格——
 * 用户既不知道是没网还是没数据，也没有第二次机会。这里把 Dashboard 原本内联的那条
 * 错误 Alert 抽出来：说明为什么失败 + 一个「重试」按钮（走 react-query 的 refetch）。
 */

/**
 * `useQuery` 结果里本组件用到的那几个字段。结构化接收（而不是 import 一个
 * UseQueryResult 类型）有两个好处：调用方原样传 `useQuery(...)` 就行，测试也不用
 * 起 QueryClientProvider——只钉住我们真正依赖的那几个属性。
 */
export interface QueryLike<T = unknown> {
  data: T | undefined;
  isPending: boolean;
  isError: boolean;
  isFetching: boolean;
  /**
   * react-query 的 `fetchStatus`。`enabled: false` 的查询是 `idle`:它不是"正在加载",是根本没
   * 开始(缺凭据时页面就该这么说,而不是给一段永远转不完的骨架屏)。老调用方不传就是 undefined,
   * 行为与从前一致。
   */
  fetchStatus?: "idle" | "fetching" | "paused";
  error: unknown;
  refetch: () => unknown;
}

/**
 * 失败说明的中文口径。后端信封错误（`ApiError`）的 msg 本来就是后端给的中文，直接
 * 用；网络层的 `AxiosError` 只有英文 message（"Network Error"），得换成中文说法，
 * 措辞与全局 toast 同源（`http.ts` 的 `transportErrorText`）。
 */
export function errorText(error: unknown): string {
  if (error instanceof ApiError) return error.message;
  if (isAxiosError(error)) return transportErrorText(error.response?.status);
  const msg = error instanceof Error ? error.message.trim() : "";
  return msg || "服务没有返回内容，请检查网络后重试。";
}

interface QueryErrorProps {
  query: QueryLike;
  /** 默认「加载失败」；次要数据（角色字典、头像集）失败时用更轻的标题 */
  title?: string;
  /** 追加一句"这次失败影响什么"，比裸错误消息更能让人决定要不要重试 */
  impact?: string;
  type?: "error" | "warning";
  style?: CSSProperties;
}

/** 一条错误说明 + 重试按钮。页面级失败直接早返回它；表格页挂在表格上方 */
export function QueryError({
  query,
  title = "加载失败",
  impact,
  type = "error",
  style,
}: QueryErrorProps) {
  return (
    <Alert
      type={type}
      showIcon
      style={style}
      title={title}
      description={impact ? `${errorText(query.error)} ${impact}` : errorText(query.error)}
      action={
        <Button
          type="primary"
          size="small"
          danger
          icon={<ReloadOutlined />}
          // 重试进行中按钮转圈；此时再点也是 refetch，不必额外禁用
          loading={query.isFetching}
          onClick={() => void query.refetch()}
        >
          重试
        </Button>
      }
    />
  );
}

interface QueryStateProps<T> {
  query: QueryLike<T>;
  /** 首次加载的占位；默认一段骨架屏，页面原本用的是 Skeleton 就照传 */
  loading?: ReactNode;
  /** `enabled: false`（通常是还没填 token）时显示什么；默认一句「先填 token」 */
  notStarted?: ReactNode;
  /**
   * 成功态的内容。给函数则直接拿到 `data`（`QueryState` 已保证它不是 `undefined`），
   * 页面里就少一层 `data!` 与非空断言。
   */
  children: ReactNode | ((data: T) => ReactNode);
}

/**
 * 表单/详情类页面的三态包装：加载中→占位，加载失败→错误 + 重试，成功→children。
 *
 * 两点口径：
 * - 拿到过数据之后再刷新失败，渲染的是 children（旧数据比错误页有用），上方补一条
 *   warning 说明它可能不是最新的；只有"手上什么都没有"才整页换成错误态。
 * - 别传 `enabled: false` 的查询：它永远既非 error 也拿不到 data，会卡在占位上。
 */
export default function QueryState<T>({ query, loading, children, notStarted }: QueryStateProps<T>) {
  const noData = query.isPending || query.data === undefined;
  if (query.isError && noData) return <QueryError query={query} />;
  // 没开始 ≠ 正在加载:骨架屏在这儿会一直转,而原因(没有可用凭据)只有顶栏那条提示说过一次
  if (noData && query.fetchStatus === "idle") {
    return (
      <>
        {notStarted ?? (
          <Alert
            type="info"
            showIcon
            title="还没开始读"
            description="这一页要读配置,先在右上角填一个 server.admin 里的凭据。"
          />
        )}
      </>
    );
  }
  if (noData) return <>{loading ?? <Skeleton active paragraph={{ rows: 6 }} />}</>;
  if (query.isError) {
    return (
      <>
        <QueryError
          query={query}
          type="warning"
          title="刷新失败"
          impact="下面是上一次成功加载的内容，可能不是最新的。"
          style={{ marginBottom: 16 }}
        />
        {children}
      </>
    );
  }
  return <>{typeof children === "function" ? children(query.data as T) : children}</>;
}
