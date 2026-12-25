// Browser playground editor. No server, filesystem or Node dependencies at runtime.
import {EditorView, basicSetup} from 'codemirror'
import {Compartment, EditorState} from '@codemirror/state'
import {keymap} from '@codemirror/view'
import {PostgreSQL, sql} from '@codemirror/lang-sql'
import {oneDark} from '@codemirror/theme-one-dark'

export function editor(parent, doc, run) {
  const dialect = new Compartment()
  const language = schema => sql({dialect: PostgreSQL, schema, upperCaseKeywords:true})
  const extensions = [
    basicSetup, oneDark, dialect.of(language({})), EditorView.lineWrapping,
    EditorView.contentAttributes.of({'aria-label':'SQL editor'}),
    keymap.of([{key:'Mod-Enter', run:() => { run(); return true }}])
  ]
  const view = new EditorView({doc, parent, extensions})
  return {
    set(text) { view.setState(EditorState.create({doc:text, extensions})) },
    text() { return view.state.doc.toString() },
    query() { return view.state.sliceDoc(...['from','to'].map(k => view.state.selection.main[k])) || this.text() },
    schema(tables) { view.dispatch({effects:dialect.reconfigure(language(tables))}) }
  }
}
