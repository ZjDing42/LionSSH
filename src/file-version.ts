import { Text } from '@codemirror/state';

type Separator = 'n' | 'r' | 'b';
export type Newlines = { endings: Text; preferred: Separator; crlf: number; mayHaveSplit: boolean };
const separators = { n: '\n', r: '\r', b: '\r\n', '': '' };

function parse(source: string) {
  const breaks = source.match(/\r\n?|\n/g) || [];
  const counts = { n: 0, r: 0, b: 0 };
  const codes = breaks.map(value => {
    const code = value === '\r\n' ? 'b' : value === '\r' ? 'r' : 'n';
    counts[code]++; return code;
  });
  let preferred: Separator = codes[0] || 'n';
  for (const code of ['n', 'r', 'b'] as const) if (counts[code] > counts[preferred]) preferred = code;
  const newlines = {
    endings: Text.of([...codes, '']), preferred, crlf: counts.b,
    mayHaveSplit: false,
  };
  return { doc: Text.of(source.split(/\r\n?|\n/)), newlines };
}

// Retain only immutable text trees across tab switches, never an EditorView
// or its undo history. Materialize strings only at an I/O boundary.
type Trees = { doc: Text; newlines: Newlines };
export interface FileVersion {
  trees(): Trees;
  serialize(): string;
  equals(other: FileVersion): boolean;
}
export function fileVersion(source: string | Trees): FileVersion {
  let text = typeof source === 'string' ? source : undefined;
  let parsed = typeof source === 'string' ? undefined : source;
  function trees() { return parsed ??= parse(text!); }
  return Object.freeze({
    trees,
    serialize() {
      if (text !== undefined) return text;
      const { doc, newlines } = trees();
      const cursor = newlines.endings.iterLines(), parts: string[] = [];
      for (const line of doc.iterLines()) parts.push(line, separators[cursor.next().value as Separator | '']);
      return text = parts.join('');
    },
    equals(other: FileVersion) {
      if (this === other) return true;
      const a = trees(), b = other.trees();
      if (a.doc.length + a.newlines.crlf !== b.doc.length + b.newlines.crlf) return false;
      // With identical boundaries the normalized document is unambiguous.
      if (a.newlines.endings.eq(b.newlines.endings)) return a.doc.eq(b.doc);
      // Deleting the contents of a line between lone CR and LF can produce
      // exactly the same serialized text as one CRLF boundary.
      return ((a.newlines.mayHaveSplit && b.newlines.crlf > 0) || (b.newlines.mayHaveSplit && a.newlines.crlf > 0))
        && this.serialize() === other.serialize();
    },
  });
}
