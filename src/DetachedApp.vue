<script setup lang="ts">
import { computed, defineAsyncComponent, onMounted, onUnmounted, reactive, ref, watch } from 'vue';
import Icon from './components/Icon.vue';
import AppBackground from './components/AppBackground.vue';
import { cachedTheme, writeAppearanceCache } from './appearance-bootstrap';
import { useAppearance } from './useAppearance';
import { api as desktopApi } from './api';
import { applyLanguage, language, message, resolveLanguage, t } from './i18n';
import type { DetachedKind, DetachedSnapshotEnvelope, LanguageState, Profile, ServerState, ShutdownNotice, ThemeState } from './types';

const props = defineProps<{ kind: DetachedKind; profileId: string }>();
const api = window.lion ?? desktopApi;
const TerminalWorkspace = defineAsyncComponent(() => import('./components/TerminalWorkspace.vue'));
const FileWorkspace = defineAsyncComponent(() => import('./components/FileWorkspace.vue'));
const TaskManagerWorkspace = defineAsyncComponent(() => import('./components/TaskManagerWorkspace.vue'));

const systemTheme = window.matchMedia('(prefers-color-scheme: dark)');
const theme = ref<ThemeState>(api?.initialTheme || cachedTheme());
const { imageUrl: backgroundUrl, receive: receiveAppearance } = useAppearance(api, theme);
let themeRevision = 0;
let languageRevision = 0;
let disposed = false;

const profiles = ref<Profile[]>([]);
const states = reactive<Record<string, ServerState>>({});
const shutdown = ref<ShutdownNotice | null>(null);
const loading = ref(true);
const startupError = ref('');
const connectNotice = ref('');
const flushing = ref(false);
const reviewing = ref(false);
const workspaceRef = ref<{
  saveUnsaved?: (id?: string) => Promise<void>;
  exportSnapshot?: (id?: string) => unknown;
  restoreSnapshot?: (id: string, snap: unknown) => unknown;
  settleSaves?: (id?: string) => Promise<void>;
} | null>(null);
let pendingEnvelope: DetachedSnapshotEnvelope | null = null;
let snapshotApplied = false;

const profile = computed(() => profiles.value.find(item => item.id === props.profileId));
const TRUST_STATUSES = new Set(['awaiting-trust', 'awaiting-host-key', 'waiting-host-key', 'host-key']);
const awaitingTrust = computed(() => TRUST_STATUSES.has(states[props.profileId]?.status || ''));
const needsMainWindow = computed(() =>
  awaitingTrust.value
  || /密码|口令|凭据|指纹|password|passphrase|credential|host key|fingerprint/i.test(connectNotice.value),
);

function cleanError(error: unknown) {
  return (error instanceof Error ? error.message : String(error)).replace(/^Error:\s*/, '');
}
function applyTheme(next: ThemeState) {
  themeRevision += 1;
  theme.value = next;
  writeAppearanceCache('lion-theme', next.preference);
}
function receiveLanguage(next: LanguageState) {
  languageRevision += 1;
  applyLanguage(next);
  syncTitle();
}
function syncTitle() {
  const name = profile.value?.name || props.profileId;
  const suffix = props.kind === 'terminal' ? t('终端') : props.kind === 'files' ? t('文件管理器') : t('任务管理器');
  document.title = name ? `${name} - ${suffix}` : 'Lion SSH';
}
function systemThemeChanged(event: MediaQueryListEvent) {
  if (theme.value.preference === 'system') {
    applyTheme({ preference: 'system', resolved: event.matches ? 'dark' : 'light' });
  }
}
function systemLanguageChanged() {
  if (language.value.preference === 'system') {
    applyLanguage({ preference: 'system', resolved: resolveLanguage('system') });
    syncTitle();
  }
}
async function tryApplyPendingSnapshot() {
  if (snapshotApplied || !pendingEnvelope || !workspaceRef.value?.restoreSnapshot) return;
  const envelope = pendingEnvelope;
  snapshotApplied = true;
  pendingEnvelope = null;
  await Promise.resolve(workspaceRef.value.restoreSnapshot(props.profileId, envelope.snapshot));
  if (!disposed) {
    void api?.commitDetachedSnapshot?.(props.kind, props.profileId, envelope.revision).catch(() => {});
  }
}
function handleSnapshotChange(snapshot: unknown) {
  if (!api?.saveDetachedSnapshot || disposed || loading.value || reviewing.value) return;
  if (pendingEnvelope && !snapshotApplied) return;
  void api.saveDetachedSnapshot(snapshot).catch(() => {});
}
async function handleFlush(token: string, save = false) {
  flushing.value = true;
  let snapshot: unknown;
  try {
    await workspaceRef.value?.settleSaves?.(props.profileId);
    let saveError: string | undefined;
    if (save) {
      try { await workspaceRef.value?.saveUnsaved?.(props.profileId); }
      catch (error) { saveError = cleanError(error); }
    }
    if (workspaceRef.value?.exportSnapshot && (snapshotApplied || !pendingEnvelope)) {
      snapshot = workspaceRef.value.exportSnapshot(props.profileId);
      if (saveError && snapshot && typeof snapshot === 'object') {
        snapshot = { ...snapshot, saveError };
      }
    }
  } catch (error) {
    connectNotice.value = cleanError(error);
  }
  try {
    await api?.ackDetachedFlush?.(token, snapshot);
  } catch (error) {
    connectNotice.value = cleanError(error);
  } finally {
    flushing.value = false;
  }
}
async function initialize() {
  loading.value = true;
  startupError.value = '';
  const startingThemeRevision = themeRevision;
  const startingLanguageRevision = languageRevision;
  try {
    if (!api) throw Error('独立窗口界面未连接桌面后台。');
    const [initial, envelope] = await Promise.all([
      api.getInitial(),
      api.peekDetachedSnapshot ? api.peekDetachedSnapshot(props.kind, props.profileId) : Promise.resolve(null),
    ]);
    if (disposed) return;
    profiles.value = initial.profiles;
    for (const state of initial.states || []) {
      if (!states[state.profileId] || (state.revision ?? 0) > (states[state.profileId]?.revision ?? 0)) {
        states[state.profileId] = state;
      }
    }
    if (initial.theme && themeRevision === startingThemeRevision) applyTheme(initial.theme);
    receiveAppearance(initial.appearance);
    if (initial.language && languageRevision === startingLanguageRevision) receiveLanguage(initial.language);
    if (initial.shutdown) shutdown.value = initial.shutdown;
    pendingEnvelope = envelope ?? null;
    snapshotApplied = false;
    loading.value = false;
    syncTitle();
    void tryApplyPendingSnapshot();
  } catch (error) {
    if (!disposed) startupError.value = cleanError(error);
  }
}
async function requestConnection(target: Profile) {
  if (!api?.connect) return;
  connectNotice.value = '';
  try {
    await api.connect(target.id);
  } catch (error) {
    if (!disposed) connectNotice.value = cleanError(error);
  }
}
function focusMain() {
  void api?.focusMainWindow?.().catch(() => {});
}

watch(workspaceRef, () => { void tryApplyPendingSnapshot(); }, { flush: 'post' });
watch(() => profile.value?.name, () => { syncTitle(); });
watch(() => states[props.profileId]?.status, status => {
  if (status === 'connected') connectNotice.value = '';
});

let removeState: (() => void) | undefined;
let removeTheme: (() => void) | undefined;
let removeLanguage: (() => void) | undefined;
let removeShutdown: (() => void) | undefined;
let removeFlush: (() => void) | undefined;
let removeCloseRequest: (() => void) | undefined;
let removeDraftReview: (() => void) | undefined;
let removeProfileUpdated: (() => void) | undefined;

onMounted(() => {
  applyTheme(api?.initialTheme || theme.value);
  applyLanguage(api?.initialLanguage || language.value);
  systemTheme.addEventListener('change', systemThemeChanged);
  window.addEventListener('languagechange', systemLanguageChanged);
  if (api) {
    removeTheme = api.onTheme?.(applyTheme);
    removeLanguage = api.onLanguage?.(receiveLanguage);
    removeShutdown = api.onShutdown?.(notice => { shutdown.value = notice; });
    removeState = api.onState(state => {
      states[state.profileId] = state;
      if (state.profileId === props.profileId && state.status === 'connected') connectNotice.value = '';
    });
    removeProfileUpdated = api.onProfileUpdated?.(updated => {
      if (updated.id !== props.profileId) return;
      const index = profiles.value.findIndex(item => item.id === updated.id);
      if (index >= 0) profiles.value[index] = updated;
      else profiles.value = [updated];
      syncTitle();
    });
    removeFlush = api.onDetachedFlush?.(req => { void handleFlush(req.token); });
    removeCloseRequest = api.onDetachedCloseRequest?.(req => { void handleFlush(req.token); });
    if (props.kind === 'files') {
      removeDraftReview = api.onDraftReview?.(({ action, token }) => {
        reviewing.value = action !== 'release';
        if (reviewing.value) void handleFlush(token, action === 'save');
      });
    }
  }
  void initialize();
});
onUnmounted(() => {
  disposed = true;
  removeState?.();
  removeTheme?.();
  removeLanguage?.();
  removeShutdown?.();
  removeFlush?.();
  removeCloseRequest?.();
  removeDraftReview?.();
  removeProfileUpdated?.();
  systemTheme.removeEventListener('change', systemThemeChanged);
  window.removeEventListener('languagechange', systemLanguageChanged);
});
</script>

<template>
  <AppBackground :url="backgroundUrl" />
  <main v-if="loading" class="startup-screen" data-testid="detached-loading" :aria-busy="!startupError">
    <section class="startup-panel" :role="startupError ? 'alert' : 'status'" aria-live="polite">
      <div class="startup-mark"><Icon :name="kind === 'terminal' ? 'terminal' : kind === 'files' ? 'folder' : 'gauge'" :size="37" /></div>
      <h1>Lion <span>SSH</span></h1>
      <template v-if="startupError">
        <h2>{{ t('独立窗口连接异常') }}</h2>
        <p class="startup-error">{{ message(startupError) }}</p>
        <button class="button primary" @click="initialize()"><Icon name="refresh" :size="16" />{{ t('重试') }}</button>
      </template>
      <template v-else>
        <span class="startup-spinner" aria-hidden="true" />
        <h2>{{ t('正在恢复独立窗口…') }}</h2>
      </template>
    </section>
  </main>
  <main v-else-if="!profile" class="startup-screen" data-testid="detached-missing">
    <section class="startup-panel" role="alert">
      <div class="startup-mark"><Icon name="alert" :size="37" /></div>
      <h1>Lion <span>SSH</span></h1>
      <h2>{{ t('未找到该服务器配置。') }}</h2>
    </section>
  </main>
  <div v-else class="detached-shell" :inert="Boolean(shutdown) || flushing || reviewing" :aria-busy="Boolean(shutdown) || reviewing">
    <div v-if="connectNotice || awaitingTrust" class="detached-notice" data-testid="detached-connect-notice" role="alert">
      <Icon name="alert" :size="16" />
      <span>{{ connectNotice ? message(connectNotice) : t('需要输入凭据或确认服务器指纹，请前往主窗口完成连接。') }}</span>
      <button v-if="needsMainWindow && api?.focusMainWindow" class="button secondary small" data-testid="detached-focus-main" @click="focusMain()">{{ t('前往主窗口处理') }}</button>
      <button v-if="connectNotice" class="icon-button" :title="t('关闭')" @click="connectNotice = ''"><Icon name="close" :size="15" /></button>
    </div>
    <TerminalWorkspace
      v-if="kind === 'terminal'"
      ref="workspaceRef"
      :detached="true"
      :visible="true"
      :api="api"
      :profile-id="profileId"
      :profiles="profiles"
      :states="states"
      :disabled="Boolean(shutdown)"
      @connect="requestConnection(profile)"
      @snapshot-change="handleSnapshotChange"
    />
    <FileWorkspace
      v-else-if="kind === 'files'"
      ref="workspaceRef"
      :detached="true"
      :visible="true"
      :api="api"
      :profile-id="profileId"
      :profiles="profiles"
      :states="states"
      :disabled="Boolean(shutdown) || flushing || reviewing"
      @connect="requestConnection(profile)"
      @snapshot-change="handleSnapshotChange"
    />
    <TaskManagerWorkspace
      v-else
      ref="workspaceRef"
      :detached="true"
      :visible="true"
      :api="api"
      :profile-id="profileId"
      :profiles="profiles"
      :states="states"
      :disabled="Boolean(shutdown)"
      @connect="requestConnection(profile)"
      @snapshot-change="handleSnapshotChange"
    />
  </div>
</template>
