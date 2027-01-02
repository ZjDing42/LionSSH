<script setup lang="ts">
import { computed, defineAsyncComponent, markRaw, nextTick, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue';
import Icon from './Icon.vue';
import FileIcon from './FileIcon.vue';
import FileTransfers from './FileTransfers.vue';
import { t, message } from '../i18n';
import type { LionApi, Profile, ServerState } from '../types';
import type { FileContent, FileDeleteProgress, FileDrop, FileEntry, FileListing, FileLocation, FileTransfer } from '../file-types';
import { fileVersion, type FileVersion } from '../file-version';
import { FILE_ROW_HEIGHT, fileWindow, pruneListings, selectionRoots } from '../file-tree';
const FileEditor = defineAsyncComponent(() => import('./FileEditor.vue'));
const props = defineProps<{ visible: boolean; api: LionApi | undefined; profileId: string; profiles: Profile[]; states: Record<string, ServerState>; disabled: boolean; detached?: boolean; detachedProfileIds?: string[] }>();
const emit = defineEmits<{ back: []; connect: []; detach: []; snapshotChange: [snapshot: unknown] }>();
interface Tab extends Omit<FileContent, 'text'> { path: string; name: string; text: FileVersion; saved: FileVersion; loading: boolean; saving: boolean; error: string; zoom: number }
function versions(text = '', saved = text) {
  const current = fileVersion(text);
  return { text: current, saved: text === saved ? current : fileVersion(saved) };
}
function edit(tab: Tab, value: FileVersion) {
  // Equal file contents can have distinct visible line boundaries. Keep the
  // current editor version when marking clean, including across tab switches.
  if (value.equals(tab.saved)) tab.saved = value;
  tab.text = value;
}
interface SnapshotTab { kind: 'text' | 'image'; path: string; name: string; text?: string; saved?: string; clean?: boolean; reload?: boolean; encoding?: string; revision?: string; size?: number; zoom?: number; data?: string }
interface Group { path: string; input: string; tree: Record<string, FileEntry[]>; expanded: string[]; selected: string[]; anchor: string; tabs: Tab[]; active: string; loading: string[]; initialized: boolean; treeLoaded: boolean; navigation: number; error: string }
const groups = reactive<Record<string, Group>>({});
const refreshAfterLoad = new WeakMap<Group, Set<string>>();
const treeRoot = ref<HTMLElement>();
const treeTop = ref(0);
const treeHeight = ref(0);
const dragOwner = ref('');
function measureTree() {
  if (!treeRoot.value || !props.visible) return;
  treeTop.value = treeRoot.value.scrollTop;
  treeHeight.value = treeRoot.value.clientHeight;
}
const nameInput = ref<HTMLInputElement>();
function setNameInput(element: unknown) { if (element instanceof HTMLInputElement) nameInput.value = element; }
const suggestions = ref<string[]>([]);
const suggestionIndex = ref(-1);
const pathFocused = ref(false);
const showHidden = ref(localStorage.getItem('lion-files-hidden') !== 'false');
const sidebarWidth = ref(300);
const dropTarget = ref<string | null>(null);
const clipboard = ref<FileLocation[]>([]);
const editing = ref<{ profileId: string; parent: string; path?: string; name: string; directory: boolean; busy: boolean; error: string } | null>(null);
const menu = ref<{ x: number; y: number; entry?: FileEntry } | null>(null);
const uploadMenu = ref<{ x: number; y: number } | null>(null);
const operationPrompt = ref<{ kind: 'move' | 'delete'; profileId: string; entries: FileEntry[]; target?: string; busy: boolean; error: string; total: number; done: number; currentPath: string; subDone: number; subTotal: number } | null>(null);
function openOperationPrompt(kind: 'move' | 'delete', profileId: string, entries: FileEntry[], target?: string) {
  operationPrompt.value = { kind, profileId, entries, target, busy: false, error: '', total: entries.length, done: 0, currentPath: '', subDone: 0, subTotal: 0 };
}
const operationProgress = computed(() => {
  const prompt = operationPrompt.value;
  if (!prompt?.busy) return null;
  const label = prompt.kind === 'move' ? t('正在移动') : t('正在删除');
  const currentName = prompt.currentPath.split('/').filter(Boolean).pop() || prompt.currentPath;
  const title = currentName ? `${label} ${currentName}` : `${label}…`;
  if (prompt.subTotal > 0) {
    if (prompt.total <= 1) {
      const percent = Math.min(100, Math.round((prompt.subDone / prompt.subTotal) * 100));
      return { title, percent, detail: `${prompt.subDone.toLocaleString()} / ${prompt.subTotal.toLocaleString()} (${percent}%)` };
    }
    const percent = Math.min(100, Math.round(((prompt.done + prompt.subDone / prompt.subTotal) / prompt.total) * 100));
    return { title, percent, detail: `${prompt.done + 1} / ${prompt.total} · ${prompt.subDone.toLocaleString()} / ${prompt.subTotal.toLocaleString()}` };
  }
  if (prompt.total > 1) {
    const percent = Math.max(6, Math.round((prompt.done / prompt.total) * 100));
    return { title, percent, detail: `${prompt.done} / ${prompt.total}` };
  }
  return { title, percent: null as number | null, detail: '' };
});
const moving = ref(false);
const nativeDrag = ref<{ entries: FileEntry[]; profileId: string } | null>(null);
let dragging: { x: number; y: number; entries: FileEntry[]; profileId: string; pointer: number; element: HTMLElement } | null = null;
let suppressClick = false;
const closePrompt = ref<{ group: Group; tab: Tab } | null>(null);
const tasks = ref<FileTransfer[]>([]);
const isTerminalTransfer = (task: FileTransfer) => task.status === 'completed' || task.status === 'cancelled';
function transferProfileIds(task: FileTransfer): string[] {
  const ids: string[] = [];
  if (task.source.profileId) ids.push(task.source.profileId);
  if (task.target.profileId && task.target.profileId !== task.source.profileId) ids.push(task.target.profileId);
  return ids;
}
function taskBelongsToProfile(task: FileTransfer, profileId: string): boolean {
  return Boolean(profileId) && (task.source.profileId === profileId || task.target.profileId === profileId);
}
const expiredViews = reactive<Record<string, string[]>>({});
function isExpiredInProfile(taskId: string, profileId: string): boolean {
  return Boolean(expiredViews[profileId]?.includes(taskId));
}
function markExpiredInProfile(taskId: string, profileId: string) {
  const list = expiredViews[profileId] || (expiredViews[profileId] = []);
  if (!list.includes(taskId)) list.push(taskId);
}
function clearExpiredTask(taskId: string) {
  for (const pid of Object.keys(expiredViews)) {
    const list = expiredViews[pid];
    if (!list?.includes(taskId)) continue;
    const next = list.filter(id => id !== taskId);
    if (next.length) expiredViews[pid] = next; else delete expiredViews[pid];
  }
}
const visibleTasks = computed(() =>
  tasks.value.filter(task => taskBelongsToProfile(task, props.profileId) && !isExpiredInProfile(task.id, props.profileId)),
);
const autoDismissTimers = new Map<string, { signature: string; timer: ReturnType<typeof setTimeout> }>();
const retryTimers = new Map<string, ReturnType<typeof setTimeout>>();
const dismissingIds = new Set<string>();
const dismissRetries = new Map<string, number>();
let unmounted = false;

function dismissExpiredTask(taskId: string) {
  if (unmounted || dismissingIds.has(taskId)) return;
  const current = tasks.value.find(task => task.id === taskId);
  if (!current || !isTerminalTransfer(current)) { dismissRetries.delete(taskId); return; }
  if (props.detached) {
    if (transferProfileIds(current).length !== 1 || !taskBelongsToProfile(current, props.profileId) || !isExpiredInProfile(current.id, props.profileId)) return;
  } else {
    const detachedSet = new Set(props.detachedProfileIds || []);
    if (!transferProfileIds(current).every(pid => !detachedSet.has(pid) && isExpiredInProfile(current.id, pid))) return;
  }
  dismissingIds.add(taskId);
  void request('control', { id: taskId, action: 'dismiss' })
    .then(() => { dismissRetries.delete(taskId); })
    .catch(async () => {
      const remote = await request<FileTransfer[]>('transfers', {}).catch(() => null);
      if (unmounted) return;
      if (remote && !remote.some(task => task.id === taskId)) {
        tasks.value = tasks.value.filter(task => task.id !== taskId);
        clearExpiredTask(taskId);
        dismissRetries.delete(taskId);
        return;
      }
      const attempts = (dismissRetries.get(taskId) ?? 0) + 1;
      if (attempts <= 3) {
        dismissRetries.set(taskId, attempts);
        const existing = retryTimers.get(taskId);
        if (existing) clearTimeout(existing);
        retryTimers.set(taskId, setTimeout(() => { retryTimers.delete(taskId); dismissExpiredTask(taskId); }, 1000 * attempts));
      }
    })
    .finally(() => { dismissingIds.delete(taskId); });
}

watch(
  () => [tasks.value.map(task => `${task.id}:${task.status}:${task.source.profileId ?? ''}:${task.target.profileId ?? ''}`).join('|'), (props.detachedProfileIds || []).join('|'), props.detached ? props.profileId : ''] as const,
  () => {
    const detachedSet = new Set(props.detached ? [] : (props.detachedProfileIds || []));
    const grouped = new Map<string, FileTransfer[]>();
    for (const task of tasks.value) {
      const owners = transferProfileIds(task);
      if (props.detached && owners.length !== 1) continue;
      for (const pid of owners) {
        if (props.detached ? pid !== props.profileId : detachedSet.has(pid)) continue;
        if (isExpiredInProfile(task.id, pid)) continue;
        const list = grouped.get(pid);
        if (list) list.push(task); else grouped.set(pid, [task]);
      }
    }
    for (const [pid, entry] of autoDismissTimers) {
      const list = grouped.get(pid);
      if (!list || !list.every(isTerminalTransfer)) {
        clearTimeout(entry.timer);
        autoDismissTimers.delete(pid);
      }
    }
    for (const [pid, list] of grouped) {
      if (!list.length || !list.every(isTerminalTransfer)) continue;
      const signature = list.map(t => `${t.id}:${t.status}`).join('|');
      const existing = autoDismissTimers.get(pid);
      if (existing?.signature === signature) continue;
      if (existing) clearTimeout(existing.timer);
      const timer = setTimeout(() => {
        autoDismissTimers.delete(pid);
        const current = tasks.value.filter(task => taskBelongsToProfile(task, pid) && !isExpiredInProfile(task.id, pid));
        if (!current.length || !current.every(isTerminalTransfer)) return;
        for (const task of current) markExpiredInProfile(task.id, pid);
        for (const task of current) dismissExpiredTask(task.id);
      }, 3000);
      autoDismissTimers.set(pid, { signature, timer });
    }
  },
  { immediate: true },
);
const tools = [ ['upload', '上传'], ['download', '下载'], ['folder-plus', '创建文件夹'], ['file-plus', '创建文件'], ['copy', '复制'], ['paste', '粘贴'], ['edit', '重命名'], ['trash', '删除'] ];
const profile = computed(() => props.profiles.find(p => p.id === props.profileId));
const connected = computed(() => props.states[props.profileId]?.status === 'connected' && !props.disabled);
const group = computed(() => getGroup(props.profileId));
const active = computed(() => group.value.tabs.find(tab => tab.path === group.value.active));
const expandedPaths = computed(() => new Set(group.value.expanded));
const selectedPaths = computed(() => new Set(group.value.selected));
const rows = computed(() => {
  const result: { entry: FileEntry; depth: number }[] = [];
  function visit(path: string, depth: number) {
    if (depth > 80) return;
    for (const entry of group.value.tree[path] || []) {
      if (!showHidden.value && entry.name.startsWith('.')) continue;
      result.push({ entry, depth });
      if (entry.directory && expandedPaths.value.has(entry.path)) visit(entry.path, depth + 1);
    }
  }
  visit(group.value.path, 0); return result;
});
const pinnedIndex = computed(() => {
  const path = editing.value?.path || editing.value?.parent || dragOwner.value;
  return path && path !== group.value.path ? rows.value.findIndex(row => row.entry.path === path) : -1;
});
const viewport = computed(() => fileWindow(rows.value, treeTop.value, treeHeight.value, pinnedIndex.value));
const visibleEntries = computed(() => new Map(viewport.value.items.map(row => [row.entry.path, row.entry])));
watch([() => props.profileId, () => group.value.path], () => {
  if (treeRoot.value) treeRoot.value.scrollTop = 0;
  treeTop.value = 0;
});
const selectedEntries = computed(() => {
  const paths = selectedPaths.value;
  return paths.size ? rows.value.filter(row => paths.has(row.entry.path)).map(row => row.entry) : [];
});
// Selecting an expanded directory and its children transfers each item only once.
const selectedRoots = computed(() => selectionRoots(selectedEntries.value));
const destination = computed(() => selectedEntries.value.length === 1 && selectedEntries.value[0]!.directory ? selectedEntries.value[0]!.path : group.value.path);
const inputParent = (path: string) => path.slice(0, path.lastIndexOf('/')) || '/';
let completionTimer: ReturnType<typeof setTimeout> | undefined;
let completionGeneration = 0;
let unsubFiles: (() => void) | undefined, unsubDrop: (() => void) | undefined;

function getGroup(id: string): Group {
  groups[id] ||= { path: '', input: '', tree: {}, expanded: [], selected: [], anchor: '', tabs: [], active: '', loading: [], initialized: false, treeLoaded: false, navigation: 0, error: '' };
  return groups[id];
}
watch(() => props.profiles.map(p => p.id), (ids, previous) => {
  for (const id of previous) {
    if (ids.includes(id)) continue;
    if (groups[id]) groups[id].navigation++;
    if (closePrompt.value?.group === groups[id]) closePrompt.value = null;
    if (operationPrompt.value?.profileId === id) operationPrompt.value = null;
    delete groups[id];
    delete expiredViews[id];
    clipboard.value = clipboard.value.filter(source => source.profileId !== id);
    try { localStorage.removeItem(`lion-files-path:${id}`); } catch { /* Storage is optional. */ }
  }
});
function request<T>(action: string, args: Record<string, unknown>): Promise<T> {
  if (!props.api?.fileRequest) return Promise.reject(Error(t('文件管理器后台不可用')));
  return props.api.fileRequest<T>(action, args);
}
function errorText(error: unknown) { return message(String(error instanceof Error ? error.message : error).replace(/^Error:\s*/, '')); }
async function guarded(operation: () => Promise<unknown>, target = group.value) {
  try { target.error = ''; await operation(); } catch (error) { target.error = errorText(error); }
}
function cachedPath(id: string) { try { return localStorage.getItem(`lion-files-path:${id}`) || '.'; } catch { return '.'; } }
async function load(path: string, navigate = false, id = props.profileId) {
  if (!props.profiles.some(p => p.id === id)) return;
  const current = getGroup(id);
  if (!navigate && current.loading.includes(path)) return;
  const navigation = navigate ? ++current.navigation : current.navigation;
  current.loading.push(path);
  try {
    const result = await request<FileListing>('list', { profileId: id, path });
    if (navigation !== current.navigation) return;
    // Listings are replaced as a whole. Avoid per-entry reactive proxies.
    const key = navigate ? result.path : path;
    delete current.tree[key];
    current.tree[key] = markRaw(result.entries);
    if (navigate && navigation === current.navigation) {
      current.path = result.path; current.input = result.path; current.selected = []; current.initialized = true; current.treeLoaded = true;
      localStorage.setItem(`lion-files-path:${id}`, result.path);
      if (props.profileId === id) { suggestions.value = []; editing.value = null; }
    } else if (path === current.path && navigation === current.navigation) {
      current.treeLoaded = true;
    }
    pruneListings(current.tree, current.path, new Set(current.expanded));
    if (navigation === current.navigation) current.error = '';
    if (navigate && current.expanded.length) await guarded(() => refreshTree(current.path, id, false), current);
  } catch (error) {
    if (navigation === current.navigation) throw error;
  } finally {
    current.loading = current.loading.filter(p => p !== path);
    // A second batch may complete while the previous listing is in flight.
    // Coalesce all later completions into one final read of the directory.
    if (refreshAfterLoad.get(current)?.delete(path) && current.navigation === navigation) {
      void guarded(() => load(path, false, id), current);
    }
  }
}
async function refreshTree(path = group.value.path, id = props.profileId, reloadRoot = true) {
  if (!path || props.states[id]?.status !== 'connected' || props.disabled) return;
  const current = getGroup(id), navigation = current.navigation, visited = new Set<string>(), errors: unknown[] = [];
  async function refresh(path: string, depth: number) {
    if (depth > 80 || visited.has(path) || navigation !== current.navigation) return;
    visited.add(path);
    try { if (depth || reloadRoot) await load(path, false, id); }
    catch (error) { errors.push(error); return; }
    // Follow the fresh parent listing so deleted directories are not queried.
    // Closed branches are fetched when expanded, keeping refresh proportional
    // to the open tree rather than scanning the entire remote filesystem.
    const expanded = new Set(current.expanded);
    for (const entry of current.tree[path] || []) {
      if (entry.directory && expanded.has(entry.path)) await refresh(entry.path, depth + 1);
    }
  }
  await refresh(path, 0);
  if (navigation === current.navigation && errors.length) throw errors[0];
}
const reading = new WeakSet<Tab>();
function releasePreview(tab: Tab | undefined) {
  if (tab?.kind === 'image' && tab.data && tab.size >= 1024 * 1024) tab.data = '';
}
async function readTab(profileId: string, current: Group, tab: Tab) {
  if (reading.has(tab)) return;
  reading.add(tab);
  tab.loading = true;
  tab.error = '';
  try {
    const content = await request<FileContent>('read', { profileId, path: tab.path });
    if (!current.tabs.includes(tab)) return;
    Object.assign(tab, content, versions(content.text));
    if (!props.visible || profileId !== props.profileId || tab !== active.value) releasePreview(tab);
  } catch (error) {
    if (current.tabs.includes(tab)) tab.error = errorText(error);
  } finally {
    reading.delete(tab);
    tab.loading = false;
  }
}
function reloadPendingFiles(profileId: string) {
  if (props.states[profileId]?.status !== 'connected' || props.disabled) return;
  const current = groups[profileId];
  if (!current) return;
  for (const tab of current.tabs) {
    if (tab.kind === 'image' ? !tab.data && props.visible && tab === active.value : tab.loading && !tab.text.serialize()) {
      void readTab(profileId, current, tab);
    }
  }
}
watch([active, () => props.visible, connected], ([tab, visible, online], [old]) => {
  if (old !== tab || !visible) releasePreview(old);
  if (visible && online && tab?.kind === 'image' && !tab.data) void readTab(props.profileId, group.value, tab);
});
watch(() => Object.keys(groups).filter(id => props.states[id]?.status !== 'connected'), ids => {
  for (const id of ids) {
    const current = groups[id];
    if (!current || (!current.treeLoaded && !current.loading.length)) continue;
    current.navigation++;
    current.loading = [];
    current.treeLoaded = false;
  }
}, { flush: 'sync' });
async function initialize() {
  if (!props.visible || !props.profileId || !connected.value || group.value.treeLoaded) return;
  if (!props.detached && props.detachedProfileIds?.includes(props.profileId)) return;
  const id = props.profileId, current = group.value;
  await guarded(async () => {
    if (current.path) {
      await refreshTree(current.path, id);
    } else {
      try { await load(cachedPath(id), true, id); }
      catch { await load('.', true, id); }
    }
  }, current);
  reloadPendingFiles(id);
}
watch(() => [props.visible, props.profileId, connected.value], () => { dismissMenu(); suggestions.value = []; editing.value = null; cancelDrag(); completionGeneration++; void initialize(); }, { immediate: true });
watch(showHidden, value => localStorage.setItem('lion-files-hidden', String(value)));
let snapshotTimer: ReturnType<typeof setTimeout> | undefined;
const COMPACT_TEXT_LIMIT = 262144;
function exportSnapshot(profileId = props.profileId) {
  const current = groups[profileId];
  if (!current) return null;
  return {
    path: current.path,
    input: current.input,
    expanded: [...current.expanded],
    selected: [...current.selected],
    active: current.active,
    sidebarWidth: sidebarWidth.value,
    tabs: current.tabs
      .filter(tab => !tab.loading || (tab.kind === 'image' && !tab.data) || (tab.kind === 'text' && !tab.text.serialize()))
      .map((tab): SnapshotTab => {
        if (tab.kind === 'image') {
          return {
            kind: 'image',
            path: tab.path,
            name: tab.name,
            encoding: tab.encoding,
            revision: tab.revision,
            size: tab.size,
            zoom: tab.zoom,
          };
        }
        const clean = tab.text === tab.saved;
        if (clean && (tab.loading || tab.text.serialize().length > COMPACT_TEXT_LIMIT)) {
          return {
            kind: 'text',
            path: tab.path,
            name: tab.name,
            reload: true,
            encoding: tab.encoding,
            revision: tab.revision,
            size: tab.size,
            zoom: tab.zoom,
          };
        }
        return {
          kind: 'text',
          path: tab.path,
          name: tab.name,
          text: tab.text.serialize(),
          ...(clean ? { clean: true } : { saved: tab.saved.serialize() }),
          encoding: tab.encoding,
          revision: tab.revision,
          size: tab.size,
          zoom: tab.zoom,
        };
      }),
  };
}
function restoreSnapshot(profileId: string, raw: unknown) {
  if (!raw || typeof raw !== 'object') return;
  const snap = raw as Partial<{ path: string; input: string; expanded: string[]; selected: string[]; active: string; sidebarWidth: number; tabs: SnapshotTab[] }>;
  const current = getGroup(profileId);
  if (typeof snap.path === 'string' && snap.path) {
    current.path = snap.path;
    current.input = typeof snap.input === 'string' ? snap.input : snap.path;
    current.initialized = true;
    current.treeLoaded = false;
    localStorage.setItem(`lion-files-path:${profileId}`, snap.path);
  }
  if (Array.isArray(snap.expanded)) current.expanded = [...snap.expanded];
  if (Array.isArray(snap.selected)) current.selected = [...snap.selected];
  if (Array.isArray(snap.tabs)) {
    current.tabs = snap.tabs.map((item): Tab => {
      if (item.kind === 'image') {
        const hasData = typeof item.data === 'string' && item.data.length > 0;
        return {
          kind: 'image',
          path: item.path,
          name: item.name,
          ...versions(),
          data: hasData ? item.data : '',
          encoding: item.encoding,
          revision: item.revision,
          size: item.size ?? 0,
          zoom: item.zoom ?? 1,
          loading: !hasData,
          saving: false,
          error: '',
        };
      }
      if (item.reload) {
        return {
          kind: 'text',
          path: item.path,
          name: item.name,
          ...versions(),
          encoding: item.encoding,
          revision: item.revision,
          size: item.size ?? 0,
          zoom: item.zoom ?? 1,
          loading: true,
          saving: false,
          error: '',
        };
      }
      const text = item.text ?? '';
      const saved = item.clean ? text : (item.saved ?? '');
      return {
        kind: 'text',
        path: item.path,
        name: item.name,
        ...versions(text, saved),
        encoding: item.encoding,
        revision: item.revision,
        size: item.size ?? 0,
        zoom: item.zoom ?? 1,
        loading: false,
        saving: false,
        error: '',
      };
    });
  }
  if (typeof snap.active === 'string') {
    current.active = current.tabs.some(tab => tab.path === snap.active) ? snap.active : (current.tabs[0]?.path || '');
  }
  if (typeof snap.sidebarWidth === 'number' && snap.sidebarWidth >= 230 && snap.sidebarWidth <= 550) {
    sidebarWidth.value = snap.sidebarWidth;
  }
  if (current.path && props.states[profileId]?.status === 'connected' && !props.disabled) {
    void guarded(() => refreshTree(current.path, profileId), current);
    reloadPendingFiles(profileId);
  }
}
async function settleSaves(profileId = props.profileId) {
  const current = groups[profileId];
  if (!current) return;
  const deadline = Date.now() + 2000;
  while (current.tabs.some(tab => tab.saving) && Date.now() < deadline) {
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  if (current.tabs.some(tab => tab.saving)) throw new Error(t('文件仍在保存，请稍后重试'));
}
function clearGroupTabs(profileId = props.profileId) {
  const current = groups[profileId];
  if (!current) return;
  current.tabs = [];
  current.active = '';
  closePrompt.value = null;
}
function listUnsaved(profileId?: string) {
  return Object.entries(groups).flatMap(([id, current]) => {
    if (profileId !== undefined && id !== profileId) return [];
    return current.tabs
      .filter(tab => tab.kind === 'text' && (tab.saving || tab.text !== tab.saved))
      .map(tab => ({ profileId: id, path: tab.path, saving: tab.saving }));
  });
}
function getDraft(profileId: string, path: string) {
  const tab = groups[profileId]?.tabs.find(t => t.path === path && t.kind === 'text');
  return tab ? { text: tab.text.serialize(), encoding: tab.encoding || 'utf8' } : undefined;
}
async function saveUnsaved(profileId?: string) {
  for (const id of new Set(listUnsaved(profileId).map(file => file.profileId))) {
    await settleSaves(id);
    for (const tab of groups[id]?.tabs || []) {
      if (tab.kind !== 'text' || tab.text === tab.saved) continue;
      if (!await save(tab, id)) throw new Error(`${tab.path} — ${tab.error || t('文件仍在保存，请稍后重试')}`);
    }
  }
  if (listUnsaved(profileId).length) throw new Error(t('文件仍在保存，请稍后重试'));
}
defineExpose({ exportSnapshot, restoreSnapshot, clearGroupTabs, settleSaves, listUnsaved, saveUnsaved, getDraft });
watch(
  () => {
    if (!props.detached || !props.profileId) return '';
    const current = group.value;
    return {
      path: current.path,
      input: current.input,
      expanded: [...current.expanded],
      selected: [...current.selected],
      active: current.active,
      sidebarWidth: sidebarWidth.value,
      tabs: current.tabs.map(t => [t.path, t.revision, t.text, t.saved, t.zoom]),
    };
  },
  value => {
    if (!props.detached || !value) return;
    clearTimeout(snapshotTimer);
    snapshotTimer = setTimeout(() => { emit('snapshotChange', exportSnapshot(props.profileId)); }, 250);
  },
);
function complete() {
  clearTimeout(completionTimer);
  const generation = ++completionGeneration, id = props.profileId, path = group.value.input;
  suggestions.value = []; suggestionIndex.value = -1;
  if (!connected.value || !path) return;
  completionTimer = setTimeout(async () => {
    try { const values = await request<string[]>('complete', { profileId: id, path });
      if (generation === completionGeneration && props.profileId === id && pathFocused.value) suggestions.value = values;
    } catch { /* Incomplete and inaccessible prefixes simply have no suggestions. */ }
  }, 160);
}
function choosePath(path: string, navigate: boolean) {
  group.value.input = path; suggestions.value = []; suggestionIndex.value = -1; completionGeneration++;
  if (navigate) void guarded(() => load(path, true)); else { group.value.input = `${path.replace(/\/$/, '')}/`; complete(); }
}
function pathKey(event: KeyboardEvent) {
  if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
    event.preventDefault(); if (suggestions.value.length) suggestionIndex.value = (suggestionIndex.value + (event.key === 'ArrowDown' ? 1 : -1) + suggestions.value.length) % suggestions.value.length;
  } else if (event.key === 'Enter') { event.preventDefault(); choosePath(suggestions.value[suggestionIndex.value] || group.value.input, true); }
  else if (event.key === 'Tab' && suggestions.value.length) { event.preventDefault(); choosePath(suggestions.value[Math.max(0, suggestionIndex.value)]!, false); }
  else if (event.key === 'Escape') { suggestions.value = []; group.value.input = group.value.path; }
}
function select(entry: FileEntry, event: MouseEvent) {
  if (editing.value?.path === entry.path) return;
  const current = group.value;
  if (event.shiftKey && current.anchor) {
    const start = rows.value.findIndex(row => row.entry.path === current.anchor), end = rows.value.findIndex(row => row.entry.path === entry.path);
    current.selected = start < 0 ? [entry.path] : rows.value.slice(Math.min(start, end), Math.max(start, end) + 1).map(row => row.entry.path);
  } else if (event.ctrlKey || event.metaKey) { current.selected = current.selected.includes(entry.path) ? current.selected.filter(p => p !== entry.path) : [...current.selected, entry.path]; current.anchor = entry.path; }
  else { current.selected = [entry.path]; current.anchor = entry.path; }
  if (!event.ctrlKey && !event.metaKey && !event.shiftKey) {
    if (entry.directory) { if (event.detail < 2) void toggle(entry); }
    else void open(entry);
  }
}
function enterDirectory(entry: FileEntry) {
  if (entry.directory && connected.value && !editing.value) choosePath(entry.path, true);
}
async function toggle(entry: FileEntry) {
  const current = group.value;
  if (expandedPaths.value.has(entry.path)) {
    current.expanded = current.expanded.filter(p => p !== entry.path);
    pruneListings(current.tree, current.path, expandedPaths.value);
    return;
  }
  current.expanded.push(entry.path);
  await guarded(() => refreshTree(entry.path), current);
}
async function open(entry: FileEntry, id = props.profileId) {
  const current = getGroup(id);
  if (current.tabs.some(tab => tab.path === entry.path)) {
    current.active = entry.path;
    return;
  }
  if (current.tabs.length >= 32) { current.error = t('请先关闭一些文件标签（最多 32 个）'); return; }
  const tab: Tab = reactive({ path: entry.path, name: entry.name, kind: 'text', size: entry.size || 0, ...versions(), loading: true, saving: false, error: '', zoom: 1 });
  current.tabs.push(tab);
  current.active = entry.path;
  await readTab(id, current, tab);
}
async function save(tab: Tab, id = props.profileId): Promise<boolean> {
  if (tab.saving || tab.kind !== 'text' || tab.saved === tab.text) return tab.saved === tab.text;
  tab.saving = true; const version = tab.text;
  try {
    const result = await request<{ revision: string; size: number }>('save', { profileId: id, path: tab.path, text: version.serialize(), encoding: tab.encoding, revision: tab.revision });
    tab.saved = version;
    edit(tab, tab.text);
    tab.revision = result.revision; tab.size = result.size; tab.error = '';
    return tab.text === tab.saved;
  } catch (error) { tab.error = errorText(error); return false; }
  finally { tab.saving = false; }
}
function close(tab: Tab, current = group.value) {
  if (tab.text !== tab.saved) { closePrompt.value = { group: current, tab }; return; }
  removeTab(current, tab);
}
function removeTab(current: Group, tab: Tab) {
  const index = current.tabs.indexOf(tab); current.tabs = current.tabs.filter(t => t !== tab);
  if (current.active === tab.path) current.active = current.tabs[Math.max(0, index - 1)]?.path || '';
  closePrompt.value = null;
}
function zoomImage(tab: Tab, event: WheelEvent) {
  if (!event.ctrlKey) return;
  event.preventDefault();
  if (!event.deltaY) return;
  tab.zoom = Math.max(.1, Math.min(5, Math.round((tab.zoom + (event.deltaY < 0 ? .25 : -.25)) * 100) / 100));
}
async function saveAndClose() {
  const prompt = closePrompt.value; if (!prompt) return;
  const id = Object.keys(groups).find(id => groups[id] === prompt.group);
  if (id && await save(prompt.tab, id)) removeTab(prompt.group, prompt.tab);
}
async function startName(directory: boolean, rename = false) {
  menu.value = null;
  const entry = selectedEntries.value[0];
  if (rename && (!entry || selectedEntries.value.length !== 1)) return;
  const parent = rename ? inputParent(entry!.path) : destination.value;
  editing.value = { profileId: props.profileId, parent, path: rename ? entry!.path : undefined, name: rename ? entry!.name : '', directory: rename ? entry!.directory : directory, busy: false, error: '' };
  if (parent !== group.value.path && !group.value.expanded.includes(parent)) group.value.expanded.push(parent);
  if (!group.value.tree[parent]) await guarded(() => load(parent));
  await nextTick(); nameInput.value?.focus(); nameInput.value?.select();
}
let pendingCommit: Promise<void> | null = null;
async function commitName() {
  if (pendingCommit) return pendingCommit;
  const edit = editing.value; if (!edit || edit.busy) return;
  if (!edit.name.trim() || (edit.path && edit.name === edit.path.split('/').pop())) {
    if (editing.value === edit) editing.value = null;
    return;
  }
  edit.busy = true; edit.error = '';
  const task = (async () => {
    try {
      const result = await request<{ path: string }>(edit.path ? 'rename' : 'create', { profileId: edit.profileId, path: edit.path || edit.parent, name: edit.name, directory: edit.directory });
      const current = getGroup(edit.profileId);
      if (edit.path) {
        for (const tab of current.tabs) if (tab.path === edit.path || tab.path.startsWith(`${edit.path}/`)) {
          const path = `${result.path}${tab.path.slice(edit.path.length)}`;
          if (current.active === tab.path) current.active = path;
          tab.path = path; tab.name = path.split('/').pop()!;
        }
        current.expanded = current.expanded.filter(p => p !== edit.path && !p.startsWith(`${edit.path}/`));
      }
      await load(edit.parent, false, edit.profileId);
      if (!edit.path || current.selected.includes(edit.path)) current.selected = [result.path];
      if (editing.value === edit) editing.value = null;
      if (!edit.path && !edit.directory) await open({ name: edit.name, path: result.path, directory: false, symlink: false, size: 0, modified: null }, edit.profileId);
    } catch (error) { edit.error = errorText(error); }
    finally { edit.busy = false; pendingCommit = null; }
  })();
  pendingCommit = task;
  return task;
}
function copied() { clipboard.value = selectedRoots.value.map(entry => ({ profileId: props.profileId, path: entry.path })); menu.value = null; }
async function transfer(sources: FileLocation[], target: FileLocation) { if (sources.length) await request('transfer', { sources, target }); }
async function upload(folder = false, target = destination.value) {
  const id = props.profileId; dismissMenu();
  await guarded(async () => { const paths = await props.api?.fileDialog?.(folder ? 'upload-folder' : 'upload-files');
    if (paths?.length) await transfer(paths.map(path => ({ profileId: null, path })), { profileId: id, path: target }); });
}
async function download() {
  const sources = selectedRoots.value.map(entry => ({ profileId: props.profileId, path: entry.path })); menu.value = null;
  if (!sources.length) return;
  await guarded(async () => { const paths = await props.api?.fileDialog?.('download'); if (paths?.[0]) await transfer(sources, { profileId: null, path: paths[0] }); });
}
async function paste() { const sources = [...clipboard.value], target = { profileId: props.profileId, path: destination.value }; menu.value = null; await guarded(() => transfer(sources, target)); }
function action(icon: string, event?: MouseEvent) {
  if (!connected.value) return;
  if (icon === 'upload') {
    const rect = (event?.currentTarget as HTMLElement | undefined)?.getBoundingClientRect();
    uploadMenu.value = { x: Math.min(rect?.left ?? menu.value?.x ?? 0, innerWidth - 220), y: Math.min(rect?.bottom ?? menu.value?.y ?? 0, innerHeight - 100) };
    menu.value = null;
  } else if (icon === 'download') void download();
  else if (icon === 'folder-plus') void startName(true); else if (icon === 'file-plus') void startName(false);
  else if (icon === 'copy') copied(); else if (icon === 'paste') void paste(); else if (icon === 'edit') void startName(false, true); else if (icon === 'trash') promptDelete();
}
function toolDisabled(icon: string) {
  return !connected.value || !group.value.path || (['download', 'copy', 'edit', 'trash'].includes(icon) && !selectedEntries.value.length)
    || icon === 'edit' && selectedEntries.value.length !== 1 || icon === 'paste' && !clipboard.value.length;
}
function context(event: MouseEvent, entry?: FileEntry) {
  event.preventDefault(); event.stopPropagation();
  if (entry && !group.value.selected.includes(entry.path)) group.value.selected = [entry.path];
  if (!entry) group.value.selected = [];
  menu.value = { x: Math.min(event.clientX, innerWidth - 220), y: Math.max(8, Math.min(event.clientY, innerHeight - 370)), entry };
}
function dismissMenu() { menu.value = null; uploadMenu.value = null; }
async function blankClick(event: MouseEvent) {
  if ((event.target as HTMLElement).closest('.files-row,.files-new,input')) return;
  const current = group.value;
  await commitName(); current.selected = []; current.anchor = '';
}
function promptDelete() {
  dismissMenu();
  if (selectedRoots.value.length) openOperationPrompt('delete', props.profileId, [...selectedRoots.value]);
}
function relocateTabs(current: Group, from: string, to?: string) {
  for (const tab of [...current.tabs]) if (tab.path === from || tab.path.startsWith(`${from}/`)) {
    if (to) { const next = to + tab.path.slice(from.length); if (current.active === tab.path) current.active = next; tab.path = next; tab.name = next.split('/').pop()!; }
    else removeTab(current, tab);
  }
  current.expanded = current.expanded.filter(path => path !== from && !path.startsWith(`${from}/`));
  for (const path of Object.keys(current.tree)) if (path === from || path.startsWith(`${from}/`)) delete current.tree[path];
}
async function confirmOperation() {
  const prompt = operationPrompt.value; if (!prompt || prompt.busy) return;
  const current = getGroup(prompt.profileId), refresh = new Set([current.path, ...current.expanded]);
  prompt.busy = true; prompt.error = '';
  prompt.total = prompt.entries.length; prompt.done = 0; prompt.subDone = 0; prompt.subTotal = 0;
  try {
    for (const entry of [...prompt.entries]) {
      prompt.currentPath = entry.path; prompt.subDone = 0; prompt.subTotal = 0;
      const result = await request<{ path?: string }>(prompt.kind, { profileId: prompt.profileId, path: entry.path, target: prompt.target });
      relocateTabs(current, entry.path, prompt.kind === 'move' ? result.path : undefined);
      refresh.add(inputParent(entry.path)); if (prompt.target) refresh.add(prompt.target);
      prompt.done += 1;
      prompt.entries = prompt.entries.filter(e => e.path !== entry.path);
    }
    current.selected = []; current.anchor = ''; operationPrompt.value = null;
  } catch (error) { prompt.error = errorText(error); }
  finally {
    prompt.busy = false;
    prompt.currentPath = '';
    for (const path of refresh) if (path === current.path || current.expanded.includes(path)) await guarded(() => load(path, false, prompt.profileId), current);
  }
}
function treeKey(event: KeyboardEvent) {
  if ((event.target as HTMLElement).tagName === 'INPUT') return;
  if ((event.ctrlKey || event.metaKey) && ['c', 'v', 'a'].includes(event.key.toLowerCase())) {
    event.preventDefault(); const key = event.key.toLowerCase();
    if (key === 'c') copied(); else if (key === 'v') void paste(); else group.value.selected = rows.value.map(r => r.entry.path);
  } else if (event.key === 'F2') { event.preventDefault(); void startName(false, true); }
  else if (event.key === 'Delete' && connected.value) { event.preventDefault(); promptDelete(); }
  else if (event.key === 'F5') { event.preventDefault(); void guarded(() => refreshTree()); }
  else if (event.key === 'Escape') { editing.value = null; dismissMenu(); cancelDrag(); }
}
function targetAt(x: number, y: number): string | null {
  const element = document.elementFromPoint(x, y);
  if (!element || !treeRoot.value?.contains(element) || element.closest('.files-spacer')) return null;
  const row = element.closest<HTMLElement>('[data-file-path]');
  const entry = visibleEntries.value.get(row?.dataset.filePath || '');
  return entry ? entry.directory ? entry.path : inputParent(entry.path) : group.value.path || null;
}
function dropped(event: FileDrop) {
  if (!props.visible || !connected.value || !treeRoot.value || operationPrompt.value || closePrompt.value || editing.value || menu.value || uploadMenu.value) { dropTarget.value = null; return; }
  if (event.type === 'leave') { dropTarget.value = null; moving.value = false; return; }
  const scale = event.logical ? 1 : window.devicePixelRatio;
  const target = targetAt((event.x || 0) / scale, (event.y || 0) / scale);
  if (event.sources?.length) {
    const id = event.sources[0]!.profileId;
    const cache = id ? groups[id] : null;
    const byPath = new Map((nativeDrag.value?.entries || Object.values(cache?.tree || {}).flat()).map(entry => [entry.path, entry]));
    const entries = event.sources.map(source => byPath.get(source.path));
    const allowed = id === props.profileId && event.sources.every(source => source.profileId === id) && entries.every((entry): entry is FileEntry => Boolean(entry)) && canMoveEntries(entries, target);
    moving.value = true; dropTarget.value = allowed ? target : null;
    if (allowed && target && event.type === 'drop') {
      openOperationPrompt('move', id!, entries as FileEntry[], target);
      moving.value = false; dropTarget.value = null;
    }
    return;
  }
  moving.value = false;
  dropTarget.value = target;
  if (target && event.type === 'drop' && event.paths?.length) {
    dropTarget.value = null;
    void guarded(() => transfer(event.paths!.map(path => ({ profileId: null, path })), { profileId: props.profileId, path: target }));
  }
}
function beginDrag(event: PointerEvent, entry: FileEntry) {
  if (nativeDrag.value || event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || !connected.value || editing.value) return;
  const element = event.currentTarget as HTMLElement;
  dragging = { x: event.clientX, y: event.clientY, entries: selectedPaths.value.has(entry.path) ? [...selectedRoots.value] : [entry], profileId: props.profileId, pointer: event.pointerId, element };
  element.setPointerCapture(event.pointerId);
}
function cancelDrag() {
  if (dragging?.element.hasPointerCapture(dragging.pointer)) dragging.element.releasePointerCapture(dragging.pointer);
  dragging = null; dragOwner.value = ''; moving.value = false; dropTarget.value = null;
  document.documentElement.classList.remove('files-moving', 'files-move-allowed');
}
function canMove(target: string | null) {
  return dragging && canMoveEntries(dragging.entries, target);
}
function canMoveEntries(entries: FileEntry[], target: string | null) {
  return Boolean(target && entries.length && entries.every(e => target !== inputParent(e.path) && target !== e.path && (!e.directory || !target.startsWith(`${e.path}/`))));
}
async function handOffDrag() {
  if (!dragging || nativeDrag.value || !props.api?.dragFiles) return;
  if (dragging.entries.length > 256) {
    group.value.error = t('一次最多拖出 256 个项目，更多项目请使用下载按钮。');
    cancelDrag();
    return;
  }
  const gesture = { entries: dragging.entries, profileId: dragging.profileId };
  cancelDrag(); nativeDrag.value = gesture;
  try {
    await updateDropRegion();
    await guarded(() => props.api!.dragFiles!(gesture.entries.map(e => ({ profileId: gesture.profileId, path: e.path }))));
  } finally {
    nativeDrag.value = null; moving.value = false; dropTarget.value = null; suppressClick = false; scheduleDropRegion();
  }
}
function moveDrag(event: PointerEvent) {
  if (!dragging || !event.buttons) { cancelDrag(); return; }
  if (Math.hypot(event.clientX - dragging.x, event.clientY - dragging.y) < 7) return;
  if (!moving.value) {
    moving.value = true; suppressClick = true;
    dragOwner.value = dragging.element.dataset.filePath || '';
    group.value.selected = dragging.entries.map(e => e.path);
  }
  // Hand off while still inside the webview so crossing its window edge
  // cannot lose the gesture. Native drops back onto the tree use the same sources.
  const rect = treeRoot.value?.getBoundingClientRect();
  if (rect && (event.clientX < rect.left || event.clientY < rect.top || event.clientX >= rect.right || event.clientY >= rect.bottom)) {
    void handOffDrag();
    return;
  }
  const target = targetAt(event.clientX, event.clientY);
  dropTarget.value = canMove(target) ? target : null;
  document.documentElement.classList.add('files-moving');
  document.documentElement.classList.toggle('files-move-allowed', Boolean(dropTarget.value));
}
function endDrag(event: PointerEvent) {
  if (nativeDrag.value) return;
  if (moving.value && dragging) {
    const target = targetAt(event.clientX, event.clientY);
    if (canMove(target)) openOperationPrompt('move', dragging.profileId, [...dragging.entries], target!);
  }
  cancelDrag(); setTimeout(() => { suppressClick = false; }, 0);
}
function preventDragClick(event: MouseEvent) { if (suppressClick) { event.preventDefault(); event.stopImmediatePropagation(); } }
let regionFrame = 0, lastRegion = '', regionObserver: ResizeObserver | undefined;
function scheduleDropRegion() { cancelAnimationFrame(regionFrame); regionFrame = requestAnimationFrame(() => { void updateDropRegion(); }); }
async function updateDropRegion() {
  if (!props.api?.setFileDropRegion) return;
  const rect = treeRoot.value?.getBoundingClientRect();
  const enabled = props.visible && connected.value && group.value.path && !operationPrompt.value && !closePrompt.value && !editing.value && !menu.value && !uploadMenu.value;
  const own = nativeDrag.value?.profileId === props.profileId ? nativeDrag.value.entries : [];
  const moveRows = own.length && treeRoot.value ? [...treeRoot.value.querySelectorAll<HTMLElement>('[data-file-path]')].map(element => {
    const bounds = element.getBoundingClientRect(), entry = visibleEntries.value.get(element.dataset.filePath || '');
    return { top: bounds.top, bottom: bounds.bottom, allowed: Boolean(entry && canMoveEntries(own, entry.directory ? entry.path : inputParent(entry.path))) };
  }).filter(row => rect && row.bottom > rect.top && row.top < rect.bottom) : [];
  const region = enabled && rect ? { left: Math.max(0, rect.left), top: Math.max(0, rect.top), right: Math.min(innerWidth, rect.right), bottom: Math.min(innerHeight, rect.bottom), scale: devicePixelRatio, moveAllowed: canMoveEntries(own, group.value.path), moveRows } : null;
  const encoded = JSON.stringify(region);
  if (encoded !== lastRegion) { lastRegion = encoded; await props.api.setFileDropRegion(region).catch(error => { lastRegion = ''; group.value.error = errorText(error); }); }
}
watch([() => props.visible, connected, () => group.value.path, () => group.value.error, rows, nativeDrag, operationPrompt, closePrompt, editing, menu, uploadMenu, () => visibleTasks.value.length > 0], scheduleDropRegion, { flush: 'post' });
function resize(event: PointerEvent) {
  const handle = event.currentTarget as HTMLElement, start = event.clientX, width = sidebarWidth.value;
  handle.setPointerCapture(event.pointerId);
  const move = (e: PointerEvent) => { sidebarWidth.value = Math.max(230, Math.min(550, width + e.clientX - start)); };
  const end = () => { handle.removeEventListener('pointermove', move); handle.removeEventListener('pointerup', end); handle.removeEventListener('pointercancel', end); };
  handle.addEventListener('pointermove', move); handle.addEventListener('pointerup', end); handle.addEventListener('pointercancel', end);
}
function fileEvent(event: FileTransfer | { removed: string } | { deleteProgress: FileDeleteProgress }) {
  if ('deleteProgress' in event) {
    const progress = event.deleteProgress;
    if (operationPrompt.value?.busy && operationPrompt.value.kind === 'delete' && operationPrompt.value.profileId === progress.profileId) {
      operationPrompt.value.subDone = progress.done;
      operationPrompt.value.subTotal = progress.total;
    }
    return;
  }
  if ('removed' in event) {
    tasks.value = tasks.value.filter(t => t.id !== event.removed);
    clearExpiredTask(event.removed);
    const retry = retryTimers.get(event.removed);
    if (retry) { clearTimeout(retry); retryTimers.delete(event.removed); }
    dismissRetries.delete(event.removed);
    return;
  }
  const index = tasks.value.findIndex(t => t.id === event.id);
  const old = tasks.value[index]; if (index < 0) tasks.value.push(event); else tasks.value[index] = event;
  if (event.status === 'completed' && old?.status !== 'completed' && event.target.profileId) {
    const current = groups[event.target.profileId];
    if (current?.initialized) {
      const parent = inputParent(event.target.path);
      const subtree = event.sourceCount ? parent : event.target.path;
      const paths = new Set([current.path, parent, ...current.expanded.filter(path =>
        path === subtree || path.startsWith(subtree === '/' ? '/' : `${subtree}/`))]);
      for (const path of paths) {
        if (current.loading.includes(path)) {
          if (!refreshAfterLoad.has(current)) refreshAfterLoad.set(current, new Set());
          refreshAfterLoad.get(current)!.add(path);
        } else void guarded(() => load(path, false, event.target.profileId!), current);
      }
    }
  }
}
function unload(event: BeforeUnloadEvent) {
  if (!props.detached && Object.values(groups).some(g => g.tabs.some(t => t.text !== t.saved))) { event.preventDefault(); event.returnValue = ''; }
}
onMounted(() => {
  unsubFiles = props.api?.onFiles?.(fileEvent); unsubDrop = props.api?.onFileDrop?.(dropped);
  void request<FileTransfer[]>('transfers', {}).then(values => { for (const value of values) if (!tasks.value.some(t => t.id === value.id)) tasks.value.push(value); }).catch(() => {});
  document.addEventListener('pointerdown', dismissMenu); document.addEventListener('click', preventDragClick, true); window.addEventListener('pointermove', moveDrag); window.addEventListener('pointerup', endDrag); window.addEventListener('pointercancel', cancelDrag); window.addEventListener('beforeunload', unload); updateDropRegion();
  regionObserver = new ResizeObserver(() => { measureTree(); scheduleDropRegion(); });
  if (treeRoot.value) regionObserver.observe(treeRoot.value);
  regionObserver.observe(document.body);
  measureTree();
  window.addEventListener('resize', scheduleDropRegion); window.addEventListener('scroll', scheduleDropRegion, true);
});
onBeforeUnmount(() => { unmounted = true; clearTimeout(snapshotTimer); clearTimeout(completionTimer); completionGeneration++; for (const entry of autoDismissTimers.values()) clearTimeout(entry.timer); autoDismissTimers.clear(); for (const timer of retryTimers.values()) clearTimeout(timer); retryTimers.clear(); unsubFiles?.(); unsubDrop?.(); cancelAnimationFrame(regionFrame); regionObserver?.disconnect(); window.removeEventListener('resize', scheduleDropRegion); window.removeEventListener('scroll', scheduleDropRegion, true); void props.api?.setFileDropRegion?.(null); cancelDrag(); document.removeEventListener('click', preventDragClick, true); document.removeEventListener('pointerdown', dismissMenu); window.removeEventListener('pointermove', moveDrag); window.removeEventListener('pointerup', endDrag); window.removeEventListener('pointercancel', cancelDrag); window.removeEventListener('beforeunload', unload); });
</script>

<template>
  <section class="files-page" :class="{ 'detached-mode': detached }" data-testid="files-page">
    <div v-if="!detached" class="tool-page-toolbar"><button class="button secondary small" data-testid="files-back" @click="$emit('back')"><Icon name="back" :size="16" />{{ t('返回工作台') }}</button><button v-if="profile && api?.openDetachedWindow" class="button secondary small tool-detach-button" data-testid="files-detach" :disabled="disabled" @click="$emit('detach')"><Icon name="popout" :size="15" />{{ t('在独立窗口打开') }}</button></div>
    <div v-if="!connected" class="files-notice" role="status"><Icon name="info" :size="16" />{{ t('连接服务器后可浏览和编辑文件，未保存内容会保留。') }}<button class="button secondary small" :disabled="disabled" @click="$emit('connect')">{{ t('连接设备') }}</button></div>
    <div v-if="group.error" class="files-notice error" role="alert">{{ group.error }}<button class="icon-button" :title="t('关闭')" @click="group.error = ''"><Icon name="close" :size="15" /></button></div>
    <div class="files-workspace card" :style="{ '--files-width': `${sidebarWidth}px` }">
      <aside class="files-sidebar">
        <div class="files-path">
          <Icon name="folder" :size="16" />
          <input v-model="group.input" data-testid="files-path" role="combobox" :aria-label="t('远程路径')" :aria-expanded="Boolean(pathFocused && suggestions.length)" aria-controls="files-path-choices" :aria-activedescendant="suggestionIndex >= 0 ? `files-choice-${suggestionIndex}` : undefined" :disabled="!connected" autocomplete="off" spellcheck="false" @input="complete" @keydown="pathKey" @focus="pathFocused = true" @blur="pathFocused = false" />
          <button class="icon-button" :title="t('上级目录')" :disabled="!connected || !group.path || group.path === '/'" @click="choosePath(inputParent(group.path), true)"><Icon name="up" :size="15" /></button>
          <ul v-if="pathFocused && suggestions.length" id="files-path-choices" class="files-suggestions" role="listbox"><li v-for="(path, index) in suggestions" :id="`files-choice-${index}`" :key="path" role="option" :aria-selected="index === suggestionIndex" :class="{ active: index === suggestionIndex }" @mousedown.prevent="choosePath(path, true)"><Icon name="folder" :size="14" />{{ path }}</li></ul>
        </div>
        <div class="files-actions"><button v-for="[icon, label] in tools" :key="icon" class="icon-button" :title="t(label!)" :aria-label="t(label!)" :disabled="toolDisabled(icon!)" :data-testid="`files-${icon}`" @click="action(icon!, $event)"><Icon :name="icon!" :size="17" /></button><button class="icon-button" :title="t('刷新')" :aria-label="t('刷新')" :disabled="!connected || !group.path" data-testid="files-refresh" @click="guarded(() => refreshTree())"><Icon name="refresh" :size="17" /></button></div>
        <div ref="treeRoot" class="files-tree" :style="{ '--file-row-height': `${FILE_ROW_HEIGHT}px` }" @scroll.passive="measureTree" :class="{ 'drop-active': dropTarget === group.path }" role="tree" :aria-label="t('远程文件')" aria-multiselectable="true" tabindex="0" @click="blankClick" @keydown="treeKey" @contextmenu="context($event)">
          <div v-if="editing && editing.parent === group.path && !editing.path" class="files-new"><FileIcon :name="editing.name" :directory="editing.directory" /><input :ref="setNameInput" v-model="editing.name" :aria-label="t('名称')" :disabled="editing.busy" @blur="commitName" @keydown.enter.prevent="commitName" @keydown.esc.prevent="editing = null" /></div>
          <template v-for="{ entry, depth, gap } in viewport.items" :key="entry.path">
            <div v-if="gap" class="files-spacer" aria-hidden="true" :style="{ height: `${gap}px` }" />
            <div class="files-row" :class="{ selected: selectedPaths.has(entry.path), 'drop-active': dropTarget === entry.path }" :style="{ paddingLeft: `${12 + depth * 17}px` }" role="treeitem" :aria-level="depth + 1" :aria-expanded="entry.directory ? expandedPaths.has(entry.path) : undefined" :aria-selected="selectedPaths.has(entry.path)" :data-file-path="entry.path" :title="entry.path" @click="select(entry, $event)" @contextmenu="context($event, entry)" @pointerdown="beginDrag($event, entry)">
              <Icon v-if="entry.directory" name="chevron" :size="12" class="files-chevron" :class="{ expanded: expandedPaths.has(entry.path) }" /><span v-else class="files-chevron-space" />
              <FileIcon :name="editing?.path === entry.path ? editing.name : entry.name" :directory="entry.directory" :expanded="expandedPaths.has(entry.path)" />
              <input v-if="editing?.path === entry.path" :ref="setNameInput" v-model="editing.name" :aria-label="t('名称')" :disabled="editing.busy" @click.stop @pointerdown.stop @blur="commitName" @keydown.enter.prevent="commitName" @keydown.esc.prevent="editing = null" />
              <span v-else class="files-row-name">{{ entry.name }}</span><small v-if="entry.symlink" class="files-link">↗</small><span v-if="group.loading.includes(entry.path)" class="files-loading">…</span>
              <button v-if="entry.directory && selectedPaths.has(entry.path) && editing?.path !== entry.path" type="button" class="icon-button files-enter" :title="`${t('进入目录')}: ${entry.path}`" :aria-label="t('进入目录')" :disabled="!connected || !!editing" @pointerdown.stop @click.stop="enterDirectory(entry)"><Icon name="arrow" :size="15" /></button>
            </div>
            <div v-if="editing && !editing.path && editing.parent === entry.path" class="files-new" :style="{ paddingLeft: `${41 + depth * 17}px` }"><FileIcon :name="editing.name" :directory="editing.directory" /><input :ref="setNameInput" v-model="editing.name" :aria-label="t('名称')" :disabled="editing.busy" @blur="commitName" @keydown.enter.prevent="commitName" @keydown.esc.prevent="editing = null" /></div>
          </template>
          <div v-if="viewport.bottom" class="files-spacer" aria-hidden="true" :style="{ height: `${viewport.bottom}px` }" />
          <p v-if="editing?.error" class="files-inline-error" role="alert">{{ editing.error }}</p>
          <div v-if="!rows.length && !editing" class="files-tree-empty">{{ t(group.loading.length ? '正在读取目录…' : group.initialized ? '此文件夹为空' : '等待连接') }}</div>
          <div v-if="dropTarget" class="files-drop-label">{{ t(moving ? '松开以移动到' : '松开以上传到') }} {{ dropTarget }}</div>
        </div>
        <div class="files-tree-footer"><span>{{ rows.length }} {{ t('个项目') }}<template v-if="selectedEntries.length > 1"> · {{ t('已选 {n} 项', { n: selectedEntries.length }) }}</template></span><button class="icon-button" :title="t('刷新')" :disabled="!connected || !group.path" @click="guarded(() => refreshTree())"><Icon name="refresh" :size="14" /></button></div>
      </aside>
      <div class="files-divider" role="separator" aria-orientation="vertical" :aria-label="t('调整文件树宽度')" @pointerdown="resize" />
      <main class="files-content">
        <div class="files-tabs" role="tablist" :aria-label="t('打开的文件')"><div v-for="tab in group.tabs" :key="tab.path" class="files-tab" :class="{ active: group.active === tab.path }" role="tab" :aria-selected="group.active === tab.path" :title="tab.path" tabindex="0" @click="group.active = tab.path" @keydown.enter="group.active = tab.path"><FileIcon :name="tab.name" :size="14" /><span>{{ tab.name }}</span><span v-if="tab.text !== tab.saved" class="files-dirty" :title="t('未保存')">●</span><button class="icon-button" :title="t('关闭文件')" :disabled="tab.saving" @click.stop="close(tab)"><Icon name="close" :size="13" /></button></div></div>
        <div v-if="active" class="files-content-toolbar"><span :title="active.path">{{ active.path }}</span><template v-if="active.kind === 'image'"><button class="icon-button" :title="t('缩小')" @click="active.zoom = Math.max(.1, active.zoom - .25)">−</button><button class="files-zoom" :title="t('恢复缩放')" @click="active.zoom = 1">{{ Math.round(active.zoom * 100) }}%</button><button class="icon-button" :title="t('放大')" @click="active.zoom = Math.min(5, active.zoom + .25)">+</button></template><button v-else class="icon-button" :title="t('保存（Ctrl+S）')" :disabled="!connected || active.loading || active.saving || active.text === active.saved" @click="save(active)"><Icon name="save" :size="16" /></button></div>
        <div class="files-panes"><template v-for="tab in group.tabs" :key="JSON.stringify([profileId, tab.path])"><div v-show="group.active === tab.path" class="files-pane" role="tabpanel"><div v-if="tab.loading" class="files-empty">{{ t('正在打开文件…') }}</div><template v-else><div v-if="tab.error" class="files-notice error" role="alert">{{ tab.error }}</div><div v-if="tab.kind === 'image'" class="files-image" @wheel="zoomImage(tab, $event)"><img v-if="tab.data && visible && group.active === tab.path" :src="tab.data" :alt="tab.name" :style="{ width: `${tab.zoom * 100}%`, maxWidth: `${tab.zoom * 100}%` }" draggable="false" /></div><FileEditor v-else-if="tab.revision" :model-value="tab.text" @update:model-value="edit(tab, $event)" :path="tab.path" :active="visible && group.active === tab.path" :disabled="!connected || tab.saving" @save="save(tab)" @error="tab.error = $event" /></template></div></template><div v-if="!group.tabs.length" class="files-empty"><Icon name="folder" :size="48" /><strong>{{ t('选择文件开始浏览') }}</strong><span>{{ t('文本可编辑 · 图片可预览') }}</span></div></div>
        <footer class="files-status"><span>{{ active?.kind === 'image' ? t('图片预览') : active?.encoding?.toUpperCase() || 'SFTP' }}</span><span v-if="active?.text !== active?.saved">{{ t('未保存') }}</span><span class="files-status-end">{{ profile?.name }}</span></footer>
      </main>
      <FileTransfers :tasks="visibleTasks" :profile-id="profileId" :profiles="profiles" :api="api" :disabled="disabled" @error="(value, id) => { getGroup(id || props.profileId).error = value; }" />
    </div>
    <Teleport to="body">
      <div v-if="menu" :inert="disabled" class="files-context" role="menu" :style="{ left: `${menu.x}px`, top: `${menu.y}px` }" @pointerdown.stop>
        <button v-for="[icon, label] in tools" :key="icon" role="menuitem" :disabled="toolDisabled(icon!)" @click="action(icon!, $event); menu = null"><Icon :name="icon!" :size="15" />{{ t(label!) }}</button>
        <button role="menuitem" :disabled="!connected" @click="upload(true)"><Icon name="folder" :size="15" />{{ t('上传文件夹…') }}</button><hr /><button role="menuitemcheckbox" :aria-checked="showHidden" @click="showHidden = !showHidden; menu = null"><Icon name="eye" :size="15" />{{ t(showHidden ? '隐藏隐藏文件' : '显示隐藏文件') }}</button><button role="menuitem" :disabled="!connected" @click="guarded(() => refreshTree()); menu = null"><Icon name="refresh" :size="15" />{{ t('刷新') }}<kbd>F5</kbd></button>
      </div>
      <div v-if="uploadMenu" :inert="disabled" class="files-context" role="menu" :aria-label="t('上传')" :style="{ left: `${uploadMenu.x}px`, top: `${uploadMenu.y}px` }" @pointerdown.stop>
        <button role="menuitem" @click="upload(false)"><Icon name="file" :size="15" />{{ t('上传文件…') }}</button>
        <button role="menuitem" @click="upload(true)"><Icon name="folder" :size="15" />{{ t('上传文件夹…') }}</button>
      </div>
      <div v-if="operationPrompt" :inert="disabled" class="modal-backdrop"><section class="modal files-operation" role="alertdialog" aria-modal="true" aria-labelledby="files-operation-title">
        <h2 id="files-operation-title">{{ t(operationPrompt.kind === 'move' ? '确认移动' : '确认删除') }}</h2>
        <p>{{ t(operationPrompt.kind === 'move' ? '将以下项目移动到目标目录：' : '删除以下项目？文件夹中的内容也会删除，此操作无法撤销。') }}</p>
        <ul><li v-for="entry in operationPrompt.entries" :key="entry.path"><Icon :name="entry.directory ? 'folder' : 'file'" :size="15" /><span>{{ entry.path }}</span></li></ul>
        <p v-if="operationPrompt.target" class="files-operation-target">{{ t('目标目录') }}：{{ operationPrompt.target }}</p>
        <p v-if="operationPrompt.kind === 'delete' && getGroup(operationPrompt.profileId).tabs.some(tab => tab.text !== tab.saved && operationPrompt!.entries.some(e => tab.path === e.path || tab.path.startsWith(`${e.path}/`)))">{{ t('这些项目中未保存的编辑内容也会丢弃。') }}</p>
        <p v-if="operationPrompt.error" class="files-inline-error" role="alert">{{ operationPrompt.error }}</p>
        <div v-if="operationProgress" class="files-op-progress" role="status" aria-live="polite">
          <div class="files-op-progress-head"><span class="files-op-progress-label">{{ operationProgress.title }}</span><span v-if="operationProgress.detail" class="files-op-progress-detail">{{ operationProgress.detail }}</span></div>
          <div class="files-op-bar" :class="{ indeterminate: operationProgress.percent === null }"><span :style="operationProgress.percent === null ? undefined : { width: `${operationProgress.percent}%` }" /></div>
        </div>
        <div class="modal-actions"><button class="button secondary" :disabled="operationPrompt.busy" @click="operationPrompt = null">{{ t('取消') }}</button><button class="button primary" :disabled="operationPrompt.busy" data-testid="files-confirm-operation" @click="confirmOperation"><span v-if="operationPrompt.busy" class="files-btn-spinner" aria-hidden="true" />{{ t(operationPrompt.busy ? (operationPrompt.kind === 'move' ? '正在移动…' : '正在删除…') : (operationPrompt.kind === 'move' ? '确认移动' : '确认删除')) }}</button></div>
      </section></div>
      <div v-if="closePrompt" :inert="disabled" class="modal-backdrop"><section class="modal" role="alertdialog" aria-modal="true" aria-labelledby="files-unsaved-title"><h2 id="files-unsaved-title">{{ t('保存文件修改？') }}</h2><p>{{ closePrompt.tab.path }}</p><p v-if="closePrompt.tab.error" class="files-inline-error">{{ closePrompt.tab.error }}</p><div class="modal-actions"><button class="button secondary" @click="closePrompt = null">{{ t('取消') }}</button><button class="button secondary" :disabled="closePrompt.tab.saving" @click="removeTab(closePrompt.group, closePrompt.tab)">{{ t('不保存') }}</button><button class="button primary" :disabled="closePrompt.tab.saving" @click="saveAndClose">{{ t('保存') }}</button></div></section></div>
    </Teleport>
  </section>
</template>

<style>
.files-workspace { display:grid; grid-template-columns:var(--files-width) 5px minmax(0,1fr); grid-template-rows:minmax(0,1fr) auto; flex:1; min-height:0; margin-bottom:0; padding:0; overflow:hidden; border-radius:var(--radius-lg); }
.files-sidebar { display:flex; flex-direction:column; min-height:0; background:var(--surface-soft); min-width:0; }.files-path { position:relative; display:flex; align-items:center; gap:7px; margin:12px 10px 6px; padding:2px 8px; border:1px solid var(--surface-border); border-radius:var(--radius-sm); background:var(--surface-input); transition:border-color .16s, box-shadow .16s; }.files-path:focus-within { border-color:var(--blue); box-shadow:0 0 0 3px var(--focus-ring); }.files-path input { width:100%; min-width:0; background:transparent; border:0; outline:none; color:var(--text); padding:6px 0; font:12px var(--font-mono); }.files-path .icon-button { padding:3px; }
.files-suggestions { position:absolute; top:100%; left:-1px; right:-1px; z-index:20; margin:4px 0 0; padding:4px; max-height:260px; overflow:auto; list-style:none; background:var(--surface-elevated); border:1px solid var(--surface-border); box-shadow:var(--shadow-elevated); border-radius:var(--radius-sm); }.files-suggestions li { display:flex; align-items:center; gap:8px; padding:7px 9px; border-radius:var(--radius-xs); font:12px var(--font-mono); overflow-wrap:anywhere; cursor:pointer; }.files-suggestions li:hover,.files-suggestions li.active { background:var(--accent-soft); color:var(--blue); }
.files-actions { display:flex; align-items:center; justify-content:space-between; padding:4px 8px 8px; border-bottom:1px solid var(--line); }.files-actions .icon-button { padding:6px; }.files-tree { flex:1; overflow:auto; min-height:0; padding:6px 4px; position:relative; outline:none; overflow-anchor:none; }.files-row,.files-new { display:flex; align-items:center; gap:7px; height:var(--file-row-height); padding-right:10px; border-radius:6px; cursor:default; font-size:12px; user-select:none; transition:background .12s; }.files-row:hover { background:var(--surface); }.files-row.selected { background:var(--accent-soft); color:var(--blue); font-weight:500; }.files-row-name { white-space:nowrap; overflow:hidden; text-overflow:ellipsis; }.files-chevron { transition:transform .12s; color:var(--icon-muted); }.files-chevron.expanded { transform:rotate(90deg); }.files-chevron-space { width:12px; flex-shrink:0; }.files-row input,.files-new input { min-width:0; flex:1; border:1px solid var(--blue); color:var(--text); background:var(--surface-input); padding:4px 6px; border-radius:4px; font-size:12px; }.files-new { padding-left:31px; }.files-tree-empty { padding:20px 14px; font-size:12px; color:var(--muted); }.files-inline-error { color:var(--red); font-size:12px; padding:5px 12px; overflow-wrap:anywhere; }.files-loading { margin-left:auto; }.files-tree-footer { padding:5px 10px 5px 14px; display:flex; align-items:center; justify-content:space-between; color:var(--muted); font-size:11px; border-top:1px solid var(--line); }.files-tree-footer .icon-button { padding:5px; }.drop-active { outline:2px solid var(--blue); outline-offset:-2px; }.files-drop-label { position:sticky; bottom:0; padding:8px 10px; margin:0 8px; background:var(--accent-soft); border:1px solid var(--blue); border-radius:var(--radius-xs); color:var(--blue); font-size:11px; overflow-wrap:anywhere; }
.files-divider { background:var(--line); cursor:col-resize; touch-action:none; transition:background .15s; }.files-divider:hover { background:var(--blue); }.files-content { min-width:0; min-height:0; display:flex; flex-direction:column; background:var(--surface-input); }.files-tabs { height:38px; display:flex; flex-shrink:0; overflow:auto hidden; background:var(--surface-soft); border-bottom:1px solid var(--line); }.files-tab { display:flex; align-items:center; gap:7px; padding:0 8px 0 13px; border-right:1px solid var(--line); border-top:2px solid transparent; min-width:125px; max-width:235px; color:var(--muted); cursor:pointer; font-size:12px; transition:background .12s, color .12s; }.files-tab:hover { color:var(--text); background:var(--surface); }.files-tab.active { color:var(--text); font-weight:500; border-top-color:var(--blue); background:var(--surface-input); }.files-tab>span:first-of-type { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }.files-tab .icon-button { margin-left:auto; padding:3px; }.files-dirty { color:var(--amber); font-size:8px; }.files-content-toolbar { height:34px; padding:0 12px; display:flex; align-items:center; gap:6px; border-bottom:1px solid var(--line); font-family:var(--font-mono); font-size:11px; color:var(--muted); }.files-content-toolbar>span { flex:1; overflow:hidden; white-space:nowrap; text-overflow:ellipsis; }.files-content-toolbar .icon-button { padding:4px; }.files-zoom { border:0; background:none; color:var(--muted); font-family:var(--font-mono); font-size:11px; }.files-panes { flex:1; min-height:0; position:relative; }.files-pane { position:absolute; inset:0; display:flex; flex-direction:column; min-height:0; }.file-editor { flex:1; min-height:0; overflow:hidden; }.files-empty { height:100%; display:flex; flex-direction:column; justify-content:center; align-items:center; gap:14px; color:var(--muted); font-size:12px; }.files-empty>svg { opacity:.45; margin-bottom:4px; }.files-empty strong { font-size:15px; font-weight:600; color:var(--text); }.files-image { flex:1; min-height:0; overflow:auto; padding:24px; background:repeating-conic-gradient(var(--surface-soft) 0% 25%,var(--surface-input) 0% 50%) 50% / 20px 20px; }.files-image img { display:block; height:auto; margin:auto; object-fit:contain; }.files-status { display:flex; align-items:center; gap:15px; height:26px; padding:0 12px; font-family:var(--font-mono); font-size:11px; background:var(--surface-soft); color:var(--muted); border-top:1px solid var(--line); }.files-status-end { margin-left:auto; }.files-notice { display:flex; align-items:center; gap:10px; padding:9px 12px; margin-bottom:8px; font-size:12px; background:var(--surface-soft); border:1px solid var(--line); border-radius:var(--radius-sm); overflow-wrap:anywhere; }.files-notice.error { color:var(--red); background:var(--red-soft); border-color:var(--red-border); }.files-notice>.icon-button { margin-left:auto; }.files-pane>.files-notice { margin:0; border-radius:0; }
.files-context { position:fixed; z-index:1500; width:220px; padding:5px; border:1px solid var(--surface-border); border-radius:var(--radius-sm); background:var(--surface-elevated); box-shadow:var(--shadow-elevated); }.files-context button { display:flex; width:100%; align-items:center; gap:10px; padding:7px 10px; border:0; background:none; color:var(--text); font-size:12px; text-align:left; border-radius:var(--radius-xs); }.files-context button:hover:not(:disabled) { background:var(--accent-soft); color:var(--blue); }.files-context kbd { margin-left:auto; font-family:var(--font-mono); font-size:10px; color:var(--muted); }.files-context hr { border:0; border-top:1px solid var(--line); margin:4px; }
.files-actions { padding-inline:6px; }.files-actions .icon-button { width:28px; height:28px; min-width:24px; flex:0 1 28px; padding:4px; }.files-moving * { cursor:not-allowed!important; }.files-moving.files-move-allowed * { cursor:move!important; }.files-row.drop-active { background:var(--accent-soft); color:var(--blue); }.files-drop-label { pointer-events:none; }.files-operation ul { list-style:none; padding:0; max-height:220px; overflow:auto; }.files-operation li { display:flex; gap:8px; align-items:start; margin:8px 0; overflow-wrap:anywhere; }.files-operation li svg { flex-shrink:0; }.files-operation-target { overflow-wrap:anywhere; }
@media(max-width:1100px) { .files-workspace { --files-width:250px!important; }.files-actions .icon-button { width:26px; height:26px; padding:4px; } }
.files-enter { margin-left:auto; flex-shrink:0; padding:4px; }
.files-btn-spinner { display:inline-block; width:14px; height:14px; flex-shrink:0; border:2px solid currentColor; border-right-color:transparent; border-radius:50%; animation:spin .75s linear infinite; opacity:.9; }
.files-op-progress { margin-top:14px; display:flex; flex-direction:column; gap:7px; }
.files-op-progress-head { display:flex; align-items:center; justify-content:space-between; gap:10px; font-size:12px; color:var(--text-secondary); }
.files-op-progress-label { min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
.files-op-progress-detail { font-family:var(--font-mono); font-size:11px; color:var(--text-subtle); flex-shrink:0; font-variant-numeric:tabular-nums; }
.files-op-bar { position:relative; height:6px; border-radius:999px; background:var(--progress-track); overflow:hidden; }
.files-op-bar > span { display:block; height:100%; border-radius:inherit; background:var(--primary-bg); transition:width .18s ease; }
.files-op-bar.indeterminate > span { position:absolute; top:0; left:0; width:42%; animation:files-op-slide 1.15s cubic-bezier(.4, 0, .2, 1) infinite; }
@keyframes files-op-slide { 0% { transform:translateX(-110%); } 100% { transform:translateX(260%); } }
@media (prefers-reduced-motion: reduce) { .files-op-bar.indeterminate > span { animation:none; width:45%; transform:translateX(60%); } }
</style>
