<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue';
import Icon from './Icon.vue';
import { language, message, t } from '../i18n';
import type { LionApi, TaskManagerSnapshot, TaskManagerUiSnapshot, TaskProcess, TaskProcessStopPreview } from '../types';

type SortKey = TaskManagerUiSnapshot['sortKey'];
type SortDir = TaskManagerUiSnapshot['sortDir'];

const props = defineProps<{
  api?: LionApi;
  profileId: string;
  visible: boolean;
  connected: boolean;
  disabled: boolean;
  snapshot: TaskManagerSnapshot | null;
  sampling: boolean;
  scope: 'all' | 'mine';
  search: string;
  sortKey: SortKey;
  sortDir: SortDir;
  refreshMs: number;
}>();

const emit = defineEmits<{
  'update:scope': [value: 'all' | 'mine'];
  'update:search': [value: string];
  'update:sortKey': [value: SortKey];
  'update:sortDir': [value: SortDir];
  'update:refreshMs': [value: number];
  refresh: [];
}>();

const ROW_HEIGHT = 36;
const OVERSCAN = 10;

const scrollEl = ref<HTMLDivElement | null>(null);
const scrollTop = ref(0);
const viewportHeight = ref(480);
const selectedKey = ref('');
const menu = ref<{ x: number; y: number; process: TaskProcess } | null>(null);
const menuEl = ref<HTMLElement | null>(null);

const otherUserNotice = ref<TaskProcess | null>(null);
const otherModalEl = ref<HTMLElement | null>(null);
const otherNoticeBtn = ref<HTMLButtonElement | null>(null);
const stopState = ref<{ profileId: string; preview: TaskProcessStopPreview } | null>(null);
const stopModal = ref<HTMLElement | null>(null);
const preparingPid = ref<number | null>(null);
const stopping = ref(false);
const actionMessage = ref<{ text: string; error: boolean } | null>(null);
const now = ref(Date.now());

let disposed = false;
let resizeObserver: ResizeObserver | undefined;
let clockTimer: ReturnType<typeof setInterval> | undefined;
let messageTimer: ReturnType<typeof setTimeout> | undefined;
let prepareRequest = 0;
let lastFocusedBeforeModal: HTMLElement | null = null;

const stopPreview = computed(() => stopState.value?.preview ?? null);
const anyModalOpen = computed(() => Boolean(otherUserNotice.value || stopState.value));
const stopExpired = computed(() => Boolean(stopPreview.value && now.value >= stopPreview.value.expiresAt));

function procKey(proc: TaskProcess) {
  return `${proc.pid}:${proc.startTicks}`;
}

function showMessage(text: string, error = false) {
  actionMessage.value = { text, error };
  if (messageTimer) clearTimeout(messageTimer);
  messageTimer = setTimeout(() => { actionMessage.value = null; }, error ? 6000 : 3200);
}

function restoreFocusAfterModal() {
  const prev = lastFocusedBeforeModal;
  lastFocusedBeforeModal = null;
  void nextTick(() => {
    if (prev && prev.isConnected) prev.focus({ preventScroll: true });
    else scrollEl.value?.focus({ preventScroll: true });
  });
}

function startClock() {
  if (clockTimer) return;
  now.value = Date.now();
  clockTimer = setInterval(() => { now.value = Date.now(); }, 1000);
}

function stopClock() {
  if (clockTimer) {
    clearInterval(clockTimer);
    clockTimer = undefined;
  }
}

watch(stopState, val => {
  if (val) startClock();
  else stopClock();
});

const stateLabel = (code: string) => {
  switch (code) {
    case 'R': return t('运行态');
    case 'S': return t('睡眠');
    case 'D': return t('磁盘等待');
    case 'Z': return t('僵尸');
    case 'T':
    case 't': return t('已停止');
    case 'I': return t('空闲');
    default: return code || '—';
  }
};

function formatMem(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 MB';
  const mib = bytes / (1024 * 1024);
  if (mib >= 1024) return `${(mib / 1024).toFixed(1)} GB`;
  return `${mib.toFixed(1)} MB`;
}

function formatDiskRate(bps: number | null): string {
  if (bps === null || bps === undefined) return '—';
  const mb = bps / (1024 * 1024);
  if (mb <= 0.04) return '0 MB/s';
  if (mb >= 100) return `${mb.toFixed(0)} MB/s`;
  return `${mb.toFixed(1)} MB/s`;
}

function formatNetRate(bps: number | null): string {
  if (bps === null || bps === undefined) return '—';
  const mbps = (bps * 8) / 1_000_000;
  if (mbps <= 0.04) return '0 Mbps';
  if (mbps >= 100) return `${mbps.toFixed(0)} Mbps`;
  return `${mbps.toFixed(1)} Mbps`;
}

function formatCpu(pct: number): string {
  if (!Number.isFinite(pct) || pct <= 0) return '0%';
  return `${pct.toFixed(1)}%`;
}

function heatAlpha(ratio: number): number {
  if (!Number.isFinite(ratio) || ratio <= 0.005) return 0;
  return Math.min(0.46, 0.07 + Math.sqrt(Math.min(1, ratio)) * 0.39);
}

function cpuHeatStyle(pct: number) {
  const alpha = heatAlpha(pct / 100);
  return alpha > 0 ? { backgroundColor: `color-mix(in srgb, var(--blue) ${Math.round(alpha * 100)}%, transparent)` } : undefined;
}

function memHeatStyle(bytes: number) {
  const total = props.snapshot?.summary.memoryTotalBytes || 1;
  const ratio = bytes / Math.max(1, total * 0.25);
  const alpha = heatAlpha(ratio);
  return alpha > 0 ? { backgroundColor: `color-mix(in srgb, var(--purple) ${Math.round(alpha * 100)}%, transparent)` } : undefined;
}

function diskHeatStyle(bps: number | null) {
  if (bps === null || bps <= 0) return undefined;
  const alpha = heatAlpha(bps / (100 * 1024 * 1024));
  return alpha > 0 ? { backgroundColor: `color-mix(in srgb, var(--amber) ${Math.round(alpha * 100)}%, transparent)` } : undefined;
}

function netHeatStyle(bps: number | null) {
  if (bps === null || bps <= 0) return undefined;
  const alpha = heatAlpha((bps * 8) / 100_000_000);
  return alpha > 0 ? { backgroundColor: `color-mix(in srgb, var(--green) ${Math.round(alpha * 100)}%, transparent)` } : undefined;
}

const filteredAndSorted = computed(() => {
  const list = props.snapshot?.processes || [];
  const q = props.search.trim().toLowerCase();
  const filtered = list.filter(proc => {
    if (props.scope === 'mine' && !proc.isOwn) return false;
    if (!q) return true;
    return (
      proc.name.toLowerCase().includes(q)
      || String(proc.pid).includes(q)
      || proc.username.toLowerCase().includes(q)
      || proc.command.toLowerCase().includes(q)
    );
  });

  const key = props.sortKey;
  const dir = props.sortDir === 'asc' ? 1 : -1;
  return [...filtered].sort((a, b) => {
    if (key === 'name' || key === 'username' || key === 'state') {
      const cmp = a[key].localeCompare(b[key], language.value.resolved === 'zh' ? 'zh-CN' : 'en', { sensitivity: 'base' });
      return cmp !== 0 ? cmp * dir : a.pid - b.pid;
    }
    const av = a[key];
    const bv = b[key];
    const aNull = av === null || av === undefined || !Number.isFinite(av);
    const bNull = bv === null || bv === undefined || !Number.isFinite(bv);
    // Unavailable ('—') entries always sink to the bottom regardless of sort direction.
    if (aNull && bNull) return a.pid - b.pid;
    if (aNull) return 1;
    if (bNull) return -1;
    const diff = (av as number) - (bv as number);
    return diff !== 0 ? diff * dir : a.pid - b.pid;
  });
});

const totalHeight = computed(() => filteredAndSorted.value.length * ROW_HEIGHT);
const visibleRange = computed(() => {
  const total = filteredAndSorted.value.length;
  const maxScroll = Math.max(0, total * ROW_HEIGHT - viewportHeight.value);
  const effectiveScrollTop = Math.min(Math.max(0, scrollTop.value), maxScroll);
  const start = Math.min(total, Math.max(0, Math.floor(effectiveScrollTop / ROW_HEIGHT) - OVERSCAN));
  const count = Math.ceil(viewportHeight.value / ROW_HEIGHT) + OVERSCAN * 2;
  const end = Math.min(total, start + count);
  return { start, end };
});
const visibleRows = computed(() => filteredAndSorted.value.slice(visibleRange.value.start, visibleRange.value.end));
const topSpacer = computed(() => visibleRange.value.start * ROW_HEIGHT);
const bottomSpacer = computed(() => Math.max(0, totalHeight.value - visibleRange.value.end * ROW_HEIGHT));

// Clamp scrollTop when filtering/search shrinks the row count so rows never go blank.
watch([() => props.search, () => props.scope], () => {
  scrollTop.value = 0;
  if (scrollEl.value) scrollEl.value.scrollTop = 0;
});

watch(totalHeight, height => {
  const maxScroll = Math.max(0, height - viewportHeight.value);
  if (scrollTop.value > maxScroll) {
    scrollTop.value = maxScroll;
    if (scrollEl.value) scrollEl.value.scrollTop = maxScroll;
  }
});

function toggleSort(key: SortKey) {
  if (props.sortKey === key) {
    emit('update:sortDir', props.sortDir === 'desc' ? 'asc' : 'desc');
  } else {
    emit('update:sortKey', key);
    const defaultAsc = key === 'name' || key === 'username' || key === 'state' || key === 'pid';
    emit('update:sortDir', defaultAsc ? 'asc' : 'desc');
  }
}

function sortArrow(key: SortKey) {
  if (props.sortKey !== key) return '';
  return props.sortDir === 'desc' ? 'desc' : 'asc';
}

function onScroll() {
  if (scrollEl.value) scrollTop.value = scrollEl.value.scrollTop;
  dismissMenu();
}

function dismissMenu() {
  menu.value = null;
}

async function openContextMenu(event: MouseEvent, proc: TaskProcess) {
  event.preventDefault();
  event.stopPropagation();
  if (props.disabled) return;
  selectedKey.value = procKey(proc);
  const estW = 200;
  const estH = 148;
  const x = Math.min(window.innerWidth - estW - 8, Math.max(8, event.clientX));
  const y = Math.min(window.innerHeight - estH - 8, Math.max(8, event.clientY));
  menu.value = { x, y, process: proc };
  await nextTick();
  if (menuEl.value) {
    const rect = menuEl.value.getBoundingClientRect();
    menu.value = {
      x: Math.min(window.innerWidth - rect.width - 8, Math.max(8, event.clientX)),
      y: Math.min(window.innerHeight - rect.height - 8, Math.max(8, event.clientY)),
      process: proc,
    };
  }
}

async function copyText(text: string, label: string) {
  dismissMenu();
  try {
    await navigator.clipboard.writeText(text);
    showMessage(label);
  } catch (err) {
    showMessage(String(err), true);
  }
}

function dismissOtherUserNotice() {
  otherUserNotice.value = null;
  restoreFocusAfterModal();
}

async function requestStop(proc: TaskProcess) {
  dismissMenu();
  if (props.disabled) return;
  if (!proc.isOwn) {
    lastFocusedBeforeModal = document.activeElement instanceof HTMLElement ? document.activeElement : scrollEl.value;
    otherUserNotice.value = proc;
    await nextTick();
    otherNoticeBtn.value?.focus();
    return;
  }
  if (proc.protected) {
    showMessage(t('当前 SSH 连接会话保护进程，不能结束'), true);
    return;
  }
  if (!proc.canStop) {
    showMessage(t('当前进程暂时无法结束'), true);
    return;
  }
  if (!props.connected) {
    showMessage(t('SSH 连接已断开，请先连接服务器'), true);
    return;
  }
  if (!props.api?.prepareTaskProcessStop || preparingPid.value !== null || stopping.value) return;
  const targetProfileId = props.profileId;
  const reqId = ++prepareRequest;
  preparingPid.value = proc.pid;
  try {
    const preview = await props.api.prepareTaskProcessStop(targetProfileId, proc.pid, proc.startTicks);
    if (disposed || reqId !== prepareRequest || props.profileId !== targetProfileId || !props.visible || props.disabled || !props.connected) {
      return;
    }
    lastFocusedBeforeModal = document.activeElement instanceof HTMLElement ? document.activeElement : scrollEl.value;
    stopState.value = { profileId: targetProfileId, preview };
    await nextTick();
    stopModal.value?.querySelector<HTMLButtonElement>('button')?.focus();
  } catch (err) {
    if (!disposed && reqId === prepareRequest && props.profileId === targetProfileId) {
      showMessage(message(cleanErr(err)), true);
    }
  } finally {
    if (reqId === prepareRequest) preparingPid.value = null;
  }
}

function dismissStopModal() {
  if (stopping.value) return;
  stopState.value = null;
  restoreFocusAfterModal();
}

async function confirmStop(mode: 'terminate' | 'kill') {
  const target = stopState.value;
  if (!target || stopExpired.value || !props.api?.stopTaskProcess || !props.connected || props.disabled || stopping.value) return;
  if (target.profileId !== props.profileId) {
    dismissStopModal();
    return;
  }
  stopping.value = true;
  try {
    await props.api.stopTaskProcess(target.profileId, target.preview.token, mode);
    if (!disposed && props.profileId === target.profileId) {
      showMessage(t('已发送结束信号；进程列表将随检测更新。'));
      emit('refresh');
    }
  } catch (err) {
    if (!disposed && props.profileId === target.profileId) showMessage(message(cleanErr(err)), true);
  } finally {
    stopping.value = false;
    stopState.value = null;
    restoreFocusAfterModal();
  }
}

function cleanErr(error: unknown) {
  return (error instanceof Error ? error.message : String(error)).replace(/^Error:\s*/, '');
}

function diskTitle(proc: TaskProcess): string | undefined {
  if (proc.diskBytesPerSec === null) return t('无 sudo 权限下仅读取当前用户的磁盘 I/O');
  return undefined;
}

function netTitle(proc: TaskProcess): string | undefined {
  if (proc.netBytesPerSec === null) {
    return props.snapshot?.perProcessNetAvailable === false
      ? t('远端未安装 ss，暂无法读取每进程网络速率')
      : t('无 sudo 权限下仅读取当前用户的活跃 TCP 速率');
  }
  return undefined;
}

function onGlobalPointerDown(event: PointerEvent) {
  if (menu.value && menuEl.value && !menuEl.value.contains(event.target as Node)) {
    dismissMenu();
  }
}

function onGlobalKeydown(event: KeyboardEvent) {
  if (!props.visible && !menu.value && !anyModalOpen.value) return;
  if (event.key === 'Escape') {
    if (menu.value) {
      event.preventDefault();
      event.stopPropagation();
      dismissMenu();
    } else if (otherUserNotice.value) {
      event.preventDefault();
      event.stopPropagation();
      dismissOtherUserNotice();
    } else if (stopState.value) {
      event.preventDefault();
      event.stopPropagation();
      dismissStopModal();
    }
    return;
  }
  if (event.key === 'Tab' && anyModalOpen.value) {
    const container = stopState.value ? stopModal.value : otherModalEl.value;
    if (!container) return;
    const focusables = [...container.querySelectorAll<HTMLElement>('button:not(:disabled), [tabindex="0"]')];
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    if (!first) {
      event.preventDefault();
      return;
    }
    if (!container.contains(document.activeElement) || (event.shiftKey && document.activeElement === first)) {
      event.preventDefault();
      (event.shiftKey ? last : first)?.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  }
}

function cancelInFlightAndOverlays(clearOtherNotice = false) {
  prepareRequest += 1;
  preparingPid.value = null;
  dismissMenu();
  stopState.value = null;
  if (clearOtherNotice) otherUserNotice.value = null;
}

watch(() => props.connected, isConnected => {
  if (!isConnected) cancelInFlightAndOverlays(false);
});

watch(() => props.visible, isVisible => {
  if (!isVisible) cancelInFlightAndOverlays(true);
});

watch(() => props.disabled, isDisabled => {
  if (isDisabled) cancelInFlightAndOverlays(true);
});

watch(() => props.profileId, () => {
  cancelInFlightAndOverlays(true);
  selectedKey.value = '';
  if (scrollEl.value) scrollEl.value.scrollTop = 0;
  scrollTop.value = 0;
});

onMounted(() => {
  if (scrollEl.value) {
    viewportHeight.value = scrollEl.value.clientHeight || 480;
    if (typeof ResizeObserver !== 'undefined') {
      resizeObserver = new ResizeObserver(() => {
        if (scrollEl.value) viewportHeight.value = scrollEl.value.clientHeight || 480;
      });
      resizeObserver.observe(scrollEl.value);
    }
  }
  document.addEventListener('pointerdown', onGlobalPointerDown, true);
  document.addEventListener('keydown', onGlobalKeydown, true);
});

onUnmounted(() => {
  disposed = true;
  prepareRequest += 1;
  resizeObserver?.disconnect();
  stopClock();
  if (messageTimer) clearTimeout(messageTimer);
  document.removeEventListener('pointerdown', onGlobalPointerDown, true);
  document.removeEventListener('keydown', onGlobalKeydown, true);
});
</script>

<template>
  <div class="tm-proc" data-testid="tm-processes" :inert="anyModalOpen">
    <div class="tm-proc-toolbar">
      <label class="tm-search">
        <Icon name="search" :size="15" />
        <input
          type="search"
          data-testid="tm-search"
          :value="search"
          :placeholder="t('搜索进程名、PID 或用户')"
          :aria-label="t('搜索进程名、PID 或用户')"
          @input="emit('update:search', ($event.target as HTMLInputElement).value)"
        />
      </label>
      <div class="tm-scope" role="group" :aria-label="t('进程')">
        <button
          type="button"
          data-testid="tm-scope-all"
          :class="{ active: scope === 'all' }"
          :aria-pressed="scope === 'all'"
          @click="emit('update:scope', 'all')"
        >{{ t('全部') }}</button>
        <button
          type="button"
          data-testid="tm-scope-mine"
          :class="{ active: scope === 'mine' }"
          :aria-pressed="scope === 'mine'"
          @click="emit('update:scope', 'mine')"
        >{{ t('仅我的进程') }}</button>
      </div>
      <div class="tm-proc-actions">
        <select
          class="tm-refresh-select"
          data-testid="tm-refresh-rate"
          :aria-label="t('刷新频率')"
          :value="refreshMs"
          @change="emit('update:refreshMs', Number(($event.target as HTMLSelectElement).value))"
        >
          <option :value="1000">{{ t('高 (1s)') }}</option>
          <option :value="2000">{{ t('正常 (2s)') }}</option>
          <option :value="5000">{{ t('低 (5s)') }}</option>
          <option :value="0">{{ t('暂停') }}</option>
        </select>
        <button
          type="button"
          class="icon-button"
          data-testid="tm-refresh"
          :title="t('立即刷新')"
          :aria-label="t('立即刷新')"
          :disabled="!connected || disabled || sampling"
          @click="emit('refresh')"
        >
          <Icon name="refresh" :size="16" :class="{ spinning: sampling }" />
        </button>
      </div>
    </div>

    <div v-if="snapshot?.hidePid" class="tm-banner info" role="status">
      <Icon name="info" :size="14" />
      <span>{{ t('服务器配置了 /proc hidepid，仅显示当前可见进程。') }}</span>
    </div>
    <div v-if="actionMessage" class="tm-banner" :class="{ error: actionMessage.error }" role="status" data-testid="tm-action-message">
      <Icon :name="actionMessage.error ? 'alert' : 'check'" :size="14" />
      <span>{{ actionMessage.text }}</span>
    </div>

    <div class="tm-table-shell">
      <div ref="scrollEl" class="tm-table-body" tabindex="0" @scroll="onScroll">
        <div class="tm-table-head" role="row">
          <button type="button" class="tm-th col-name" :class="sortArrow('name')" data-testid="tm-sort-name" @click="toggleSort('name')">
            <span class="tm-th-label">{{ t('进程名') }}</span>
          </button>
          <button type="button" class="tm-th col-pid" :class="sortArrow('pid')" data-testid="tm-sort-pid" @click="toggleSort('pid')">
            <span class="tm-th-label">{{ t('PID') }}</span>
          </button>
          <button type="button" class="tm-th col-user" :class="sortArrow('username')" data-testid="tm-sort-username" @click="toggleSort('username')">
            <span class="tm-th-label">{{ t('用户') }}</span>
          </button>
          <button type="button" class="tm-th col-state" :class="sortArrow('state')" data-testid="tm-sort-state" @click="toggleSort('state')">
            <span class="tm-th-label">{{ t('状态') }}</span>
          </button>
          <button type="button" class="tm-th col-metric" :class="sortArrow('cpuPercent')" data-testid="tm-sort-cpu" @click="toggleSort('cpuPercent')">
            <strong class="tm-th-stat">{{ snapshot ? `${Math.round(snapshot.summary.cpuPercent)}%` : '—' }}</strong>
            <span class="tm-th-label">{{ t('CPU') }}</span>
          </button>
          <button type="button" class="tm-th col-metric" :class="sortArrow('memoryBytes')" data-testid="tm-sort-memory" @click="toggleSort('memoryBytes')">
            <strong class="tm-th-stat">{{ snapshot ? `${Math.round(snapshot.summary.memoryPercent)}%` : '—' }}</strong>
            <span class="tm-th-label">{{ t('内存') }}</span>
          </button>
          <button type="button" class="tm-th col-metric" :class="sortArrow('diskBytesPerSec')" data-testid="tm-sort-disk" @click="toggleSort('diskBytesPerSec')">
            <strong class="tm-th-stat">{{ snapshot ? `${Math.round(snapshot.summary.diskPercent)}%` : '—' }}</strong>
            <span class="tm-th-label">{{ t('磁盘') }}</span>
          </button>
          <button type="button" class="tm-th col-metric" :class="sortArrow('netBytesPerSec')" data-testid="tm-sort-net" @click="toggleSort('netBytesPerSec')">
            <strong class="tm-th-stat">{{ snapshot ? `${Math.round(snapshot.summary.netPercent)}%` : '—' }}</strong>
            <span class="tm-th-label">{{ t('网络') }}</span>
          </button>
        </div>

        <div v-if="!snapshot && sampling" class="tm-empty" role="status">
          <Icon name="refresh" :size="18" class="spinning" />
          <span>{{ t('正在采集进程与性能数据…') }}</span>
        </div>
        <div v-else-if="!filteredAndSorted.length" class="tm-empty">
          <Icon name="list" :size="20" />
          <span>{{ t('没有匹配的进程') }}</span>
        </div>
        <template v-else>
          <div :style="{ height: `${topSpacer}px` }" aria-hidden="true" />
          <div
            v-for="proc in visibleRows"
            :key="procKey(proc)"
            class="tm-row"
            :class="{ selected: selectedKey === procKey(proc), own: proc.isOwn }"
            :data-testid="`tm-row-${proc.pid}`"
            :data-pid="proc.pid"
            role="row"
            @click="selectedKey = procKey(proc)"
            @contextmenu="openContextMenu($event, proc)"
          >
            <div class="tm-cell col-name" :title="proc.command || proc.name">
              <span class="tm-proc-dot" :class="{ own: proc.isOwn }" />
              <span class="tm-proc-name">{{ proc.name || '—' }}</span>
            </div>
            <div class="tm-cell col-pid mono">{{ proc.pid }}</div>
            <div class="tm-cell col-user" :title="`${proc.username} (UID ${proc.uid})`">{{ proc.username }}</div>
            <div class="tm-cell col-state">{{ stateLabel(proc.state) }}</div>
            <div class="tm-cell col-metric mono" :style="cpuHeatStyle(proc.cpuPercent)">{{ formatCpu(proc.cpuPercent) }}</div>
            <div class="tm-cell col-metric mono" :style="memHeatStyle(proc.memoryBytes)">{{ formatMem(proc.memoryBytes) }}</div>
            <div
              class="tm-cell col-metric mono"
              :class="{ unavailable: proc.diskBytesPerSec === null }"
              :data-testid="`tm-disk-${proc.pid}`"
              :style="diskHeatStyle(proc.diskBytesPerSec)"
              :title="diskTitle(proc)"
            >{{ formatDiskRate(proc.diskBytesPerSec) }}</div>
            <div
              class="tm-cell col-metric mono"
              :class="{ unavailable: proc.netBytesPerSec === null }"
              :data-testid="`tm-net-${proc.pid}`"
              :style="netHeatStyle(proc.netBytesPerSec)"
              :title="netTitle(proc)"
            >{{ formatNetRate(proc.netBytesPerSec) }}</div>
          </div>
          <div :style="{ height: `${bottomSpacer}px` }" aria-hidden="true" />
        </template>
      </div>
    </div>

    <footer class="tm-proc-footer">
      <span>
        {{ snapshot
          ? (filteredAndSorted.length === snapshot.processes.length
            ? t('总计 {count} 个进程', { count: snapshot.processes.length })
            : t('显示 {shown} / {total} 个进程', { shown: filteredAndSorted.length, total: snapshot.processes.length }))
          : '—' }}
      </span>
      <span v-if="snapshot && snapshot.sampleCount < 2" class="tm-hint">{{ t('等待第 2 次采样以计算速率…') }}</span>
      <span v-else-if="snapshot">{{ t('当前用户 {0}', { 0: snapshot.currentUser }) }} · {{ t('采样模式：{mode}', { mode: snapshot.collectorMode }) }}</span>
    </footer>

    <Teleport to="body">
      <div
        v-if="menu"
        ref="menuEl"
        class="tm-context"
        data-testid="tm-context-menu"
        role="menu"
        :aria-label="t('进程操作菜单')"
        :style="{ left: `${menu.x}px`, top: `${menu.y}px` }"
        @pointerdown.stop
      >
        <div class="tm-context-title">{{ menu.process.name }} · PID {{ menu.process.pid }}</div>
        <button
          type="button"
          class="tm-context-item danger"
          data-testid="tm-menu-stop"
          role="menuitem"
          :disabled="disabled || preparingPid !== null"
          @click="requestStop(menu.process)"
        >
          <Icon name="power" :size="14" />
          <span>{{ t('结束进程') }}</span>
        </button>
        <button
          type="button"
          class="tm-context-item"
          data-testid="tm-menu-copy-pid"
          role="menuitem"
          @click="copyText(String(menu.process.pid), t('已复制 PID {pid}', { pid: menu.process.pid }))"
        >
          <Icon name="copy" :size="14" />
          <span>{{ t('复制 PID') }}</span>
        </button>
        <button
          type="button"
          class="tm-context-item"
          data-testid="tm-menu-copy-cmd"
          role="menuitem"
          :disabled="!menu.process.command"
          @click="copyText(menu.process.command, t('已复制命令行'))"
        >
          <Icon name="file-text" :size="14" />
          <span>{{ t('复制命令行') }}</span>
        </button>
      </div>

      <div v-if="otherUserNotice" class="modal-backdrop" @click.self="dismissOtherUserNotice()">
        <section ref="otherModalEl" class="modal tm-modal" data-testid="tm-other-user-dialog" role="alertdialog" aria-modal="true" aria-labelledby="tm-other-user-title">
          <span class="modal-icon amber"><Icon name="lock" :size="24" /></span>
          <h2 id="tm-other-user-title">{{ t('无法关闭其他用户的进程') }}</h2>
          <p>{{ t('当前登录用户为 {me}，进程 {name}（PID {pid}）属于用户 {owner}。无权关闭其他用户的进程。', {
            me: snapshot?.currentUser || '—',
            name: otherUserNotice.name,
            pid: otherUserNotice.pid,
            owner: otherUserNotice.username,
          }) }}</p>
          <div class="modal-actions">
            <button ref="otherNoticeBtn" type="button" class="button primary" data-testid="tm-other-user-ok" @click="dismissOtherUserNotice()">{{ t('知道了') }}</button>
          </div>
        </section>
      </div>

      <div v-if="stopPreview" class="modal-backdrop" @click.self="dismissStopModal()">
        <section ref="stopModal" class="modal tm-modal tm-stop-modal" data-testid="tm-stop-dialog" role="alertdialog" aria-modal="true" aria-labelledby="tm-stop-title">
          <h2 id="tm-stop-title">{{ t('结束此进程？') }}</h2>
          <dl class="confirmation-details">
            <div><dt>{{ t('PID') }}</dt><dd>{{ stopPreview.pid }}</dd></div>
            <div><dt>{{ t('进程名') }}</dt><dd>{{ stopPreview.name }}</dd></div>
            <div><dt>{{ t('所属用户') }}</dt><dd>{{ stopPreview.username }}</dd></div>
            <div v-if="stopPreview.command"><dt>{{ t('命令行') }}</dt><dd class="tm-stop-cmd" :title="stopPreview.command">{{ stopPreview.command }}</dd></div>
          </dl>
          <p class="tm-stop-desc">{{ t('正常结束允许进程自行清理；立即结束会立即停止进程。仅操作当前 PID。') }}</p>
          <p v-if="stopExpired" class="confirmation-warning" role="status">{{ t('结束进程确认已过期，请重新确认') }}</p>
          <div class="modal-actions">
            <button type="button" class="button secondary" data-testid="tm-stop-cancel" :disabled="stopping" @click="dismissStopModal()">{{ t('取消') }}</button>
            <button type="button" class="button primary" data-testid="tm-stop-terminate" :disabled="stopping || stopExpired || !connected || disabled" @click="confirmStop('terminate')">{{ t('正常结束') }}</button>
            <button type="button" class="button danger" data-testid="tm-stop-kill" :disabled="stopping || stopExpired || !connected || disabled" @click="confirmStop('kill')">{{ t('立即结束') }}</button>
          </div>
        </section>
      </div>
    </Teleport>
  </div>
</template>

<style scoped>
.tm-proc { display: flex; flex-direction: column; flex: 1; min-height: 0; gap: 10px; }
.tm-proc-toolbar { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; flex-shrink: 0; }
.tm-search { display: flex; align-items: center; gap: 8px; flex: 1; min-width: 200px; max-width: 380px; padding: 0 11px; height: 34px; border-radius: var(--radius-sm); border: 1px solid var(--surface-border); background: var(--surface-input); color: var(--text-subtle); }
.tm-search input { border: 0; background: transparent; color: var(--text); font-size: 12.5px; width: 100%; outline: none; }
.tm-scope { display: inline-flex; padding: 2px; border-radius: 999px; background: var(--segment-bg, var(--surface-soft)); border: 1px solid var(--line); }
.tm-scope button { border: 0; background: transparent; color: var(--text-secondary); font-size: 12px; padding: 4px 12px; border-radius: 999px; cursor: pointer; font-weight: 500; }
.tm-scope button.active { background: var(--segment-active-bg, var(--primary-bg)); color: var(--segment-active-fg, var(--primary-fg)); box-shadow: var(--segment-active-shadow, none); font-weight: 600; }
.tm-proc-actions { display: flex; align-items: center; gap: 6px; margin-left: auto; }
.tm-refresh-select { height: 32px; padding: 0 10px; border-radius: var(--radius-sm); border: 1px solid var(--surface-border); background: var(--surface-input); color: var(--text); font-size: 12px; }
.tm-banner { display: flex; align-items: center; gap: 8px; padding: 7px 12px; border-radius: var(--radius-sm); font-size: 12px; flex-shrink: 0; background: var(--green-soft); color: var(--green); border: 1px solid var(--green-border); }
.tm-banner.info { background: var(--accent-soft); color: var(--blue); border-color: var(--accent-border); }
.tm-banner.error { background: var(--red-soft); color: var(--red); border-color: var(--red-border); }

.tm-table-shell { flex: 1; min-height: 0; display: flex; flex-direction: column; border: 1px solid var(--line); border-radius: var(--radius-md); background: var(--surface); overflow: hidden; }
.tm-table-body { flex: 1; min-height: 0; overflow: auto; overscroll-behavior: contain; outline: none; }
.tm-table-head { position: sticky; top: 0; z-index: 2; display: grid; grid-template-columns: minmax(190px, 2.2fr) 76px minmax(92px, 1fr) 72px 88px 104px 102px 102px; min-width: 826px; border-bottom: 1px solid var(--line); background: var(--surface-soft); }
.tm-th { display: flex; flex-direction: column; justify-content: flex-end; align-items: flex-end; gap: 1px; padding: 8px 10px; border: 0; border-right: 1px solid var(--line); background: transparent; color: var(--text-subtle); cursor: pointer; text-align: right; position: relative; min-width: 0; }
.tm-th:last-child { border-right: 0; }
.tm-th.col-name, .tm-th.col-user, .tm-th.col-state { align-items: flex-start; text-align: left; }
.tm-th:hover { background: var(--accent-soft); color: var(--text); }
.tm-th.asc::after, .tm-th.desc::after { content: ''; position: absolute; top: 5px; left: 50%; width: 5px; height: 5px; border-right: 1.5px solid var(--blue); border-bottom: 1.5px solid var(--blue); }
.tm-th.desc::after { transform: translateX(-50%) rotate(45deg); }
.tm-th.asc::after { transform: translateX(-50%) rotate(-135deg); top: 8px; }
.tm-th-stat { font-size: 16px; font-weight: 700; color: var(--text); line-height: 1.15; font-variant-numeric: tabular-nums; }
.tm-th-label { font-size: 11px; font-weight: 600; white-space: nowrap; }

.tm-row { display: grid; grid-template-columns: minmax(190px, 2.2fr) 76px minmax(92px, 1fr) 72px 88px 104px 102px 102px; min-width: 826px; height: 36px; border-bottom: 1px solid var(--line); align-items: stretch; cursor: default; user-select: none; }
.tm-row:hover { background: var(--accent-soft); }
.tm-row.selected { background: color-mix(in srgb, var(--blue) 14%, transparent); box-shadow: inset 2px 0 0 var(--blue); }
.tm-cell { display: flex; align-items: center; padding: 0 10px; font-size: 12px; color: var(--text); min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; border-right: 1px solid color-mix(in srgb, var(--line) 65%, transparent); }
.tm-cell:last-child { border-right: 0; }
.tm-cell.col-pid, .tm-cell.col-metric { justify-content: flex-end; text-align: right; }
.tm-cell.mono { font-family: var(--font-mono); font-variant-numeric: tabular-nums; }
.tm-cell.unavailable { color: var(--text-subtle); opacity: 0.72; }
.tm-proc-dot { width: 6px; height: 6px; border-radius: 50%; background: var(--text-subtle); opacity: 0.35; margin-right: 8px; flex-shrink: 0; }
.tm-proc-dot.own { background: var(--blue); opacity: 0.9; }
.tm-proc-name { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-weight: 500; }

.tm-empty { display: flex; align-items: center; justify-content: center; gap: 10px; padding: 56px 20px; color: var(--text-subtle); font-size: 13px; }
.tm-proc-footer { display: flex; align-items: center; justify-content: space-between; gap: 12px; font-size: 11.5px; color: var(--text-subtle); flex-shrink: 0; }
.tm-hint { color: var(--blue); }

.tm-context { position: fixed; z-index: 60; min-width: 196px; max-width: 280px; padding: 5px; border-radius: var(--radius-md); border: 1px solid var(--surface-border); background: var(--modal-surface, var(--surface)); box-shadow: var(--shadow-elevated); display: flex; flex-direction: column; gap: 2px; }
.tm-context-title { padding: 6px 10px; font-size: 11px; font-weight: 600; color: var(--text-subtle); border-bottom: 1px solid var(--line); margin-bottom: 3px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.tm-context-item { display: flex; align-items: center; gap: 8px; padding: 7px 10px; border: 0; border-radius: var(--radius-sm); background: transparent; color: var(--text); font-size: 12.5px; cursor: pointer; text-align: left; }
.tm-context-item:hover:not(:disabled) { background: var(--accent-soft); color: var(--blue); }
.tm-context-item.danger:hover:not(:disabled) { background: var(--red-soft); color: var(--red); }
.tm-context-item:disabled { opacity: 0.45; cursor: not-allowed; }

.tm-modal { width: 460px; max-width: calc(100vw - 32px); }
.tm-stop-modal { width: 490px; }
.tm-stop-desc { font-size: 12.5px; color: var(--text-secondary); margin-top: 12px; line-height: 1.5; }
.tm-stop-cmd { font-family: var(--font-mono); font-size: 11.5px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; max-width: 320px; }
.modal-icon.amber { background: var(--amber-soft); color: var(--amber); border: 1px solid var(--amber-border); }
</style>
