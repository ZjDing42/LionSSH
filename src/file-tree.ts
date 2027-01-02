import type { FileEntry } from './file-types';

export interface FileRow { entry: FileEntry; depth: number }

// Only an exact directory component is an ancestor. "/a" must not hide "/ab".
export function selectionRoots(entries: FileEntry[]) {
  const directories = new Set(entries.filter(e => e.directory).map(e => e.path));
  if (!directories.size) return entries;
  return entries.filter(entry => {
    const path = entry.path;
    for (let end = path.lastIndexOf('/'); end > 0; end = path.lastIndexOf('/', end - 1)) {
      if (directories.has(path.slice(0, end))) return false;
    }
    return true;
  });
}

export const FILE_ROW_HEIGHT = 30;
const overscan = 8;

// Keep an inline editor or pointer-capture owner mounted even when scrolled
// off screen. A gap before each slice avoids rendering all intervening rows.
export function fileWindow(rows: FileRow[], top: number, height: number, pin: number) {
  const size = Math.max(64, Math.ceil(height / FILE_ROW_HEIGHT) + 2 * overscan);
  const start = Math.max(0, Math.min(Math.floor(top / FILE_ROW_HEIGHT) - overscan, rows.length - size));
  const end = Math.min(start + size, rows.length);
  const items: (FileRow & { gap: number })[] = [];
  let next = 0;
  function add(index: number) {
    items.push({ ...rows[index], gap: (index - next) * FILE_ROW_HEIGHT });
    next = index + 1;
  }
  if (pin >= 0 && pin < start) add(pin);
  for (let index = start; index < end; index++) add(index);
  if (pin >= end && pin < rows.length) add(pin);
  return { items, bottom: (rows.length - next) * FILE_ROW_HEIGHT };
}

// Absolute paths are non-integer keys, ordered oldest to newest by insertion.
// A listing under an expanded, reachable branch may exceed the budget by
// itself. Never evict visible rows or leave a hole in the open tree.
export function pruneListings(tree: Record<string, FileEntry[]>, root: string, expanded: Set<string>) {
  const keys = Object.keys(tree);
  let count = keys.length;
  let size = keys.reduce((sum, key) => sum + tree[key].length, 0);
  if (count <= 64 && size <= 8192) return;
  const pinned = new Set([root]);
  if (expanded.size) {
    for (const path of pinned) {
      for (const entry of tree[path] || []) {
        if (entry.directory && expanded.has(entry.path)) pinned.add(entry.path);
      }
    }
  }
  for (const key of keys) {
    if (count <= 64 && size <= 8192) break;
    if (pinned.has(key)) continue;
    count--;
    size -= tree[key].length;
    delete tree[key];
  }
}
