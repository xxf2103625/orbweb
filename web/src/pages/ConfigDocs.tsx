import { useMemo, useRef, useState } from "react";
import { Card, Input, Space, Tag, Typography, theme as antdTheme } from "antd";
import { useQuery } from "@tanstack/react-query";
import { getConfigDocs } from "../api/orbweb";
import QueryState from "../components/QueryState";
import { useAtLeast } from "../hooks/useAtLeast";
import {
  clipCheck,
  effectTone,
  flatten,
  inlineSegments,
  kilo,
  plain,
  searchFields,
  sectionAnchorId,
} from "../configDocs";
import type { ConfigDocPage, ConfigField, ConfigFieldGroup, DocBlock, DocSection } from "../api/types";

const MONO = 'ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, "Liberation Mono", monospace';

/** 高亮停留多久:够看清跳到了哪一行,又不至于留成永久的花脸 */
const HIGHLIGHT_MS = 2600;

/** 一句话里的 `代码`、**粗体**、链接 */
function Inline({ text }: { text: string }) {
  const { token } = antdTheme.useToken();
  return (
    <>
      {inlineSegments(text).map((s, i) => {
        switch (s.t) {
          case "code":
            return (
              <code
                key={i}
                style={{
                  fontFamily: MONO,
                  fontSize: "0.92em",
                  padding: "0 4px",
                  borderRadius: token.borderRadiusSM,
                  background: token.colorFillTertiary,
                }}
              >
                {s.v}
              </code>
            );
          case "strong":
            return (
              <strong key={i} style={{ fontWeight: token.fontWeightStrong }}>
                {s.v}
              </strong>
            );
          case "link":
            return (
              <a key={i} href={s.href} target={s.href.startsWith("#") ? undefined : "_blank"} rel="noreferrer">
                {s.v}
              </a>
            );
          default:
            return <span key={i}>{s.v}</span>;
        }
      })}
    </>
  );
}

/** 指南里的表格(生效方式、值的写法那两张)。 */
function DocTable({ headers, rows }: { headers: string[]; rows: string[][] }) {
  const { token } = antdTheme.useToken();
  return (
    <div style={{ overflowX: "auto", margin: "8px 0 14px" }}>
      <table style={{ borderCollapse: "collapse", width: "100%", fontSize: token.fontSizeSM }}>
        <thead>
          <tr>
            {headers.map((h, i) => (
              <th
                key={i}
                style={{
                  textAlign: "left",
                  verticalAlign: "bottom",
                  padding: "6px 8px",
                  whiteSpace: "nowrap",
                  borderBottom: `2px solid ${token.colorBorderSecondary}`,
                  color: token.colorTextSecondary,
                  fontWeight: token.fontWeightStrong,
                }}
              >
                <Inline text={h} />
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, r) => (
            <tr key={r}>
              {row.map((value, c) => (
                <td
                  key={c}
                  style={{
                    padding: "6px 8px",
                    verticalAlign: "top",
                    borderBottom: `1px solid ${token.colorBorderSecondary}`,
                    fontWeight: c === 0 ? token.fontWeightStrong : 400,
                  }}
                >
                  <Inline text={value} />
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function BlockView({ block }: { block: DocBlock }) {
  const { token } = antdTheme.useToken();
  switch (block.kind) {
    case "paragraph":
      return (
        <Typography.Paragraph style={{ margin: "6px 0", lineHeight: 1.75 }}>
          <Inline text={block.text} />
        </Typography.Paragraph>
      );
    case "list":
      return (
        <ul style={{ margin: "6px 0 10px", paddingLeft: 20, lineHeight: 1.75 }}>
          {block.items.map((it, i) => (
            <li key={i}>
              <Inline text={it} />
            </li>
          ))}
        </ul>
      );
    case "code":
      return (
        <pre
          style={{
            fontFamily: MONO,
            fontSize: token.fontSizeSM,
            lineHeight: 1.6,
            padding: "10px 12px",
            margin: "8px 0 14px",
            overflowX: "auto",
            background: token.colorFillQuaternary,
            border: `1px solid ${token.colorBorderSecondary}`,
            borderRadius: token.borderRadius,
          }}
        >
          {block.text}
        </pre>
      );
    case "table":
      return <DocTable headers={block.headers} rows={block.rows} />;
  }
}

/** 指南的一个小节。`##` 与 `###` 两档字号,开头那段没有标题就直接排正文。 */
function GuideSection({ section }: { section: DocSection }) {
  return (
    <section id={sectionAnchorId(section.id)} style={{ scrollMarginTop: 88 }}>
      {section.title ? (
        section.level <= 2 ? (
          <Typography.Title level={4} style={{ margin: "20px 0 6px" }}>
            <Inline text={section.title} />
          </Typography.Title>
        ) : (
          <Typography.Title level={5} style={{ margin: "16px 0 4px" }}>
            <Inline text={section.title} />
          </Typography.Title>
        )
      ) : null}
      {section.blocks.map((b, i) => (
        <BlockView key={i} block={b} />
      ))}
    </section>
  );
}

/**
 * 一个分组的字段表:键 / 类型 / 默认 / 取值 / 生效方式。
 *
 * 没有用 antd 的 `Table`:一次要渲染三十来张表,组件表要付的体积与运行时都不划算,
 * 而这里既不需要排序也不需要分页。行 id 用后端算好的 `anchor`,左栏点一条就落在那一行。
 */
function FieldTable({
  group,
  activeRow,
  open,
  toggle,
}: {
  group: ConfigFieldGroup;
  activeRow: string | null;
  open: Record<string, boolean>;
  toggle: (anchor: string) => void;
}) {
  const { token } = antdTheme.useToken();
  return (
    <section id={sectionAnchorId(group.id)} style={{ scrollMarginTop: 88 }}>
      <Typography.Title level={5} style={{ margin: "18px 0 4px" }}>
        <Inline text={group.title} />
      </Typography.Title>
      <div style={{ overflowX: "auto" }}>
        <table
          style={{
            borderCollapse: "collapse",
            width: "100%",
            tableLayout: "fixed",
            fontSize: token.fontSizeSM,
          }}
        >
          {/* 固定列宽:取值那一列最长,不给宽就会把最后一列挤出屏幕 */}
          <colgroup>
            <col style={{ width: "17%" }} />
            <col style={{ width: "9%" }} />
            <col style={{ width: "19%" }} />
            <col style={{ width: "39%" }} />
            <col style={{ width: "16%" }} />
          </colgroup>
          <thead>
            <tr>
              {["字段", "类型", "默认", "取值与校验", "生效方式"].map((h) => (
                <th
                  key={h}
                  style={{
                    textAlign: "left",
                    verticalAlign: "bottom",
                    padding: "6px 8px",
                    whiteSpace: "nowrap",
                    borderBottom: `2px solid ${token.colorBorderSecondary}`,
                    color: token.colorTextSecondary,
                    fontWeight: token.fontWeightStrong,
                  }}
                >
                  {h}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {group.rows.map((r) => {
              const hit = activeRow === r.anchor;
              return (
                <tr
                  key={r.anchor}
                  id={r.anchor}
                  style={{
                    background: hit ? token.colorPrimaryBg : "transparent",
                    transition: "background 240ms ease",
                    scrollMarginTop: 88,
                  }}
                >
                  <td style={cellStyle(token)}>
                    <code style={{ fontFamily: MONO, fontWeight: token.fontWeightStrong }}>{r.key}</code>
                  </td>
                  <td style={cellStyle(token)}>
                    <Inline text={r.kind} />
                  </td>
                  <td style={cellStyle(token)}>
                    <Inline text={r.default} />
                  </td>
                  <td style={cellStyle(token)}>
                    {(() => {
                      const { shown, rest } = clipCheck(r.check);
                      if (!rest || open[r.anchor]) {
                        return (
                          <>
                            <Inline text={r.check} />
                            {rest ? (
                              <a style={{ marginLeft: 6 }} onClick={() => toggle(r.anchor)}>
                                收起
                              </a>
                            ) : null}
                          </>
                        );
                      }
                      return (
                        <>
                          <Inline text={shown} />
                          <a style={{ marginLeft: 6 }} onClick={() => toggle(r.anchor)}>
                            展开
                          </a>
                        </>
                      );
                    })()}
                  </td>
                  <td style={cellStyle(token)}>
                    {r.effect ? <Tag color={effectTone(r.effect)}>{plain(r.effect)}</Tag> : null}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </section>
  );
}

function cellStyle(token: ReturnType<typeof antdTheme.useToken>["token"]) {
  return {
    padding: "6px 8px",
    verticalAlign: "top" as const,
    borderBottom: `1px solid ${token.colorBorderSecondary}`,
    wordBreak: "break-word" as const,
  };
}

/**
 * 配置说明页:怎么配、每个字段管什么、改了要不要重启。
 *
 * 内容不写在这里。上半是 `docs/17-config-guide.md`,下半的字段表是 `docs/03-config-reference.md`
 * 的表格按小节归并的结果(`src/configdocs.rs`),所以改文档就是改这一页。
 */
export default function ConfigDocs() {
  const query = useQuery({ queryKey: ["config-docs"], queryFn: getConfigDocs });
  const [term, setTerm] = useState("");
  const [activeRow, setActiveRow] = useState<string | null>(null);
  const [openCheck, setOpenCheck] = useState<Record<string, boolean>>({});
  const highlight = useRef<number | null>(null);
  const wide = useAtLeast("lg");
  const { token } = antdTheme.useToken();

  const rows = useMemo(() => (query.data ? flatten(query.data.groups) : []), [query.data]);
  const hits = useMemo(() => searchFields(rows, term), [rows, term]);

  const jump = (field: ConfigField) => {
    document.getElementById(field.anchor)?.scrollIntoView({ behavior: "smooth", block: "center" });
    setActiveRow(field.anchor);
    if (highlight.current !== null) window.clearTimeout(highlight.current);
    highlight.current = window.setTimeout(() => setActiveRow(null), HIGHLIGHT_MS);
  };

  const index = (
    <Card size="small" styles={{ body: { padding: 10 } }}>
      <Input.Search
        allowClear
        placeholder="搜字段,例如 cache max_ttl"
        value={term}
        onChange={(e) => setTerm(e.target.value)}
      />
      <div style={{ marginTop: 8, color: token.colorTextSecondary, fontSize: token.fontSizeSM }}>
        {term ? `命中 ${hits.length} / ${rows.length}` : `${rows.length} 个字段`}
      </div>
      <div
        style={{
          marginTop: 6,
          maxHeight: wide ? "calc(100vh - 320px)" : "40vh",
          overflowY: "auto",
        }}
      >
        {hits.length === 0 ? (
          <div style={{ padding: "10px 4px", color: token.colorTextSecondary }}>
            没有字段的说明含这些字,试试 `ttl`、`timeout`。
          </div>
        ) : (
          hits.map((r) => (
            <button
              key={r.anchor}
              type="button"
              onClick={() => jump(r)}
              style={{
                display: "block",
                width: "100%",
                textAlign: "left",
                background: "transparent",
                border: "none",
                borderBottom: `1px solid ${token.colorBorderSecondary}`,
                padding: "5px 4px",
                cursor: "pointer",
                color: token.colorText,
              }}
            >
              <div style={{ fontFamily: MONO, fontSize: token.fontSizeSM }}>{plain(r.path)}</div>
              {r.default ? (
                <div style={{ fontSize: token.fontSizeSM, color: token.colorTextSecondary }}>
                  默认 <Inline text={r.default} />
                </div>
              ) : null}
            </button>
          ))
        )}
      </div>
      <div style={{ marginTop: 8, fontSize: token.fontSizeSM }}>
        <a href="/docs/guide.md">指南原文</a>
        <span style={{ color: token.colorTextSecondary }}> · </span>
        <a href="/docs/config.md">
          完整参考({query.data?.reference_lines ?? 0} 行 {kilo(query.data?.reference_bytes ?? 0)})
        </a>
      </div>
    </Card>
  );

  return (
    <QueryState query={query}>
      {(data: ConfigDocPage) => (
        <div
          style={{
            display: "flex",
            gap: 12,
            alignItems: "flex-start",
            flexDirection: wide ? "row" : "column",
          }}
        >
          <div style={{ flex: wide ? "0 0 290px" : "1 1 auto", width: wide ? undefined : "100%" }}>
            {index}
          </div>
          <Card size="small" style={{ flex: "1 1 auto", minWidth: 0 }} styles={{ body: { padding: "4px 16px 20px" } }}>
            {data.guide.map((s) => (
              <GuideSection key={s.id} section={s} />
            ))}
            <section id={sectionAnchorId("example")} style={{ scrollMarginTop: 88 }}>
              <Typography.Title level={4} style={{ margin: "20px 0 6px" }}>
                完整实例
              </Typography.Title>
              <Typography.Paragraph style={{ margin: "6px 0" }}>
                <code style={{ fontFamily: MONO }}>{data.example_path}</code>
                :每个可配字段都出现一次,每行一句注释。
                <a href="/docs/config.example.yaml">下载这份</a>
              </Typography.Paragraph>
              <pre
                style={{
                  fontFamily: MONO,
                  fontSize: token.fontSizeSM,
                  lineHeight: 1.65,
                  padding: "12px 14px",
                  margin: "8px 0 14px",
                  overflowX: "auto",
                  background: token.colorFillQuaternary,
                  border: `1px solid ${token.colorBorderSecondary}`,
                  borderRadius: token.borderRadius,
                }}
              >
                {data.example}
              </pre>
            </section>
            <section id={sectionAnchorId("fields")} style={{ scrollMarginTop: 88 }}>
              <Typography.Title level={4} style={{ margin: "20px 0 6px" }}>
                字段表
              </Typography.Title>
              <Typography.Paragraph style={{ margin: "6px 0" }}>
                按小节列出类型、默认、取值范围与生效方式;左侧目录可以搜键名跳到那一行。
              </Typography.Paragraph>
            </section>
            {data.groups.map((g) => (
              <FieldTable
                key={g.id}
                group={g}
                activeRow={activeRow}
                open={openCheck}
                toggle={(anchor) => setOpenCheck((prev) => ({ ...prev, [anchor]: !prev[anchor] }))}
              />
            ))}
            <div style={{ marginTop: 20, color: token.colorTextSecondary, fontSize: token.fontSizeSM }}>
              <Space size={6}>
                <span>
                  {data.fields} 个字段 · {data.groups.length} 个小节
                </span>
                <span>·</span>
                <span>
                  取值范围与边界的完整原文在 <code style={{ fontFamily: MONO }}>docs/03-config-reference.md</code>
                </span>
              </Space>
            </div>
          </Card>
        </div>
      )}
    </QueryState>
  );
}
