import { useState } from "react";
import { Alert, Button, Modal, Typography } from "antd";
import SiteEditorCore from "./SiteEditorCore";
import type { SiteRow } from "../api/types";

/**
 * 站点列表里「配置」开的那个弹窗:直接改文件里那一条的几行 YAML。
 *
 * 与「编辑」(表单弹窗)的分工:表单只会填得出 Host、监听口、前缀与「这一条回什么」,这里管它
 * 表达不了的东西 —— `cache:`、`try_files`、`access:`、限速,以及改名。改的是同一份文件的同一块,
 * 两边都走 `SiteEditorCore` 那套校验 / diff / 412 / 备注,规则只有一份。
 *
 * 关掉时如果还有没写的改动,按钮就写「丢弃并关闭」—— 敲进去的 YAML 不该在一次随手关闭里没了。
 */
export default function SiteEditModal({ site, onClose }: { site: SiteRow | null; onClose: () => void }) {
  const [dirty, setDirty] = useState(false);
  const close = () => {
    setDirty(false);
    onClose();
  };
  return (
    <Modal
      open={site !== null}
      title={site ? `配置站点「${site.name}」` : "配置站点"}
      onCancel={close}
      width={900}
      style={{ maxWidth: "94vw", top: 32 }}
      footer={
        <Button danger={dirty} onClick={close}>
          {dirty ? "丢弃并关闭" : "关闭"}
        </Button>
      }
    >
      {site ? (
        <>
          <Alert
            style={{ marginBottom: 12 }}
            type="info"
            showIcon
            title={
              <>
                改的是 <Typography.Text code>{site.file}</Typography.Text> 里{" "}
                <Typography.Text code>{site.name}</Typography.Text> 的那几行:注释与键顺序原样留着,校验通过才写,写完立刻生效、
                不用重启。
              </>
            }
            description="表单里没有的键(`cache:`、`try_files`、`access:`、限速)与改名都在这里;要按表单填就点「编辑」。这个弹窗只替换这一条,别的一个字不动。"
          />
          <SiteEditorCore name={site.name} onDirtyChange={setDirty} />
        </>
      ) : null}
    </Modal>
  );
}
