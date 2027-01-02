import { ChangeSet, EditorState, StateEffect, StateField, Text } from '@codemirror/state';
import type { ChangeSpec } from '@codemirror/state';
import { invertedEffects } from '@codemirror/commands';
import { fileVersion, type FileVersion, type Newlines } from './file-version';

// CodeMirror displays normalized lines. Keep the original separator for each
// boundary separately, using its persistent text tree to share undo snapshots.
export function createFileDocument(source: string | FileVersion) {
  let current = typeof source === 'string' ? fileVersion(source) : source;
  const initial = current.trees();
  const restore = StateEffect.define<Newlines>();
  const newlinesField = StateField.define<Newlines>({
    create: () => initial.newlines,
    update(value, transaction) {
      let restored: Newlines | undefined;
      for (const effect of transaction.effects) if (effect.is(restore)) restored = effect.value;
      if (restored) return restored;
      if (!transaction.docChanged) return value;
      const changes: ChangeSpec[] = [];
      let crlf = value.crlf;
      transaction.changes.iterChanges((from, to, _fromB, _toB, inserted) => {
        const first = transaction.startState.doc.lineAt(from).number;
        const last = transaction.startState.doc.lineAt(to).number;
        if (first === last && inserted.lines === 1) return;
        const start = value.endings.line(first).from, end = value.endings.line(last).from;
        if (value.crlf && end > start)
          crlf -= value.endings.sliceString(start, end).match(/b/g)?.length ?? 0;
        if (value.preferred === 'b') crlf += inserted.lines - 1;
        changes.push({
          from: start, to: end,
          insert: Text.of([...Array(inserted.lines - 1).fill(value.preferred), '']),
        });
      });
      const endings = changes.length ? ChangeSet.of(changes, value.endings.length).apply(value.endings) : value.endings;
      // Inserted breaks all use the same separator. A new CR + LF pair can
      // therefore form only at an edit edge, including a character deletion.
      let mayHaveSplit = value.mayHaveSplit;
      function splitAt(pos: number) {
        const line = transaction.newDoc.lineAt(pos);
        return !line.length && line.number > 1 && endings.line(line.number - 1).text === 'r'
          && endings.line(line.number).text === 'n';
      }
      if (!mayHaveSplit) transaction.changes.iterChangedRanges((_, __, from, to) => {
        mayHaveSplit ||= splitAt(from) || (from !== to && splitAt(to));
      });
      return !changes.length && mayHaveSplit === value.mayHaveSplit ? value : { ...value, crlf, endings, mayHaveSplit };
    },
  });
  function snapshot(state: EditorState) {
    const newlines = state.field(newlinesField);
    const cached = current.trees();
    if (state.doc !== cached.doc || newlines !== cached.newlines)
      current = fileVersion({ doc: state.doc, newlines });
    return current;
  }
  return {
    doc: initial.doc,
    extensions: [newlinesField, invertedEffects.of(transaction => transaction.docChanged
      ? [restore.of(transaction.startState.field(newlinesField))] : [])],
    snapshot,
    serialize(state: EditorState) { return snapshot(state).serialize(); },
    replace(state: EditorState, value: string | FileVersion) {
      const replacement = (typeof value === 'string' ? fileVersion(value) : value).trees();
      return { changes: { from: 0, to: state.doc.length, insert: replacement.doc }, effects: restore.of(replacement.newlines) };
    },
  };
}
