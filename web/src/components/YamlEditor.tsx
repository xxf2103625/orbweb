import { useImperativeHandle, useRef, useState, type KeyboardEvent, type ReactNode, type Ref } from "react";
import { theme as antdTheme, Input } from "antd";
import { lineRange } from "../locateError";

/**
 * YAML 原文编辑器:配置的真源是 YAML 而不是表单(docs/09-web-ui.md),所以这一页的主角就是它。
 *
 * 只做四件 textarea 本身不会的事:行号、Tab 缩进两格(YAML 里 Tab 是非法字符,直接插进去会
 * 让文件解析失败)、⌘/Ctrl+Enter 触发保存、`reveal(line)` 滚到某一行并把它选上(校验错误定位)。
 * 没上 CodeMirror —— 校验与高亮都要额外一坨依赖,而保存前已经必须过一次 `POST /check`,编辑器里
 * 再判一次语法是重复劳动;定位要的「那一行看得见」靠选中它拿到,不为一行背景加 200 KB。
 */
export interface YamlEditorHandle {
  /** 滚到那一行、整行选上、行号标红;行号越界就什么都不做 */
  reveal: (line: number) => void;
}

export interface YamlEditorProps {
  value: string;
  onChange: (value: string) => void;
  /** ⌘/Ctrl+Enter;不给就是纯只读展示 */
  onSubmit?: () => void;
  readOnly?: boolean;
  /** 可见行数,内容更长时内部滚动 */
  rows?: number;
  /** 校验没过时红框:错误列表在下方,但光标在哪一栏也得有个着落 */
  invalid?: boolean;
  placeholder?: string;
  "aria-label"?: string;
  /** 右上角:目标文件、只读说明 */
  extra?: ReactNode;
  ref?: Ref<YamlEditorHandle>;
}

const MONO =
  'ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, "Liberation Mono", monospace';
/** 行号槽与 textarea 的 line-height 是同一个数;`reveal` 靠它算滚动位置,改了要一起改 */
const LINE_HEIGHT = 20;

export default function YamlEditor({
  value,
  onChange,
  onSubmit,
  readOnly = false,
  rows = 24,
  invalid = false,
  placeholder,
  extra,
  ref,
  ...rest
}: YamlEditorProps) {
  const { token } = antdTheme.useToken();
  const box = useRef<HTMLDivElement | null>(null);
  const gutter = useRef<HTMLDivElement | null>(null);
  // 标红的那一行连同「标它时那一行的内容」:用户一改正文,旧位置就不再是那条错误的位置
  const [mark, setMark] = useState<{ line: number; text: string } | null>(null);
  const lineCount = value === "" ? 1 : value.replace(/\n$/, "").split("\n").length;
  const marked = mark !== null && mark.text === value ? mark.line : 0;

  useImperativeHandle(
    ref,
    () => ({
      reveal: (line: number) => {
        // antd 的 TextArea 的 ref 不是 DOM 节点,而这里要的是原生 setSelectionRange 与 scrollTop
        const el = box.current?.querySelector("textarea");
        if (!el || line < 1 || line > lineCount) return;
        const { start, end } = lineRange(value, line);
        el.focus();
        // 整行选上:textarea 画不出行背景,选中既是高亮也是「直接能改」的起点
        el.setSelectionRange(start, end);
        el.scrollTop = Math.max(0, (line - 1) * LINE_HEIGHT - el.clientHeight / 2);
        if (gutter.current) gutter.current.scrollTop = el.scrollTop;
        setMark({ line, text: value });
      },
    }),
    [value, lineCount],
  );

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    const meta = event.metaKey || event.ctrlKey;
    if (meta && event.key === "Enter") {
      event.preventDefault();
      onSubmit?.();
      return;
    }
    // Tab 只缩进,不抢焦点;Shift+Tab 退一格
    if (event.key === "Tab" && !readOnly) {
      event.preventDefault();
      const el = event.currentTarget;
      const { selectionStart: from, selectionEnd: to } = el;
      if (event.shiftKey) {
        const next = value.replace(/^([ ]{1,2})/gm, "");
        onChange(next);
        return;
      }
      onChange(`${value.slice(0, from)}  ${value.slice(to)}`);
      // 光标得跟着走,否则插完两格光标停在插入前位置
      requestAnimationFrame(() => el.setSelectionRange(from + 2, from + 2));
    }
  };

  return (
    <div ref={box} style={{ border: `1px solid ${invalid ? token.colorError : token.colorBorder}`, borderRadius: token.borderRadius }}>
      {extra ? (
        <div
          style={{
            display: "flex",
            justifyContent: "flex-end",
            gap: 8,
            padding: "4px 8px",
            borderBottom: `1px solid ${token.colorBorderSecondary}`,
            background: token.colorFillQuaternary,
            fontSize: token.fontSizeSM,
            color: token.colorTextSecondary,
          }}
        >
          {extra}
        </div>
      ) : null}
      <div style={{ display: "flex", alignItems: "stretch" }}>
        <div
          ref={gutter}
          aria-hidden
          style={{
            overflow: "hidden",
            padding: "5px 6px 5px 10px",
            textAlign: "right",
            color: token.colorTextQuaternary,
            background: token.colorFillQuaternary,
            fontFamily: MONO,
            fontSize: 12.5,
            lineHeight: "20px",
            userSelect: "none",
            minWidth: 42,
          }}
        >
          {Array.from({ length: lineCount }, (_, i) => (
            <div key={i} style={i + 1 === marked ? { color: token.colorError, fontWeight: 600 } : undefined}>
              {i + 1}
            </div>
          ))}
        </div>
        <Input.TextArea
          value={value}
          onChange={(e) => onChange(e.target.value)}
          onKeyDown={onKeyDown}
          onScroll={(e) => {
            if (gutter.current) gutter.current.scrollTop = e.currentTarget.scrollTop;
          }}
          readOnly={readOnly}
          rows={rows}
          variant="borderless"
          spellCheck={false}
          placeholder={placeholder}
          style={{
            fontFamily: MONO,
            fontSize: 12.5,
            lineHeight: "20px",
            resize: "vertical",
            background: "transparent",
          }}
          {...rest}
        />
      </div>
    </div>
  );
}
