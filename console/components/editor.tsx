import CodeMirror, { EditorView } from "@uiw/react-codemirror";
import { githubLight } from "@uiw/codemirror-theme-github";
import { sql, PostgreSQL } from "@codemirror/lang-sql";
import { useMemo } from "react";
export default function Editor({
  value,
  onChange,
  schema,
  onRun,
}: {
  value: string;
  onRun: (sql: string) => void;
  onChange: (s: string) => void;
  schema: Record<string, string[]>;
}) {
  const extensions = useMemo(
    () => [sql({ dialect: PostgreSQL, schema }), EditorView.lineWrapping],
    [schema],
  );
  return (
    <div
      onKeyDownCapture={(e) => {
        if (e.key !== "Enter" || !(e.metaKey || e.ctrlKey)) return;
        const view = EditorView.findFromDOM(e.target as HTMLElement);
        if (!view || view.composing) return;
        e.preventDefault();
        e.stopPropagation();
        const { from, to, empty } = view.state.selection.main;
        const sql = empty
          ? view.state.doc.toString()
          : view.state.sliceDoc(from, to);
        if (sql.trim()) onRun(sql);
      }}
    >
      <CodeMirror
        value={value}
        onChange={onChange}
        theme={githubLight}
        extensions={extensions}
        height="205px"
        basicSetup={{ foldGutter: false, highlightActiveLine: false }}
      />
    </div>
  );
}
