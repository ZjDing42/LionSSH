import { invoke, isTauri } from '@tauri-apps/api/core';
import type { UnlistenFn } from '@tauri-apps/api/event';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import type { LionApi } from './types';
import { createStateStream } from './state-events';

type BinaryResponse = ArrayBuffer | ArrayBufferView | number[];

export function imageBytes(response: BinaryResponse): Uint8Array<ArrayBuffer> {
  if (Array.isArray(response)) return Uint8Array.from(response);
  if (!ArrayBuffer.isView(response)) return new Uint8Array(response);
  const { buffer, byteOffset, byteLength } = response;
  if (buffer instanceof ArrayBuffer) return new Uint8Array(buffer, byteOffset, byteLength);
  return new Uint8Array(new Uint8Array(buffer, byteOffset, byteLength));
}

/** The web preview may inject a mock; desktop requests always use Tauri IPC. */
function createTauriApi(): LionApi {
  const subscriptions = new Set<() => Promise<void>>();
  const currentWindow = getCurrentWebviewWindow();

  function subscribe<T>(channel: string, callback: (payload: T) => void): () => void {
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    let registration: Promise<void> | undefined;
    const ensureListening = () => {
      if (!registration) {
        registration = currentWindow.listen<T>(channel, event => { if (!disposed) callback(event.payload); })
          .then(remove => { if (disposed) remove(); else unlisten = remove; })
          .catch(error => { registration = undefined; throw error; });
      }
      return registration;
    };
    subscriptions.add(ensureListening);
    // getInitial awaits registrations and reports failures through the startup UI.
    void ensureListening().catch(() => {});
    return () => {
      disposed = true;
      subscriptions.delete(ensureListening);
      unlisten?.();
      unlisten = undefined;
    };
  }

  const request = <T>(method: string, ...args: unknown[]) => {
    // JSON arrays turn undefined into null; omit absent optional credentials.
    while (args.length && args[args.length - 1] === undefined) args.pop();
    return invoke<T>('lion_request', { method, args });
  };
  const detached = currentWindow.label !== 'main';
  const states = createStateStream(
    receive => {
      const unsubscribe = subscribe('lion:state', receive);
      let timer: ReturnType<typeof setTimeout> | undefined;
      let disposed = false;
      const resume = () => {
        clearTimeout(timer);
        timer = setTimeout(async () => {
          try {
            const revisions = detached ? undefined : await request<Record<string, number>>('state-snapshot');
            if (!disposed) states.refresh(revisions);
          } catch { /* Regular events will also detect any gaps. */ }
        }, 250);
      };
      window.addEventListener('focus', resume);
      return () => {
        disposed = true;
        clearTimeout(timer);
        window.removeEventListener('focus', resume);
        unsubscribe();
      };
    },
    id => request(detached ? 'detached-state-snapshot' : 'state-snapshot', id),
  );
  return {
    fileRequest: (action, args) => request('files', action, args),
    fileDialog: kind => request('files-dialog', kind),
    onFiles: callback => subscribe('lion:files', callback),
    onFileDrop: callback => subscribe<import('./file-types').FileDrop>('lion:file-drop', payload => {
      if (payload && typeof payload === 'object' && 'windowLabel' in payload && payload.windowLabel && payload.windowLabel !== currentWindow.label) {
        return;
      }
      callback(payload);
    }),
    dragFiles: sources => request('files-drag', sources),
    setFileDropRegion: region => request('files-drop-region', region),
    getInitial: async () => {
      // Establish every event listener before the snapshot can start SSH work.
      await Promise.all([...subscriptions].map(ensureListening => ensureListening()));
      const initial = await request<Awaited<ReturnType<LionApi['getInitial']>>>('initial');
      return { ...initial, states: states.initialize(initial.states) };
    },
    getUpdateState: () => request('get-update-state'),
    checkUpdate: () => request('check-update'),
    installUpdate: () => request('install-update'),
    openUpdateDownload: () => request('open-update-download'),
    openWebLink: url => request('open-web-link', url),
    onUpdate: callback => subscribe('lion:update', callback),
    getSshConfigSettings: () => request('get-ssh-config-settings'),
    setSshConfigPath: (path, token) => request('set-ssh-config-path', path, token),
    previewSshConfigPath: path => request('preview-ssh-config-path', path),
    pickSshConfigFile: () => request('pick-ssh-config-file'),
    listSshConfigHosts: () => request('list-ssh-config-hosts'),
    setGpuScope: (id, scope) => request('set-gpu-scope', id, scope),
    setTheme: preference => request('set-theme', preference),
    setSkin: skin => request('set-skin', skin),
    pickBackgroundImage: () => request('pick-background-image'),
    getStagedBackgroundImage: token => invoke<BinaryResponse>('lion_background_image', { stagedToken: token }).then(imageBytes),
    commitBackgroundImage: token => request('commit-background-image', token),
    discardBackgroundImage: token => request('discard-background-image', token),
    clearBackgroundImage: () => request('clear-background-image'),
    setBackgroundOpacity: opacity => request('set-background-opacity', opacity),
    setBackgroundBlur: blur => request('set-background-blur', blur),
    getBackgroundImage: revision => invoke<BinaryResponse>('lion_background_image', { revision }).then(imageBytes),
    onAppearance: callback => subscribe('lion:appearance', callback),
    setLanguage: preference => request('set-language', preference),
    onLanguage: callback => subscribe('lion:language', callback),
    saveProfile: (profile, secrets) => request('save-profile', profile, secrets),
    deleteProfile: async id => {
      await request('delete-profile', id);
      states.forget(id);
    },
    reorderProfiles: ids => request('reorder-profiles', ids),
    connect: (id, secrets) => request('connect', id, secrets),
    testConnection: (id, profile, secrets, through) => request('test-connection', id, profile, secrets, through),
    cancelTestConnection: id => request('cancel-test-connection', id),
    disconnect: id => request('disconnect', id),
    refreshGpu: id => request('refresh-gpu', id),
    prepareGpuProcessStop: (id, gpuUuid, pid) => request('prepare-gpu-process-stop', id, gpuUuid, pid),
    stopGpuProcess: (id, token, mode) => request('stop-gpu-process', id, token, mode),
    refreshSlurm: id => request('refresh-slurm', id),
    refreshStorage: id => request('refresh-storage', id),
    sampleTaskManager: id => request('task-manager-sample', id),
    prepareTaskProcessStop: (id, pid, startTicks) => request('task-manager-prepare-stop', id, pid, startTicks),
    stopTaskProcess: (id, token, mode) => request('task-manager-stop', id, token, mode),
    listTerminals: id => request('terminal-list', id),
    openTerminal: (id, cols, rows) => request('terminal-open', id, cols, rows),
    readTerminal: (id, terminalId, cursor) => request('terminal-read', id, terminalId, cursor),
    waitTerminal: (id, terminalId, cursor, waitMs) => request('terminal-read', id, terminalId, cursor, waitMs),
    writeTerminal: (id, terminalId, data) => request('terminal-write', id, terminalId, data),
    resizeTerminal: (id, terminalId, cols, rows) => request('terminal-resize', id, terminalId, cols, rows),
    renameTerminal: (id, terminalId, title) => request('terminal-rename', id, terminalId, title),
    closeTerminal: (id, terminalId) => request('terminal-close', id, terminalId),
    prepareJobCancel: (id, jobId) => request('prepare-job-cancel', id, jobId),
    readJobLog: (id, jobId, stream, cursor) => request('read-job-log', id, jobId, stream, cursor),
    readJobResources: (id, jobId) => request('read-job-resources', id, jobId),
    cancelJob: (id, jobId, token) => request('cancel-job', id, jobId, token),
    prepareTmpCleanup: id => request('prepare-tmp-cleanup', id),
    cleanupTmp: (id, token) => request('cleanup-tmp', id, token),
    setSlurmScope: (id, scope) => request('set-slurm-scope', id, scope),
    updateGpu: (id, gpu) => request('update-gpu', id, gpu),
    setTunnel: (id, tunnelId, enabled) => request('set-tunnel', id, tunnelId, enabled),
    restartTunnel: (id, tunnelId) => request('restart-tunnel', id, tunnelId),
    pickKey: () => request('pick-key'),
    trustHost: (id, accepted, fingerprint) => request('trust-host', id, accepted, fingerprint),
    onState: states.subscribe,
    onHostKey: callback => subscribe('lion:host-key', callback),
    onTheme: callback => subscribe('lion:theme', callback),
    onShutdown: callback => subscribe('lion:shutdown', callback),
    onBackendError: callback => subscribe('lion:backend-error', callback),
    listDetachedWindows: () => request('detached-list'),
    openDetachedWindow: (kind, profileId, snapshot) => request('detached-open', kind, profileId, snapshot),
    reclaimDetachedWindow: (kind, profileId) => request('detached-reclaim', kind, profileId),
    peekDetachedSnapshot: (kind, profileId) => request('detached-peek-snapshot', kind, profileId),
    commitDetachedSnapshot: (kind, profileId, revision) => request('detached-commit-snapshot', kind, profileId, revision),
    focusMainWindow: () => request('detached-focus-main'),
    saveDetachedSnapshot: snapshot => request('detached-save-snapshot', snapshot),
    ackDetachedFlush: (token, snapshot) => request('detached-flush-done', token, snapshot),
    onDetachedWindows: callback => subscribe('lion:detached-windows', callback),
    onDetachedFlush: callback => subscribe('lion:detached-flush', callback),
    onDetachedCloseRequest: callback => subscribe('lion:detached-close-request', callback),
    onDraftReview: callback => subscribe('lion:draft-review', callback),
    reviewDrafts: (action, id) => request('draft-review', action, id),
    saveLocalCopy: file => request('draft-local-copy', file),
    onQuitRequested: callback => subscribe('lion:quit-requested', callback),
    confirmQuit: () => request('quit-confirmed'),
    onProfileUpdated: callback => subscribe('lion:profile-updated', callback),
  };
}

export const api = window.lion ?? (isTauri() ? createTauriApi() : undefined);
