import { useState } from "react";
import { Alert, Button, Modal, Typography } from "antd";
import SiteEditorCore from "./SiteEditorCore";
import type { SiteRow } from "../api/types";

/**
 * 站点列表里「编辑」开的那个弹窗:改的就是文件里那一条的几行,和「配置」那一屏同一份内核
 * (`SiteEditorCore`),只是不用离开列表。
 *
 * 为什么两个入口共用一份实现:校验、diff、412 的两条出路、备注这些规则一处改了就得两处一起变。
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
      title={site ? `编辑站点「${site.name}」` : "编辑站点"}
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
            description="改名、删条目、动别的东西请用「配置」那一屏或直接改整份文件;这个弹窗只替换这一条。"
          />
          <SiteEditorCore name={site.name} rows={14} onDirtyChange={setDirty} />
        </>
      ) : null}
    </Modal>
  );
}
