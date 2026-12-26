import { useEffect, useRef, useState } from "react";
import { Alert, App, Button, Form, Input, Modal, Select, Space, Typography } from "antd";
import { useQueryClient } from "@tanstack/react-query";
import { checkConfig, getConfig, getSite, putConfig, etagOf } from "../api/orbweb";
import { errorsOf, isConflict } from "../api/http";
import type { SiteRow } from "../api/types";
import { copyBlock, copyInto, reindent, sitesItemIndent } from "../copySite";
import ErrorList from "./ErrorList";
import NoteInput from "./NoteInput";
import { useStatus } from "../hooks/useStatus";

interface FormValues {
  name: string;
  /** 空 = 沿用原条目写的那些 Host。删掉 Host 是「变成兜底站点」,那是编辑页里 deliberate 的事,
   *  不该是「把框清空」的副作用 */
  serverNames: string[];
}

/** 412 那句话是单条提示,不该排成「校验未通过」的列表 */
const isConflictText = (errors: string[]): boolean =>
  errors.length === 1 && errors[0].includes("If-Match");

/**
 * 复制一个站点。
 *
 * 存在的理由:第二个环境、第二个域名、给 `/api` 单开一条站点 —— 它们的差别往往只有名字和 Host,
 * 而 `sites:` 里那一条可能有十几行(`locations`、`cache:`、`access:`、限速)。没有复制就得整块手抄,
 * 手抄就会漏掉夹在中间的 `try_files`。
 *
 * 副本是**原文的复印件**:`GET /sites/{name}` 给的就是文件里的那几行,注释与写法都跟着走,只换
 * `name:`(Host 填了才换)。写回去走的是与「新建站点」同一条读-改-写:`GET /config` → 插一块 →
 * `POST /check` → `PUT /config`(带 `X-Orbweb-Stage: 1`,理由见 `NewSiteModal`)。
 *
 * 原条目可能在 `include` 的分片里,而 `PUT /config` 只写入口文件 —— 副本因此落在入口文件,块要按
 * 入口文件里 `sites:` 的条目缩进对齐,弹窗里把这件事说出来。
 */
export default function CopySiteModal({
  open,
  site,
  existing,
  onClose,
  onEdit,
}: {
  open: boolean;
  site: SiteRow | null;
  /** 文件里已有的站点名,用来先拦一道重名(真正的重复由 `POST /check` 说) */
  existing: string[];
  onClose: () => void;
  /** 「去编辑这一条」:列表页拿它打开表单弹窗(路由表里没有「整屏的站点编辑」那一屏了) */
  onEdit: (name: string) => void;
}) {
  const { notification } = App.useApp();
  const client = useQueryClient();
  // 「为什么改」:跟着这次写入走 `X-Orbweb-Note`,只进审计与日志
  const [note, setNote] = useState("");
  const status = useStatus();
  const [form] = Form.useForm<FormValues>();
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  /** 原条目在文件里的那几行、它来自哪个文件,以及要写进去的那份入口文件 */
  const [read, setRead] = useState<{ block: string; from: string; config: string } | null>(null);
  const watched = Form.useWatch([], form) as FormValues | undefined;

  const name = watched?.name ?? "";
  const hosts = watched?.serverNames ?? [];
  const original = site?.server_names ?? [];
  // 没填就是沿用;填得跟原来一样也算沿用 —— 两种情况都得警告 Host 撞车
  const sameHosts = hosts.length === 0 || hosts.join(",") === original.join(",");
  const duplicate = name !== "" && existing.includes(name);
  const target = status.data?.config ?? "";

  // 已有的名字要在 effect 里读,但不能进依赖:`existing` 是列表页每次渲染现算的数组,而站点列表每
  // 5 秒轮询一次 —— 进了依赖就是「每 5 秒把用户正在填的表单洗一遍」(实测:Host 填好等一轮轮询就没了)。
  const existingRef = useRef(existing);
  existingRef.current = existing;
  const source = site?.name ?? "";

  useEffect(() => {
    if (!open || !source) return;
    let live = true;
    setErrors([]);
    setRead(null);
    const taken = existingRef.current;
    form.setFieldsValue({
      name: taken.includes(`${source}-copy`) ? "" : `${source}-copy`,
      serverNames: [],
    });
    void Promise.all([getSite(source), getConfig()])
      .then(([entry, config]) => {
        if (live) setRead({ block: entry.text, from: entry.file ?? "", config: config.text });
      })
      .catch((error: unknown) => {
        if (live) setErrors([error instanceof Error ? error.message : String(error)]);
      });
    return () => {
      live = false;
    };
  }, [open, source, form]);

  // 预览与提交算的是同一个东西,连缩进都是:看到的这几行就是写下去的这几行
  let preview = "";
  let previewError = "";
  if (read && name) {
    try {
      preview = reindent(
        copyBlock(read.block, { name, serverNames: hosts }),
        sitesItemIndent(read.config),
      );
    } catch (error) {
      previewError = error instanceof Error ? error.message : String(error);
    }
  }

  const submit = async () => {
    const values = await form.validateFields();
    if (!read) {
      setErrors(["还没读到原条目在文件里的那几行,稍等一下再点"]);
      return;
    }
    const copy = { name: values.name, serverNames: values.serverNames ?? [] };
    setBusy(true);
    setErrors([]);
    try {
      // 版本号取当下的:弹窗打开之后别人也可能写过,所以重新读一次再写
      const config = await getConfig();
      const candidate = copyInto(config.text, read.block, copy);
      await checkConfig(candidate);
      const result = await putConfig(candidate, config.etag ?? etagOf(status.data?.version ?? 0), {
        stage: true,
        note,
      });
      // 复制出来的副本几乎总要再改一改(Host、路径、后端),所以「下一步」做成按钮留在屏幕上,
      // 而不是三秒就消失的 toast
      const pendingUpgrade = result.applied === false;
      notification.success({
        message: `已复制出站点「${copy.name}」`,
        description: (
          <Space direction="vertical" size={8}>
            <div>
              {pendingUpgrade
                ? "写进文件了;文件里还有等 `orbweb run --upgrade` 的改动,这条要一起等它生效。"
                : sameHosts
                  ? "Host 还是原来那些:同一个监听口上,先定义的那条站点说话,这个副本现在接不到流量。"
                  : "Host 换过了,现在就能用它打到这个副本。"}
            </div>
            <Button
              size="small"
              type="primary"
              onClick={() => {
                // 点完这条通知就该让路:它还挂着的时候新开的弹窗像被压在下面
                notification.destroy(`copy-site-${copy.name}`);
                onEdit(copy.name);
              }}
            >
              去编辑这一条
            </Button>
          </Space>
        ),
        duration: false,
        key: `copy-site-${copy.name}`,
      });
      await client.invalidateQueries({ queryKey: ["sites"] });
      await client.invalidateQueries({ queryKey: ["status"] });
      setNote("");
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
      title={site ? `复制站点「${site.name}」` : "复制站点"}
      onCancel={onClose}
      onOk={() => void submit()}
      okText="校验并创建副本"
      confirmLoading={busy}
      okButtonProps={{ disabled: !read || duplicate || previewError !== "" }}
      width={640}
    >
      <Alert
        type="info"
        showIcon
        style={{ marginBottom: 12 }}
        title="副本是原文的复印件"
        description={
          <span>
            夹在中间的注释与 `locations`、`cache`、`access` 都跟着过来,只换名字(Host 填了才换)。
            副本写进 <Typography.Text code>{target || "入口文件"}</Typography.Text>;
            {read && read.from !== target ? (
              <>
                原来那条在 <Typography.Text code>{read.from}</Typography.Text>,它一个字不动。
              </>
            ) : (
              <>原来那条一个字不动。</>
            )}
          </span>
        }
      />
      <Form form={form} layout="vertical" initialValues={{ serverNames: [] }}>
        <Form.Item
          name="name"
          label="副本的名字"
          rules={[
            { required: true, message: "得有个名字" },
            { pattern: /^[A-Za-z0-9][A-Za-z0-9._-]*$/, message: "字母数字开头,中间可用 . _ -" },
          ]}
          validateStatus={duplicate ? "error" : undefined}
          help={duplicate ? `已经有一个叫「${name}」的站点了,换个名字` : undefined}
          extra="文件里 `sites[].name` 必须唯一,重复会被校验挡下(`duplicate site`)"
        >
          <Input autoFocus />
        </Form.Item>
        <Form.Item
          name="serverNames"
          label="Host"
          extra={
            original.length > 0
              ? `留空就是沿用原来那些(${original.join("、")})。同一个监听口上两条站点撞同一个 Host 不报错,是先定义的那条说话。`
              : "留空就是沿用原来那条的写法。"
          }
        >
          <Select mode="tags" placeholder={original.join(" ") || "shop.test"} open={false} />
        </Form.Item>
      </Form>
      {!previewError && sameHosts ? (
        <Alert
          type="warning"
          showIcon
          style={{ marginBottom: 12 }}
          title="Host 和原站点一样"
          description="副本接不到流量:同一个监听口上,先定义的那条站点说话。要么现在改,要么建好之后去编辑页改。"
        />
      ) : null}
      {preview ? (
        <>
          <Typography.Text type="secondary">
            将写入 {target || "入口文件"} 的 `sites:` 末尾的这几行(缩进跟着那个文件):
          </Typography.Text>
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
      {previewError ? <Alert type="warning" showIcon title={previewError} /> : null}
      <div style={{ marginTop: 8, maxWidth: 360 }}>
        <NoteInput value={note} onChange={setNote} onEnter={() => void submit()} />
      </div>
      {errors.length ? (
        <div style={{ marginTop: 8 }}>
          {isConflictText(errors) ? (
            <Alert type="warning" showIcon title={errors[0]} />
          ) : (
            <ErrorList errors={errors} title="没建起来" />
          )}
        </div>
      ) : null}
    </Modal>
  );
}
