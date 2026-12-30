import { useState } from "react";
import { Alert, App, Button, Checkbox, Form, Input, Modal, Radio, Select, Space, Typography } from "antd";
import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "react-router";
import { checkConfig, etagOf, getConfig, putConfig } from "../api/orbweb";
import { errorsOf, isConflict } from "../api/http";
import { appendSite, hasTlsListener, siteBlock, type NewSite } from "../newSite";
import { listenerOption } from "../listeners";
import type { AiShape, Serves } from "../siteForm";
import AiProxyFields from "./AiProxyFields";
import ErrorList from "./ErrorList";
import NoteInput from "./NoteInput";
import { useStatus } from "../hooks/useStatus";

interface FormValues {
  name: string;
  serverNames: string[];
  listen: string[];
  /** 前缀,不含前导 `/`(`Input` 的 `addonBefore` 已经把 `/` 摆在框外了);空 = 整站 */
  path: string;
  serves: Serves;
  upstream?: string;
  root?: string;
  /** `serves === "ai"` 时的三个键(嵌套成 `ai.baseUrl` 那种名字路径) */
  ai?: AiShape;
}

/**
 * 表单 → 要写进文件的那一块。预览与提交走同一个函数,所以「看到的这几行」就是「写下去的这几行」。
 */
const toSite = (values: Partial<FormValues>): NewSite => ({
  name: values.name ?? "",
  serverNames: values.serverNames ?? [],
  listen: values.listen ?? [],
  path: values.path,
  upstream: values.serves === "upstream" ? values.upstream || undefined : undefined,
  root: values.serves === "root" ? values.root?.trim() || undefined : undefined,
  ai: values.serves === "ai" ? values.ai : undefined,
});

/**
 * 新建站点。
 *
 * 后端没有 `POST /sites`:新建与改名都只能是「读整份入口文件 → 插一块 → `PUT /config`」
 * (docs/07-admin-api.md)。这个弹窗把那条路走完,并且**先 `POST /check` 再写** —— 表单看着合理的
 * 站点,插进去可能引用了不存在的 upstream 或 listener,那种错误在整份配置里才看得见。
 *
 * 版本号取**当下**的:弹窗打开后别人也可能写过,所以确定时重新 `GET /config` 拿 ETag,而不是用
 * 打开时缓存的那一份。412 就把后端的句子原样贴在弹窗里,让用户决定是重开还是去配置页。
 *
 * 表单能填的就三样:挂哪些监听口(HTTPS 口标出来了,勾一下一并挂上)、location 的前缀、这一条拿什么
 * 回(后端 / 静态目录 / 先回 404)。再往下的东西 —— `try_files`、`cache:`、`access:`、限速 —— 是
 * 站点编辑页的活,这里塞进去只会让一个「先建起来」的动作变成填表。
 */
export default function NewSiteModal({
  open,
  onClose,
  onEdit,
}: {
  open: boolean;
  onClose: () => void;
  /** 「去编辑这一条」:列表页拿它打开表单弹窗(路由表里没有「整屏的站点编辑」那一屏了) */
  onEdit: (name: string) => void;
}) {
  const { notification } = App.useApp();
  const client = useQueryClient();
  const navigate = useNavigate();
  // 「为什么改」:跟着这次写入走 `X-Orbweb-Note`,只进审计与日志
  const [note, setNote] = useState("");
  const status = useStatus();
  const [form] = Form.useForm<FormValues>();
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const watched = Form.useWatch([], form) as FormValues | undefined;

  const preview = watched?.name ? siteBlock(toSite(watched)) : "";

  // 「同时挂 HTTPS」不是第三个独立的选中项:它就是这个站点的 `listen` 里有没有那些 TLS 口。
  // 所以它是从 `listen` 算出来的,勾选框与监听口多选框永远不会互相打脸。
  const listeners = status.data?.listeners ?? [];
  const tlsIds = listeners.filter((row) => row.tls).map((row) => row.listen);
  const chosen = watched?.listen ?? [];
  const onHttps = tlsIds.length > 0 && tlsIds.every((id) => chosen.includes(id));
  const serves = watched?.serves ?? "upstream";
  const toggleHttps = (on: boolean) => {
    const plain = ((form.getFieldValue("listen") as string[] | undefined) ?? []).filter(
      (id) => !tlsIds.includes(id),
    );
    form.setFieldValue("listen", on ? [...plain, ...tlsIds] : plain);
  };

  const submit = async () => {
    const values = await form.validateFields();
    const site: NewSite = toSite(values);
    setBusy(true);
    setErrors([]);
    try {
      const config = await getConfig();
      const candidate = appendSite(config.text, site);
      await checkConfig(candidate);
      // 带 stage:文件里可能正躺着一个等 重启 的新后端(后端页建的),那时"应用"必然被拒,
      // 不带这个头就变成「你建不了站点,因为别人建了个后端没重启」。写进去是对的,生效一起等重启。
      const result = await putConfig(candidate, config.etag ?? etagOf(status.data?.version ?? 0), {
        stage: true,
        note,
      });
      // 建完不是终点:下一步要么是证书(挂了 TLS 口却没证可握,是「建完了但 https 打不开」最常见的
      // 样子),要么是补 location/upstream。所以这一步做成按钮留在屏幕上 —— toast 三秒就没了,而
      // 「还差一步」这件事不该在你读完之前就消失。
      const pendingUpgrade = result.applied === false;
      const needsCert = !pendingUpgrade && hasTlsListener(listeners, site.listen);
      notification.success({
        message: `已新建站点「${site.name}」`,
        description: (
          <Space direction="vertical" size={8}>
            <div>
              {pendingUpgrade
                ? "写进文件了;文件里还有等升级或重启服务的改动,这条要一起等它生效。"
                : needsCert
                  ? "挂在 HTTPS 监听口上,但这个 Host 还没有证书 —— 现在用 https 打它会握手失败。"
                  : `在 ${site.listen.join("、") || "(没选监听口)"} 上,现在就能用。`}
            </div>
            <Space size={8}>
              <Button
                size="small"
                type="primary"
                onClick={() => {
                  // 点完这条通知就该让路:它还挂着的时候新开的弹窗像被压在下面
                  notification.destroy(`new-site-${site.name}`);
                  onEdit(site.name);
                }}
              >
                去编辑这一条
              </Button>
              {needsCert ? (
                <Button size="small" onClick={() => navigate("/certs")}>
                  去签发证书
                </Button>
              ) : null}
            </Space>
          </Space>
        ),
        // 不自己消失:它带着要点的按钮;读完点一下关掉,或者点按钮走掉
        duration: false,
        key: `new-site-${site.name}`,
      });
      await client.invalidateQueries({ queryKey: ["sites"] });
      await client.invalidateQueries({ queryKey: ["status"] });
      setNote("");
      form.resetFields();
      onClose();
    } catch (error) {
      const list = errorsOf(error);
      if (list) setErrors(list);
      else if (isConflict(error))
        setErrors([`${error.message} 打开弹窗后的改动已经不在你眼前了,关掉重开一次。`]);
      else setErrors([error instanceof Error ? error.message : String(error)]);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open={open}
      title="新建站点"
      onCancel={onClose}
      onOk={() => void submit()}
      okText="校验并创建"
      confirmLoading={busy}
      width={640}
    >
      <Form
        form={form}
        layout="vertical"
        initialValues={{ listen: [], serverNames: [], path: "", serves: "upstream" as Serves }}
      >
        <Form.Item
          name="name"
          label="站点名"
          extra="配置文件里 `sites[].name`,审计与 `/sites/{name}` 都用它指代这个站点"
          rules={[
            { required: true, message: "得有个名字" },
            { pattern: /^[A-Za-z0-9][A-Za-z0-9._-]*$/, message: "字母数字开头,中间可用 . _ -" },
          ]}
        >
          <Input placeholder="shop" autoFocus />
        </Form.Item>
        <Form.Item
          name="serverNames"
          label="Host"
          extra="回车确认每一个;留空就是只按监听口默认站点匹配"
          rules={[{ required: true, message: "至少要一个 Host" }]}
        >
          <Select mode="tags" placeholder="shop.test" open={false} suffixIcon={null} />
        </Form.Item>
        <Form.Item
          name="listen"
          label="监听口"
          extra="选项末尾那个「N 线程」是这个口现在有几个 worker 线程,只读 —— 要给它单独点名去监听口页,那是结构性改动,写完要升级或重启服务"
          rules={[{ required: true, message: "要挂在哪个监听口上" }]}
        >
          <Select
            mode="multiple"
            placeholder="web"
            options={listeners.map((listener) => ({
              value: listener.listen,
              // 哪个口是 HTTPS、这个口有几个 worker 线程都只能问 `/status`:名字里带不带 `tls` 是写
              // 配置的人的口味,不是事实;线程数页面自己算不出来(摊法是后端 `Config::worker_shares`)
              label: listenerOption(listener),
            }))}
          />
        </Form.Item>
        <Form.Item>
          <Checkbox checked={onHttps} disabled={tlsIds.length === 0} onChange={(e) => toggleHttps(e.target.checked)}>
            同时挂 HTTPS
          </Checkbox>
          <Typography.Text type="secondary" style={{ display: "block", fontSize: 12.5 }}>
            {tlsIds.length > 0
              ? `这个实例的 TLS 监听口:${tlsIds.join("、")}。https 还要一张这个 Host 的证书,建好去证书页点「签发」。`
              : "这个实例没有配 TLS 监听口(入口文件里 `listen[].tls`),所以勾不了 https —— 要先加一个 TLS 口。"}
          </Typography.Text>
        </Form.Item>
        <Form.Item name="path" label="路径前缀" extra="留空就是整站(`/`);填 `api` 就是只管 `/api` 这一段,其余路径另建一条。">
          <Input addonBefore="/" placeholder="api" autoComplete="off" />
        </Form.Item>
        <Form.Item name="serves" label="这个站点回什么">
          <Radio.Group
            optionType="button"
            options={[
              { value: "upstream", label: "转发给后端" },
              { value: "root", label: "静态目录" },
              { value: "ai", label: "AI 网关" },
              { value: "none", label: "先回 404" },
            ]}
          />
        </Form.Item>
        {serves === "upstream" ? (
          <Form.Item
            name="upstream"
            label="后端"
            extra="下拉是空的?去「后端」页点「新建后端」—— 一个后端是一个独立服务,新写的要升级或重启服务之后才会出现在这里。"
          >
            <Select
              allowClear
              placeholder="(还没有后端)"
              options={[...new Set((status.data?.upstreams ?? []).map((row) => row.name))].map(
                (name) => ({ value: name, label: name }),
              )}
            />
          </Form.Item>
        ) : null}
        {serves === "root" ? (
          <Form.Item
            name="root"
            label="静态目录"
            rules={[{ required: true, message: "要给个目录" }]}
            extra="相对路径按入口文件所在目录解析,目录里要有 `index.html`(那是默认的 `index`)。`root` 把整条路径接在目录后面(nginx 同义):前缀填了 `site` 就是找 `<目录>/site/…`,要前缀被去掉,建好之后把 `root:` 换成 `alias:`。"
          >
            <Input placeholder="/var/www/shop" autoComplete="off" />
          </Form.Item>
        ) : null}
        {serves === "ai" ? <AiProxyFields /> : null}
        {serves === "none" ? (
          <Alert
            type="info"
            showIcon
            title="这条 location 先挂一个 `return: 404`,建好之后在站点编辑页把它换成后端或静态目录。"
            style={{ marginBottom: 16 }}
          />
        ) : null}
      </Form>
      {preview ? (
        <>
          <Typography.Text type="secondary">将写入入口文件的这几行:</Typography.Text>
          <pre
            style={{
              background: "rgba(127,127,127,0.08)",
              padding: 8,
              borderRadius: 4,
              fontSize: 12.5,
              margin: "4px 0 12px",
            }}
          >
            {preview}
          </pre>
        </>
      ) : null}
      <div style={{ marginBottom: 8, maxWidth: 360 }}>
        <NoteInput value={note} onChange={setNote} onEnter={() => void submit()} />
      </div>
      {errors.length ? (
        <div style={{ marginBottom: 8 }}>
          {isConflictText(errors) ? (
            <Alert type="warning" showIcon title={errors[0]} />
          ) : (
            <ErrorList errors={errors} title="候选配置没过校验,文件没动" />
          )}
        </div>
      ) : null}
    </Modal>
  );
}

/** 412 那句话是单条提示,不该排成「校验未通过」的列表 */
const isConflictText = (errors: string[]): boolean => errors.length === 1 && errors[0].includes("If-Match");
