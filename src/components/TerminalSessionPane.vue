<script setup lang="ts">
import { computed, inject, nextTick, onMounted, onUnmounted, ref, watch } from 'vue';
import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import { WebLinksAddon } from '@xterm/addon-web-links';
import '@xterm/xterm/css/xterm.css';
import type { LionApi, TerminalSession } from '../types';
import { message, t } from '../i18n';
import { terminalThemeKey } from '../useAppearance';
import { terminalTheme, getSkin } from '../themes/registry';

const appearanceTheme = inject(terminalThemeKey);
const props = defineProps<{
  api: LionApi | undefined;
  session: TerminalSession;
  active: boolean;
  connected: boolean;
  disabled: boolean;
  replayHistory?: boolean;
}>();
const emit = defineEmits<{ session: [session: TerminalSession]; error: [error: string] }>();
const surface = ref<HTMLDivElement | null>(null);
const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
const writable = computed(() => props.connected && props.session.status === 'running' && !props.disabled);
const ended = computed(() => props.session.status === 'exited' || props.session.status === 'error');
const notice = computed(() => props.session.status === 'error' ? props.session.error ? message(props.session.error) : t('终端连接异常，可新建终端重试。') : props.session.status === 'exited' ? props.session.exitCode === null ? t('终端会话已结束。') : t('终端会话已结束，退出码 {code}。', { code: props.session.exitCode }) : !props.connected ? t('连接已断开，终端内容已保留。重新连接后可新建终端。') : props.session.status === 'opening' ? t('正在连接终端…') : '');
const sessionTitle = computed(() => props.session.defaultTitleNumber != null ? t('终端 {number}', { number: props.session.defaultTitleNumber }) : props.session.title);

type QueuedReplayInput =
  | { kind: 'bytes'; bytes: Uint8Array }
  | { kind: 'paste'; text: string }
  | { kind: 'pending-paste'; generation: number; settled: boolean; text: string | null; timer?: ReturnType<typeof setTimeout> };
type VtState = 'ground' | 'esc' | 'esc_inter' | 'csi' | 'osc' | 'osc_esc' | 'string' | 'string_esc';
const MAX_INPUT_BYTES = 1024 * 1024;
const PENDING_PASTE_TIMEOUT_MS = 1500;
let terminal: Terminal | undefined;
let fitAddon: FitAddon | undefined;
let resizeObserver: ResizeObserver | undefined;
let pollTimer: ReturnType<typeof setTimeout> | undefined;
let resizeTimer: ReturnType<typeof setTimeout> | undefined;
let cursor = 0;
let replaying = props.replayHistory !== false;
let vtState: VtState = 'ground';
let pendingC2 = false;
let deferC2Check = false;
let renderingLiveTail = false;
let replayTarget: number | undefined;
let disposed = false;
let reading = false;
let drained = false;
let pollFailures = 0;
let idleReads = 0;
let wakeAfterRead = false;
let pendingBytes = 0;
let queuedReplayBytes = 0;
const queuedReplayInputs: QueuedReplayInput[] = [];
let flushingPaste = false;
let interceptedComposition = false;
let suppressNextCompositionInput = false;
let suppressNextUserData: string | null = null;
let writes = Promise.resolve();
let resizeInFlight = false;
let resizePending: { cols: number; rows: number } | undefined;
let lastSize = { cols: props.session.cols, rows: props.session.rows };
let clipboardGeneration = 0;
const pendingRenders = new Set<() => void>();
const textEncoder = new TextEncoder();
let removeInputListeners: (() => void) | undefined;

function cleanError(error: unknown) { return (error instanceof Error ? error.message : String(error)).replace(/^Error:\s*/, ''); }
function openWebLink(event: MouseEvent, value: string) {
  event.preventDefault();
  if (!event.isTrusted || event.button !== 0 || disposed || !props.active) return;
  try {
    const url = new URL(value);
    if (!['http:', 'https:'].includes(url.protocol)) throw Error(t('仅支持打开 HTTP/HTTPS 网页链接。'));
    if (!props.api?.openWebLink) throw Error(t('当前界面无法打开外部链接。'));
    void props.api.openWebLink(url.href).catch(error => { if (!disposed) emit('error', t('打开链接失败：{error}', { error: cleanError(error) })); });
  } catch (error) { emit('error', cleanError(error)); }
}
function applyCursorMotion() {
  if (terminal) terminal.options.cursorBlink = !reducedMotion.matches;
}
function copySelection() {
  const target = terminal;
  const text = target?.getSelection();
  if (!target || !text || disposed || !props.active || props.disabled) return;
  if (!navigator.clipboard?.writeText) { emit('error', '当前环境无法访问剪贴板，请使用复制快捷键。'); return; }
  const generation = clipboardGeneration;
  // Start in the user event so the webview retains clipboard user activation.
  void navigator.clipboard.writeText(text).then(() => {
    if (!disposed && terminal === target && generation === clipboardGeneration && target.getSelection() === text) target.clearSelection();
  }).catch(error => { if (!disposed && generation === clipboardGeneration) emit('error', `复制失败：${cleanError(error)}`); });
}
function advanceEscState(byte: number): VtState {
  if (byte === 0x5b) return 'csi';
  if (byte === 0x5d) return 'osc';
  if (byte === 0x50 || byte === 0x58 || byte === 0x5e || byte === 0x5f) return 'string';
  if (byte >= 0x20 && byte <= 0x2f) return 'esc_inter';
  if (byte === 0x1b || byte === 0x7f) return 'esc';
  if (byte >= 0x30) return 'ground';
  return 'esc';
}
function advanceVtState(bytes: Uint8Array) {
  for (let i = 0; i < bytes.length; i++) {
    const byte = bytes[i];
    if (pendingC2) {
      pendingC2 = false;
      if (byte === 0x9b) { vtState = 'csi'; continue; }
      if (byte === 0x9d) { vtState = 'osc'; continue; }
      if (byte === 0x90 || byte === 0x98 || byte === 0x9e || byte === 0x9f) { vtState = 'string'; continue; }
      if (byte === 0x9c) { vtState = 'ground'; continue; }
      if (byte >= 0x80 && byte <= 0x9f) {
        if (vtState !== 'osc' && vtState !== 'string') vtState = 'ground';
        continue;
      }
      if (byte >= 0xa0 && byte <= 0xbf) {
        if (vtState === 'esc' || vtState === 'esc_inter') vtState = 'ground';
        continue;
      }
    }
    if (byte === 0x18 || byte === 0x1a) { vtState = 'ground'; continue; }
    if (byte === 0xc2) { pendingC2 = true; continue; }
    switch (stateStep(byte)) {
      case 'done': break;
    }
  }
}
function stateStep(byte: number): 'done' {
  switch (vtState) {
    case 'ground':
      if (byte === 0x1b) vtState = 'esc';
      break;
    case 'esc':
      vtState = advanceEscState(byte);
      break;
    case 'esc_inter':
      if (byte === 0x1b) vtState = 'esc';
      else if (byte >= 0x30 && byte !== 0x7f) vtState = 'ground';
      break;
    case 'csi':
      if (byte === 0x1b) vtState = 'esc';
      else if (byte >= 0x40 && byte <= 0x7e) vtState = 'ground';
      break;
    case 'osc':
      if (byte === 0x07) vtState = 'ground';
      else if (byte === 0x1b) vtState = 'osc_esc';
      break;
    case 'osc_esc':
      vtState = byte === 0x5c ? 'ground' : advanceEscState(byte);
      break;
    case 'string':
      if (byte === 0x1b) vtState = 'string_esc';
      break;
    case 'string_esc':
      vtState = byte === 0x5c ? 'ground' : advanceEscState(byte);
      break;
  }
  return 'done';
}
function clearReplayInput() {
  for (const item of queuedReplayInputs) {
    if (item.kind === 'pending-paste' && item.timer) clearTimeout(item.timer);
  }
  queuedReplayInputs.length = 0;
  queuedReplayBytes = 0;
  interceptedComposition = false;
  suppressNextCompositionInput = false;
  suppressNextUserData = null;
}
function queueReplayInput(item: { kind: 'bytes'; bytes: Uint8Array } | { kind: 'paste'; text: string }) {
  if ((!replaying && !renderingLiveTail && !queuedReplayInputs.length) || !writable.value || disposed) return;
  const size = item.kind === 'bytes' ? item.bytes.length : textEncoder.encode(item.text).length;
  if (!size) return;
  if (queuedReplayBytes + size > MAX_INPUT_BYTES) {
    emit('error', '终端输入较多，请等待服务器处理后重试。');
    return;
  }
  queuedReplayBytes += size;
  queuedReplayInputs.push(item);
}
function writeBytesNow(bytes: Uint8Array) {
  if (!props.api?.writeTerminal || !writable.value || disposed || !bytes.length) return;
  if (pendingBytes + bytes.length > MAX_INPUT_BYTES) { emit('error', '终端输入较多，请等待服务器处理后重试。'); return; }
  pendingBytes += bytes.length;
  // Keep keystrokes and multiline paste in exactly the order they were entered.
  for (let offset = 0; offset < bytes.length; offset += 32768) {
    const part = bytes.slice(offset, offset + 32768);
    writes = writes.then(async () => {
      if (disposed || !writable.value) return;
      await props.api!.writeTerminal(props.session.profileId, props.session.id, encodeBytes(part));
      // Native waiting reads already wake on the remote echo.
      if (!props.api?.waitTerminal) wakeReader();
    }).catch(error => { if (!disposed && !props.disabled) emit('error', cleanError(error)); })
      .finally(() => { pendingBytes -= part.length; });
  }
}
function flushReplayInput() {
  if (disposed || !writable.value) {
    clearReplayInput();
    return;
  }
  while (queuedReplayInputs.length > 0) {
    const head = queuedReplayInputs[0];
    if (head.kind === 'pending-paste') {
      if (!head.settled && head.generation === clipboardGeneration && props.active) break;
      queuedReplayInputs.shift();
      if (head.timer) { clearTimeout(head.timer); head.timer = undefined; }
      if (head.settled && head.text && head.generation === clipboardGeneration && props.active) {
        flushingPaste = true;
        try { terminal?.paste(head.text); } finally { flushingPaste = false; }
      }
      continue;
    }
    queuedReplayInputs.shift();
    if (head.kind === 'paste') {
      queuedReplayBytes = Math.max(0, queuedReplayBytes - textEncoder.encode(head.text).length);
      flushingPaste = true;
      try { terminal?.paste(head.text); } finally { flushingPaste = false; }
    } else {
      queuedReplayBytes = Math.max(0, queuedReplayBytes - head.bytes.length);
      writeBytesNow(head.bytes);
    }
  }
}
function pasteClipboard() {
  const target = terminal;
  if (!target || disposed || !props.active || !writable.value) return;
  if (!navigator.clipboard?.readText) { emit('error', '当前环境无法访问剪贴板，请使用粘贴快捷键。'); return; }
  const generation = clipboardGeneration;
  let slot: Extract<QueuedReplayInput, { kind: 'pending-paste' }> | undefined;
  if (replaying || renderingLiveTail || queuedReplayInputs.length > 0) {
    const pendingSlot: Extract<QueuedReplayInput, { kind: 'pending-paste' }> = { kind: 'pending-paste', generation, settled: false, text: null };
    pendingSlot.timer = setTimeout(() => {
      pendingSlot.timer = undefined;
      if (pendingSlot.settled) return;
      pendingSlot.settled = true;
      pendingSlot.text = null;
      if (!disposed && generation === clipboardGeneration) emit('error', '读取剪贴板超时，请重试粘贴。');
      if (!disposed && !replaying && !renderingLiveTail) flushReplayInput();
    }, PENDING_PASTE_TIMEOUT_MS);
    slot = pendingSlot;
    queuedReplayInputs.push(slot);
  }
  void navigator.clipboard.readText().then(text => {
    const valid = !disposed && terminal === target && generation === clipboardGeneration && props.active && writable.value && Boolean(text);
    if (slot) {
      if (slot.timer) { clearTimeout(slot.timer); slot.timer = undefined; }
      if (slot.settled) return;
      slot.settled = true;
      slot.text = valid ? text : null;
      if (slot.text) target.focus();
      if (!replaying && !renderingLiveTail) flushReplayInput();
    } else if (valid) {
      target.focus();
      target.paste(text);
    }
  }).catch(error => {
    if (slot) {
      if (slot.timer) { clearTimeout(slot.timer); slot.timer = undefined; }
      if (slot.settled) return;
      slot.settled = true;
      slot.text = null;
      if (!replaying && !renderingLiveTail) flushReplayInput();
    }
    if (!disposed && generation === clipboardGeneration) emit('error', `粘贴失败：${cleanError(error)}`);
  });
}
function terminalContextMenu(event: MouseEvent) {
  event.preventDefault();
  // Own this gesture before xterm moves its hidden textarea or sends a mouse report.
  event.stopPropagation();
  if (!event.isTrusted || disposed || !props.active || props.disabled) return;
  if (terminal?.hasSelection()) copySelection();
  else pasteClipboard();
}
function terminalRightButton(event: MouseEvent) {
  if (event.button !== 2) return;
  event.preventDefault();
  event.stopPropagation();
}
function encodeBytes(bytes: Uint8Array) {
  let binary = '';
  for (let offset = 0; offset < bytes.length; offset += 8192) binary += String.fromCharCode(...bytes.subarray(offset, offset + 8192));
  return btoa(binary);
}
function decodeBytes(data: string) { return Uint8Array.from(atob(data), char => char.charCodeAt(0)); }
function sendBytes(bytes: Uint8Array) {
  if (!props.api?.writeTerminal || !writable.value || disposed || replaying || !bytes.length) return;
  writeBytesNow(bytes);
}
function schedulePoll(delay: number) {
  clearTimeout(pollTimer);
  if (!disposed && !drained && !props.disabled) pollTimer = setTimeout(() => void poll(), delay);
}
function wakeReader() {
  idleReads = 0;
  if (!reading) schedulePoll(0);
  else if (!props.api?.waitTerminal) wakeAfterRead = true;
}
function idleDelay() {
  // Web previews and older bridges have immediate reads only. Reset their
  // backoff on input, tab activation or the next chunk of real output.
  return props.active ? Math.min(800, 50 * 2 ** idleReads) : Math.min(5000, 400 * 2 ** idleReads);
}
async function renderBytes(data: Uint8Array) {
  if (!terminal || disposed || !data.length) return;
  await new Promise<void>(resolve => {
    const finish = () => { pendingRenders.delete(finish); resolve(); };
    pendingRenders.add(finish);
    terminal!.write(data, finish);
  });
}
async function poll() {
  if (disposed || drained || reading || props.disabled || !props.api?.readTerminal) return;
  reading = true;
  let delay = 0;
  try {
    // Always capture the initial replay boundary immediately, even for an
    // empty terminal. Otherwise the first live VT query could become history.
    const { api, session } = props;
    const waitMs = Math.min(15_000, (props.active ? 5000 : 10_000) * 2 ** idleReads);
    const result = api.waitTerminal && replayTarget !== undefined && !replaying
      ? await api.waitTerminal(session.profileId, session.id, cursor, waitMs)
      : await api.readTerminal(session.profileId, session.id, cursor);
    if (disposed) return;
    const endCursor = typeof result.endCursor === 'number' ? result.endCursor : result.cursor;
    if (replayTarget === undefined) replayTarget = endCursor;
    const truncated = result.startCursor > cursor;
    const data = decodeBytes(result.data);
    const finished = result.session.status === 'exited' || result.session.status === 'error';
    drained = finished && data.length === 0;
    if (replaying) {
      if (truncated) {
        vtState = 'ground';
        pendingC2 = false;
        deferC2Check = false;
        await renderBytes(textEncoder.encode(`\x18\r\n\x1b[2m[${t('较早的输出已超出缓冲范围')}]\x1b[0m\r\n`));
        if (disposed) return;
      }
      const historyCount = Math.max(0, Math.min(data.length, replayTarget - result.startCursor));
      const historyPart = data.subarray(0, historyCount);
      const livePart = data.subarray(historyCount);
      if (historyPart.length > 0) {
        advanceVtState(historyPart);
        await renderBytes(historyPart);
        if (disposed) return;
      }
      const replayDone = result.cursor >= replayTarget || drained;
      if (replayDone) {
        const c2StartsLiveC1 = pendingC2 && livePart.length > 0 && livePart[0] >= 0x80 && livePart[0] <= 0x9f;
        if (vtState !== 'ground' || c2StartsLiveC1) {
          // Abort unfinished ESC/CSI/OSC/DCS or split C1 introducer without clobbering printable UTF-8 splits.
          await renderBytes(new Uint8Array([0x18]));
          if (disposed) return;
          pendingC2 = false;
        }
        deferC2Check = vtState === 'ground' && pendingC2 && livePart.length === 0;
        vtState = 'ground';
        pendingC2 = false;
        renderingLiveTail = livePart.length > 0;
        replaying = false;
      }
      if (livePart.length > 0) {
        try { await renderBytes(livePart); } finally { renderingLiveTail = false; }
        if (disposed) return;
      }
      if (replayDone) flushReplayInput();
    } else {
      if (truncated) {
        deferC2Check = false;
        await renderBytes(textEncoder.encode(`\x18\r\n\x1b[2m[${t('较早的输出已超出缓冲范围')}]\x1b[0m\r\n`));
        if (disposed) return;
      }
      if (data.length > 0) {
        if (deferC2Check) {
          deferC2Check = false;
          if (data[0] >= 0x80 && data[0] <= 0x9f) {
            await renderBytes(new Uint8Array([0x18]));
            if (disposed) return;
          }
        }
        await renderBytes(data);
        if (disposed) return;
      }
    }
    cursor = result.cursor;
    emit('session', result.session);
    pollFailures = 0;
    idleReads = data.length ? 0 : Math.min(5, idleReads + 1);
    // Drain any backlog before waiting. Briefly coalesce live bursts while
    // preserving the one-read-at-a-time backpressure from xterm.write.
    if (!finished && cursor >= endCursor && cursor >= replayTarget && data.length < 65536) {
      delay = api.waitTerminal && result.session.status === 'running'
        ? data.length ? (props.active ? 8 : 32) : 0
        : idleDelay();
    }
  } catch (error) {
    pollFailures += 1;
    if (!disposed && !props.disabled && pollFailures === 1) emit('error', cleanError(error));
  } finally {
    reading = false;
    schedulePoll(pollFailures ? Math.min(5000, pollFailures * 1000) : wakeAfterRead ? 0 : delay);
    wakeAfterRead = false;
  }
}
async function flushResize() {
  if (resizeInFlight || disposed || !props.api?.resizeTerminal) return;
  resizeInFlight = true;
  try {
    while (resizePending && !disposed) {
      const size = resizePending;
      resizePending = undefined;
      if (!writable.value || size.cols === lastSize.cols && size.rows === lastSize.rows) continue;
      try {
        await props.api.resizeTerminal(props.session.profileId, props.session.id, size.cols, size.rows);
        lastSize = size;
      } catch (error) { if (!disposed && writable.value) emit('error', cleanError(error)); }
    }
  } finally { resizeInFlight = false; }
}
function fit() {
  if (disposed || !props.active || !surface.value?.offsetWidth || !surface.value.offsetHeight || !terminal || !fitAddon) return;
  fitAddon.fit();
  resizePending = { cols: terminal.cols, rows: terminal.rows };
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(() => void flushResize(), 100);
}
async function activate() {
  await nextTick();
  if (props.active && !disposed) {
    fit();
    terminal?.focus();
    wakeReader();
  }
}
onMounted(() => {
  if (!surface.value) return;
  terminal = new Terminal({
    cols: props.session.cols || 100, rows: props.session.rows || 28,
    fontFamily: '"Cascadia Mono", "Cascadia Code", "JetBrains Mono", Consolas, "SFMono-Regular", Menlo, monospace',
    fontSize: 14, lineHeight: 1.25, cursorBlink: !reducedMotion.matches, cursorStyle: 'block', cursorInactiveStyle: 'outline', scrollback: 5000,
    allowTransparency: true,
    theme: appearanceTheme?.value ?? terminalTheme(getSkin(undefined).id, 'light', false),
    disableStdin: !writable.value,
    rightClickSelectsWord: false,
    linkHandler: { activate: openWebLink, allowNonHttpProtocols: false },
  });
  fitAddon = new FitAddon();
  terminal.loadAddon(fitAddon);
  terminal.loadAddon(new WebLinksAddon(openWebLink));
  terminal.open(surface.value);
  reducedMotion.addEventListener('change', applyCursorMotion);
  terminal.onData(data => {
    if (!flushingPaste && suppressNextUserData !== null && data === suppressNextUserData) {
      suppressNextUserData = null;
      return;
    }
    sendBytes(textEncoder.encode(data));
  });
  terminal.onBinary(data => sendBytes(Uint8Array.from(data, char => char.charCodeAt(0))));
  terminal.onKey(({ key, domEvent }) => {
    if ((replaying || renderingLiveTail || queuedReplayInputs.length > 0) && !domEvent.isComposing && !interceptedComposition) {
      queueReplayInput({ kind: 'bytes', bytes: textEncoder.encode(key) });
      if (!replaying) {
        suppressNextUserData = key;
        queueMicrotask(() => { if (suppressNextUserData === key) suppressNextUserData = null; });
      }
    }
  });
  const rootEl = surface.value;
  const onCompositionStart = (event: CompositionEvent) => {
    if ((!replaying && !renderingLiveTail && !queuedReplayInputs.length) || disposed || !writable.value) return;
    interceptedComposition = true;
    event.stopPropagation();
  };
  const onCompositionUpdate = (event: CompositionEvent) => {
    if (interceptedComposition) event.stopPropagation();
  };
  const onCompositionEnd = (event: CompositionEvent) => {
    if (!interceptedComposition) return;
    interceptedComposition = false;
    suppressNextCompositionInput = true;
    queueMicrotask(() => { suppressNextCompositionInput = false; });
    event.stopPropagation();
    const text = event.data;
    if (terminal?.textarea) terminal.textarea.value = '';
    if (text && !disposed && writable.value) {
      const bytes = textEncoder.encode(text);
      if (replaying || renderingLiveTail || queuedReplayInputs.length > 0) queueReplayInput({ kind: 'bytes', bytes });
      else writeBytesNow(bytes);
    }
  };
  const onInput = (event: Event) => {
    if (interceptedComposition || suppressNextCompositionInput) {
      event.stopPropagation();
      if (!interceptedComposition && terminal?.textarea) terminal.textarea.value = '';
      return;
    }
    if ((!replaying && !renderingLiveTail && !queuedReplayInputs.length) || disposed || !writable.value) return;
    event.stopPropagation();
    const inputEvent = event as InputEvent;
    if (inputEvent.inputType === 'insertText' && inputEvent.data) {
      queueReplayInput({ kind: 'bytes', bytes: textEncoder.encode(inputEvent.data) });
    }
    if (terminal?.textarea) terminal.textarea.value = '';
  };
  const onPaste = (event: ClipboardEvent) => {
    if ((!replaying && !renderingLiveTail && !queuedReplayInputs.length) || disposed || !props.active || !writable.value) return;
    event.preventDefault();
    event.stopPropagation();
    const text = event.clipboardData?.getData('text');
    if (text) queueReplayInput({ kind: 'paste', text });
  };
  rootEl.addEventListener('compositionstart', onCompositionStart, true);
  rootEl.addEventListener('compositionupdate', onCompositionUpdate, true);
  rootEl.addEventListener('compositionend', onCompositionEnd, true);
  rootEl.addEventListener('input', onInput, true);
  rootEl.addEventListener('paste', onPaste, true);
  removeInputListeners = () => {
    rootEl.removeEventListener('compositionstart', onCompositionStart, true);
    rootEl.removeEventListener('compositionupdate', onCompositionUpdate, true);
    rootEl.removeEventListener('compositionend', onCompositionEnd, true);
    rootEl.removeEventListener('input', onInput, true);
    rootEl.removeEventListener('paste', onPaste, true);
  };
  terminal.attachCustomKeyEventHandler(event => {
    if (interceptedComposition) return false;
    if (event.type !== 'keydown' || !event.ctrlKey || !event.shiftKey || event.altKey || event.metaKey) return true;
    if (event.code === 'KeyC') {
      copySelection();
      event.preventDefault();
      return false;
    }
    if (event.code === 'KeyV') {
      pasteClipboard();
      event.preventDefault();
      return false;
    }
    return true;
  });
  resizeObserver = new ResizeObserver(fit);
  resizeObserver.observe(surface.value);
  void activate();
  schedulePoll(0);
});
watch(() => appearanceTheme?.value, palette => { if (terminal && palette) terminal.options.theme = palette; });
watch(() => props.active, active => {
  if (active) void activate();
  else if (!reading && !props.api?.waitTerminal) schedulePoll(idleDelay());
});
watch(writable, value => { if (terminal) terminal.options.disableStdin = !value; if (value) fit(); else clearReplayInput(); });
watch(() => props.disabled, disabled => { if (disabled) { clearTimeout(pollTimer); clearReplayInput(); } else wakeReader(); });
watch(() => [props.active, writable.value, props.disabled] as const, () => {
  clipboardGeneration += 1;
  if (!replaying && !renderingLiveTail && queuedReplayInputs.length > 0) flushReplayInput();
}, { flush: 'sync' });
onUnmounted(() => {
  disposed = true;
  clipboardGeneration += 1;
  clearTimeout(pollTimer);
  clearTimeout(resizeTimer);
  removeInputListeners?.();
  removeInputListeners = undefined;
  clearReplayInput();
  resizeObserver?.disconnect();
  reducedMotion.removeEventListener('change', applyCursorMotion);
  for (const finish of pendingRenders) finish();
  terminal?.dispose();
  terminal = undefined;
});
</script>

<template>
  <div class="terminal-session-panel" role="tabpanel" :data-terminal-id="session.id">
    <div ref="surface" class="terminal-surface" data-testid="terminal-surface" :data-terminal-id="session.id" :aria-label="t('终端 {title}', { title: sessionTitle })" @contextmenu.capture="terminalContextMenu" @mousedown.capture="terminalRightButton" @mouseup.capture="terminalRightButton" />
    <div v-if="notice" class="terminal-session-notice" :class="{ error: session.status === 'error', ended }" role="status">{{ notice }}</div>
  </div>
</template>
