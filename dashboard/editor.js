// Browser playground editor. No server, filesystem or Node dependencies at runtime.
import {EditorView, basicSetup} from 'codemirror'
import {Compartment, EditorState, Prec} from '@codemirror/state'
import {keymap} from '@codemirror/view'
import {PostgreSQL, sql} from '@codemirror/lang-sql'
import {oneDark} from '@codemirror/theme-one-dark'

export function editor(parent, doc, run) {
  const dialect = new Compartment()
  const language = schema => sql({dialect: PostgreSQL, schema, upperCaseKeywords:true})
  const extensions = [
    basicSetup, oneDark, dialect.of(language({})), EditorView.lineWrapping,
    EditorView.contentAttributes.of({'aria-label':'SQL editor'}),
    Prec.highest(keymap.of(['Ctrl-Enter','Meta-Enter'].map(key => ({
      key, run:() => { run(); return true }
    }))))
  ]
  const view = new EditorView({doc, parent, extensions})
  return {
    set(text) { view.setState(EditorState.create({doc:text, extensions})) },
    text() { return view.state.doc.toString() },
    query() {
      const {from, to} = view.state.selection.main
      return from === to ? this.text() : view.state.sliceDoc(from, to)
    },
    schema(tables) { view.dispatch({effects:dialect.reconfigure(language(tables))}) }
  }
}
