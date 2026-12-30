import { Alert, Form, Input } from "antd";

/**
 * AI 网关那三个键,「新建站点」与「站点编辑」两处共用 —— 写进文件的块因此只有一种形状。
 *
 * 表单里只有**环境变量名**,没有密钥:配置文件里存的就是变量名,值在 orbweb 进程的环境里,
 * 启动时读一次(`docs/03` 的 `locations[].ai_proxy`)。所以这里也不做「测一下密钥对不对」。
 */
export default function AiProxyFields() {
  return (
    <>
      <Form.Item
        name={["ai", "baseUrl"]}
        label="上游网关地址"
        rules={[{ required: true, message: "要给 base_url,形如 https://api.example.com/v1" }]}
        extra="形如 `https://<域名>/<前缀>`:主机必须是域名(要验证书);命中的本地前缀会被换成这里的路径前缀,query 原样。"
      >
        <Input placeholder="https://api.example.com/v1" autoComplete="off" />
      </Form.Item>
      <Form.Item
        name={["ai", "upstreamKeyEnv"]}
        label="上游凭据的环境变量"
        extra="留空 = 把客户端那一份原样发上去(透传);填了就用它替换客户端那一份,上游日志里不会留下客户的密钥。"
      >
        <Input placeholder="AI_UPSTREAM_KEY" autoComplete="off" />
      </Form.Item>
      <Form.Item
        name={["ai", "clientKeyEnv"]}
        label="客户端密钥的环境变量"
        extra="留空 = 谁连上都能用这个入口;填了才要求客户端带 `Authorization: Bearer <该变量的值>`,不对就 401,上游一个字节都收不到。"
      >
        <Input placeholder="AI_CLIENT_KEY" autoComplete="off" />
      </Form.Item>
      <Alert
        type="warning"
        showIcon
        style={{ marginBottom: 16 }}
        title="这两个变量名指向的值要在 orbweb 进程的环境里,启动时读一次;改 base_url 的主机或挪 location 的顺序要正常重启(热加载不接受新的内部上游名)。"
      />
    </>
  );
}
