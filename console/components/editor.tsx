import CodeMirror, { EditorView } from "@uiw/react-codemirror";
import { githubLight } from "@uiw/codemirror-theme-github";
import { sql, PostgreSQL } from "@codemirror/lang-sql";
import { useMemo } from "react";
export default function Editor({
  value,
  onChange,
  schema,
}: {
  value: string;
  onChange: (s: string) => void;
  schema: Record<string, string[]>;
}) {
  const extensions = useMemo(
    () => [sql({ dialect: PostgreSQL, schema }), EditorView.lineWrapping],
    [schema],
  );
  return (
    <CodeMirror
      value={value}
      onChange={onChange}
      theme={githubLight}
      extensions={extensions}
      height="205px"
      basicSetup={{ foldGutter: false, highlightActiveLine: false }}
    />
  );
}
