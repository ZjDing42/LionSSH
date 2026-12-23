<script setup lang="ts">
import { computed, onUnmounted, reactive, ref, watch } from 'vue';
import Icon from './Icon.vue';
import TaskManagerProcesses from './TaskManagerProcesses.vue';
import TaskManagerPerformance from './TaskManagerPerformance.vue';
import { message, t } from '../i18n';
import type { LionApi, Profile, ServerState, TaskManagerSnapshot, TaskManagerUiSnapshot } from '../types';

const props = defineProps<{
  visible: boolean;
  api: LionApi | undefined;
  profileId: string;
  profiles: Profile[];
  states: Record<string, ServerState>;
  disabled: boolean;
  detached?: boolean;
  detachedProfileIds?: string[];
}>();

const emit = defineEmits<{
  back: [];
  connect: [];
  detach: [];
  snapshotChange: [snapshot: TaskManagerUiSnapshot];
}>();

function defaultUi(): TaskManagerUiSnapshot {
  return {
    activeTab: 'processes',
    perfSection: 'cpu',
    cpuView: 'overall',
    scope: 'all',
    search: '',
    sortKey: 'memoryBytes',
    sortDir: 'desc',
    refreshMs: 2000,
  };
}

const uiByProfile = reactive<Record<string, TaskManagerUiSnapshot>>({});
function ensureUi(id: string): TaskManagerUiSnapshot {
  const key = id || '__default__';
  if (!uiByProfile[key]) uiByProfile[key] = defaultUi();
  return uiByProfile[key];
}

const ui = computed(() => ensureUi(props.profileId));

const snapshots = reactive<Record<string, TaskManagerSnapshot | null>>({});
const errors = reactive<Record<string, string>>({});
const sampling = ref(false);

let pollTimer: ReturnType<typeof setTimeout> | undefined;
let pollGeneration = 0;
let disposed = false;

const detachedSet = computed(() => new Set(props.detachedProfileIds || []));
const isDetachedProfile = (id: string) => !props.detached && detachedSet.value.has(id);
const profile = computed(() => props.profiles.find(item => item.id === props.profileId));
const connected = computed(() => props.states[props.profileId]?.status === 'connected');
const connectionActive = computed(() => ['connecting', 'connected', 'reconnecting', 'disconnecting'].includes(props.states[props.profileId]?.status || ''));
const available = computed(() => Boolean(props.api?.sampleTaskManager));
const currentSnapshot = computed(() => snapshots[props.profileId] || null);
const currentError = computed(() => errors[props.profileId] || '');

function cleanError(error: unknown) {
  return (error instanceof Error ? error.message : String(error)).replace(/^Error:\s*/, '');
}

function clearPollTimer() {
  if (pollTimer) {
    clearTimeout(pollTimer);
    pollTimer = undefined;
  }
}

function canSample() {
  return Boolean(
    !disposed
    && props.visible
    && props.profileId
    && !isDetachedProfile(props.profileId)
    && connected.value
    && available.value
    && !props.disabled,
  );
}

function shouldLoop() {
  return canSample() && ui.value.refreshMs > 0;
}

async function runSample(scheduleNext: boolean) {
  const targetId = props.profileId;
  if (!targetId || !props.api?.sampleTaskManager || !connected.value || props.disabled || isDetachedProfile(targetId)) {
    return;
  }
  const gen = ++pollGeneration;
  clearPollTimer();
  sampling.value = true;
  try {
    const data = await props.api.sampleTaskManager(targetId);
    if (disposed || gen !== pollGeneration) return;
    snapshots[targetId] = data;
    delete errors[targetId];
    if (scheduleNext && shouldLoop()) {
      const delay = data.sampleCount === 1 ? 600 : ensureUi(targetId).refreshMs;
      pollTimer = setTimeout(() => { void runSample(true); }, delay);
    }
  } catch (error) {
    if (disposed || gen !== pollGeneration) return;
    errors[targetId] = cleanError(error);
    if (scheduleNext && shouldLoop()) {
      pollTimer = setTimeout(() => { void runSample(true); }, Math.max(2000, ensureUi(targetId).refreshMs));
    }
  } finally {
    if (gen === pollGeneration) sampling.value = false;
  }
}

function restartPolling() {
  clearPollTimer();
  pollGeneration += 1;
  sampling.value = false;
  if (!canSample()) return;
  delete errors[props.profileId];
  if (shouldLoop()) {
    void runSample(true);
  } else if (!snapshots[props.profileId]) {
    // Take one initial sample even when refresh is paused so empty views are populated.
    void runSample(false);
  }
}

function manualRefresh() {
  clearPollTimer();
  pollGeneration += 1;
  void runSample(shouldLoop());
}

function exportSnapshot(profileId = props.profileId): TaskManagerUiSnapshot {
  return { ...ensureUi(profileId) };
}

function restoreSnapshot(profileId: string, snapshot: unknown) {
  if (!snapshot || typeof snapshot !== 'object') return;
  const target = ensureUi(profileId);
  const s = snapshot as Partial<TaskManagerUiSnapshot>;
  if (s.activeTab === 'processes' || s.activeTab === 'performance') target.activeTab = s.activeTab;
  if (typeof s.perfSection === 'string' && s.perfSection) target.perfSection = s.perfSection;
  if (s.cpuView === 'overall' || s.cpuView === 'cores') target.cpuView = s.cpuView;
  if (s.scope === 'all' || s.scope === 'mine') target.scope = s.scope;
  if (typeof s.search === 'string') target.search = s.search;
  if (s.sortKey && ['name', 'pid', 'username', 'state', 'cpuPercent', 'memoryBytes', 'diskBytesPerSec', 'netBytesPerSec'].includes(s.sortKey)) {
    target.sortKey = s.sortKey;
  }
  if (s.sortDir === 'asc' || s.sortDir === 'desc') target.sortDir = s.sortDir;
  if (typeof s.refreshMs === 'number' && [0, 1000, 2000, 5000].includes(s.refreshMs)) target.refreshMs = s.refreshMs;
}

function updateUi<K extends keyof TaskManagerUiSnapshot>(key: K, value: TaskManagerUiSnapshot[K]) {
  const target = ensureUi(props.profileId);
  target[key] = value;
  if (props.detached) emit('snapshotChange', exportSnapshot(props.profileId));
}

// Invalidate inactive profiles too. A paused view still needs a fresh baseline on reconnect.
watch(() => Object.keys(snapshots).filter(id => props.states[id]?.status !== 'connected'), ids => {
  for (const id of ids) {
    delete snapshots[id];
    delete errors[id];
  }
}, { flush: 'sync' });

watch(
  () => [props.visible, props.profileId, connected.value, props.disabled, isDetachedProfile(props.profileId), ui.value.refreshMs] as const,
  ([visible, profileId, isConnected, isDisabled, isDetached]) => {
    if (!isConnected && profileId) {
      delete errors[profileId];
    }
    if (visible && profileId && isConnected && !isDisabled && !isDetached) {
      restartPolling();
    } else {
      clearPollTimer();
      pollGeneration += 1;
      sampling.value = false;
    }
  },
  { immediate: true },
);

watch(() => props.profiles.map(p => p.id), ids => {
  for (const id of Object.keys(snapshots)) {
    if (!ids.includes(id)) {
      delete snapshots[id];
      delete errors[id];
      delete uiByProfile[id];
    }
  }
});

onUnmounted(() => {
  disposed = true;
  clearPollTimer();
  pollGeneration += 1;
});

defineExpose({ exportSnapshot, restoreSnapshot });
</script>

<template>
  <section class="tasks-page" :class="{ 'detached-mode': detached }" data-testid="tasks-page">
    <div v-if="!detached" class="tool-page-toolbar">
      <button class="button secondary small" data-testid="tasks-back" @click="$emit('back')">
        <Icon name="back" :size="16" />{{ t('返回工作台') }}
      </button>
      <button
        v-if="profile && api?.openDetachedWindow"
        class="button secondary small tool-detach-button"
        data-testid="tasks-detach"
        :disabled="disabled"
        @click="$emit('detach')"
      >
        <Icon name="popout" :size="15" />{{ t('在独立窗口打开') }}
      </button>
    </div>

    <div v-if="profile && !connected" class="terminal-connection-note" data-testid="tasks-connection-note" role="status">
      <Icon name="info" :size="16" />
      <span>{{ t('已连接服务器后开始实时采集。') }}</span>
      <button v-if="!connectionActive" class="button secondary small" :disabled="disabled" @click="$emit('connect')">
        <Icon name="link" :size="14" />{{ t('连接设备') }}
      </button>
      <span v-else>{{ t(props.states[profileId]?.status === 'disconnecting' ? '正在断开连接' : '正在连接') }}</span>
    </div>

    <div v-if="!available" class="terminal-error" role="alert">
      <Icon name="alert" :size="16" />
      <span>{{ t('当前界面未连接支持任务管理器的桌面后台。') }}</span>
    </div>

    <div v-else-if="currentError" class="terminal-error" data-testid="tasks-error" role="alert">
      <Icon name="alert" :size="16" />
      <span>{{ message(currentError) }}</span>
      <button class="text-button" @click="manualRefresh">{{ t('重试') }}</button>
    </div>

    <div v-if="!profile" class="tasks-empty card">
      <Icon name="server" :size="28" />
      <h2>{{ t('先选择一台服务器') }}</h2>
    </div>

    <div v-else class="tasks-workspace card">
      <nav class="tasks-sidebar" role="tablist" :aria-label="t('任务管理器')">
        <button
          type="button"
          class="tasks-nav-item"
          :class="{ active: ui.activeTab === 'processes' }"
          data-testid="tm-tab-processes"
          role="tab"
          :aria-selected="ui.activeTab === 'processes'"
          @click="updateUi('activeTab', 'processes')"
        >
          <Icon name="list" :size="18" />
          <span>{{ t('进程') }}</span>
        </button>
        <button
          type="button"
          class="tasks-nav-item"
          :class="{ active: ui.activeTab === 'performance' }"
          data-testid="tm-tab-performance"
          role="tab"
          :aria-selected="ui.activeTab === 'performance'"
          @click="updateUi('activeTab', 'performance')"
        >
          <Icon name="gauge" :size="18" />
          <span>{{ t('性能') }}</span>
        </button>
      </nav>

      <div class="tasks-content">
        <TaskManagerProcesses
          v-show="ui.activeTab === 'processes'"
          :api="api"
          :profile-id="profileId"
          :visible="visible && ui.activeTab === 'processes'"
          :connected="connected"
          :disabled="disabled"
          :snapshot="currentSnapshot"
          :sampling="sampling"
          :scope="ui.scope"
          :search="ui.search"
          :sort-key="ui.sortKey"
          :sort-dir="ui.sortDir"
          :refresh-ms="ui.refreshMs"
          @update:scope="updateUi('scope', $event)"
          @update:search="updateUi('search', $event)"
          @update:sort-key="updateUi('sortKey', $event)"
          @update:sort-dir="updateUi('sortDir', $event)"
          @update:refresh-ms="updateUi('refreshMs', $event)"
          @refresh="manualRefresh"
        />
        <TaskManagerPerformance
          v-show="ui.activeTab === 'performance'"
          :snapshot="currentSnapshot"
          :sampling="sampling"
          :connected="connected"
          :section="ui.perfSection"
          :cpu-view="ui.cpuView"
          @update:section="updateUi('perfSection', $event)"
          @update:cpu-view="updateUi('cpuView', $event)"
        />
      </div>
    </div>
  </section>
</template>

<style scoped>
.tasks-workspace { display: grid; grid-template-columns: 158px minmax(0, 1fr); flex: 1; min-height: 0; overflow: hidden; }
.tasks-sidebar { display: flex; flex-direction: column; gap: 4px; padding: 12px 10px; border-right: 1px solid var(--line); background: var(--surface-soft); }
.tasks-nav-item { display: flex; align-items: center; gap: 10px; padding: 9px 12px; border: 1px solid transparent; border-radius: var(--radius-sm); background: transparent; color: var(--text-secondary); font-size: 13px; font-weight: 500; cursor: pointer; text-align: left; }
.tasks-nav-item:hover { background: var(--nav-hover-bg, var(--accent-soft)); color: var(--text); }
.tasks-nav-item.active { background: var(--nav-active-bg, var(--accent-soft)); border-color: var(--nav-active-border, var(--accent-border)); color: var(--blue); font-weight: 600; box-shadow: var(--nav-active-shadow, none); }
.tasks-content { display: flex; flex-direction: column; min-width: 0; min-height: 0; padding: 14px 16px 12px; overflow: hidden; }
.tasks-empty { display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 12px; flex: 1; color: var(--text-subtle); }

@media (max-width: 820px) {
  .tasks-workspace { grid-template-columns: 1fr; grid-template-rows: auto minmax(0, 1fr); }
  .tasks-sidebar { flex-direction: row; border-right: 0; border-bottom: 1px solid var(--line); padding: 8px 10px; }
}
</style>
