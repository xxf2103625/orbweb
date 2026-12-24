import { useState } from "react";
import { Alert, App, Form, Input, Modal, Select, Typography } from "antd";
import { useQueryClient } from "@tanstack/react-query";
import { checkConfig, etagOf, getConfig, putConfig } from "../api/orbweb";
import { errorsOf, isConflict } from "../api/http";
import { appendSite, siteBlock, type NewSite } from "../newSite";
import ErrorList from "./ErrorList";
import { useStatus } from "../hooks/useStatus";

/**
 * 新建站点。
 *
 * 后端没有 `POST /sites`:新建与改名都只能是「读整份入口文件 → 插一块 → `PUT /config`」
 * (docs/07-admin-api.md)。这个弹窗把那条路走完,并且**先 `POST /check` 再写** —— 表单看着合理的
 * 站点,插进去可能引用了不存在的 upstream 或 listener,那种错误在整份配置里才看得见。
 *
 * 版本号取**当下**的:弹窗打开后别人也可能写过,所以确定时重新 `GET /config` 拿 ETag,而不是用
 * 打开时缓存的那一份。412 就把后端的句子原样贴在弹窗里,让用户决定是重开还是去配置页。
 */
interface FormValues {
  name: string;
  serverNames: string[];
  listen: string[];
  upstream?: string;
}

export default function NewSiteModal({ open, onClose }: { open: boolean; onClose: () => void }) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const status = useStatus();
  const [form] = Form.useForm<FormValues>();
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const watched = Form.useWatch([], form) as FormValues | undefined;

  const preview = watched?.name
    ? siteBlock({
        name: watched.name,
        serverNames: watched.serverNames ?? [],
        listen: watched.listen ?? [],
        upstream: watched.upstream || undefined,
      })
    : "";

  const submit = async () => {
    const values = await form.validateFields();
    const site: NewSite = {
      name: values.name,
      serverNames: values.serverNames ?? [],
      listen: values.listen ?? [],
      upstream: values.upstream || undefined,
    };
    setBusy(true);
    setErrors([]);
    try {
      const config = await getConfig();
      const candidate = appendSite(config.text, site);
      await checkConfig(candidate);
      await putConfig(candidate, config.etag ?? etagOf(status.data?.version ?? 0));
      message.success(`已新建站点「${site.name}」`);
      await client.invalidateQueries({ queryKey: ["sites"] });
      await client.invalidateQueries({ queryKey: ["status"] });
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
      <Form form={form} layout="vertical" initialValues={{ listen: [], serverNames: [] }}>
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
          rules={[{ required: true, message: "要挂在哪个监听口上" }]}
        >
          <Select
            mode="multiple"
            placeholder="web"
            options={(status.data?.listeners ?? []).map((listener) => ({
              value: listener.listen,
              label: listener.listen,
            }))}
          />
        </Form.Item>
        <Form.Item name="upstream" label="后端" extra="留空则 `location /` 先回 404,建好再补">
          <Select
            allowClear
            placeholder="(先不接后端)"
            options={[...new Set((status.data?.upstreams ?? []).map((row) => row.name))].map(
              (name) => ({ value: name, label: name }),
            )}
          />
        </Form.Item>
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
