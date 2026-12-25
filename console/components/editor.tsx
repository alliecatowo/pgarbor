"use client";

import { useLayoutEffect, useRef } from "react";
import { basicSetup } from "codemirror";
import { Compartment, Transaction, Prec } from "@codemirror/state";
import { EditorView, keymap } from "@codemirror/view";
import { PostgreSQL, sql } from "@codemirror/lang-sql";

type Props = {
  label?: string;
  value: string;
  onRun: (query: string) => void;
  onChange: (query: string) => void;
  schema: Record<string, string[]>;
};

const dialect = new Compartment();

export default function Editor(props: Props) {
  const parent = useRef<HTMLDivElement>(null);
  const editor = useRef<EditorView | null>(null);
  const latest = useRef(props);

  useLayoutEffect(() => {
    latest.current = props;
  });

  useLayoutEffect(() => {
    if (!parent.current) return;
    const view = new EditorView({
      parent: parent.current,
      doc: latest.current.value,
      extensions: [
        basicSetup,
        EditorView.lineWrapping,
        EditorView.contentAttributes.of({
          "aria-label": latest.current.label ?? "SQL query",
        }),
        EditorView.theme({ "&": { height: "205px" } }),
        dialect.of([]),
        Prec.highest(
          keymap.of(
            ["Ctrl-Enter", "Cmd-Enter"].map((key) => ({
              key,
              run(current: EditorView) {
                if (current.composing) return false;
                const { state } = current;
                const { from, to, empty } = state.selection.main;
                const query = empty
                  ? state.doc.toString()
                  : state.sliceDoc(from, to);
                if (query.trim()) latest.current.onRun(query);
                return true;
              },
            })),
          ),
        ),
        EditorView.updateListener.of(({ docChanged, state }) => {
          if (!docChanged) return;
          const query = state.doc.toString();
          if (query !== latest.current.value) latest.current.onChange(query);
        }),
      ],
    });
    editor.current = view;
    return () => {
      editor.current = null;
      view.destroy();
    };
  }, []);

  useLayoutEffect(() => {
    editor.current?.dispatch({
      effects: dialect.reconfigure(
        sql({ dialect: PostgreSQL, schema: props.schema }),
      ),
    });
  }, [props.schema]);

  useLayoutEffect(() => {
    const view = editor.current;
    if (!view || view.state.doc.toString() === props.value) return;
    view.dispatch({
      changes: { from: 0, to: view.state.doc.length, insert: props.value },
      annotations: Transaction.addToHistory.of(false),
    });
  }, [props.value]);

  return <div ref={parent} />;
}
