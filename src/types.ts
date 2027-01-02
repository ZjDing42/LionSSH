export type GpuScope = 'mine' | 'all';
export interface GpuSettings {
  scope?: 'auto' | GpuScope;
  enabled: boolean;
  intervalSec: number;
  idleUtil: number;
  idleMemoryMiB: number;
  stableSamples: number;
}

export interface Tunnel {
  id: string;
  name: string;
  direction: 'local' | 'remote';
  bindHost: string;
  bindPort: number;
  targetHost: string;
  targetPort: number;
  enabled: boolean;
  healthIntervalSec: number;
}

export interface JumpHost {
  id: string;
  name: string;
  host: string;
  port: number;
  username: string;
  authType: 'key' | 'password' | 'auto';
  identityFiles?: string[];
  certificateFile?: string;
  certificateFiles?: string[];
  identitiesOnly?: boolean;
  identityAgent?: string;
  strictHostKeyChecking?: 'ask' | 'accept-new' | 'no' | 'yes';
  userKnownHostsFile?: string;
  keyPath: string;
  hasSavedSecret?: boolean;
}

export interface Profile extends JumpHost {
  sshConfigAlias?: string;
  syncWithSshConfig?: boolean;
  autoReconnect: boolean;
  jumpHosts?: JumpHost[];
  gpu: GpuSettings;
  tunnels: Tunnel[];
}

export interface GpuProcess {
  pid: number;
  name: string;
  type?: string;
  memoryUsedMiB?: number | null;
  username?: string;
  uid?: number;
  elapsedSeconds?: number;
  startTicks?: string;
  isOwn?: boolean;
  canStop?: boolean;
}
export interface GpuProcessStopPreview {
  pid: number;
  name: string;
  username: string;
  token: string;
  expiresAt: number;
}
export interface GpuCard {
  source?: 'slurm-job';
  jobId?: string;
  jobName?: string;
  nodeName?: string;
  index: number;
  uuid: string;
  name: string;
  memoryTotalMiB: number | null;
  memoryUsedMiB: number | null;
  utilization: number | null;
  computeProcesses: number | { pid?: number; name?: string; memoryUsedMiB?: number | null }[];
  processes?: GpuProcess[];
  idleCandidate?: boolean;
  idle: boolean;
  stableCount: number;
}

export type SlurmScope = 'mine' | 'all';
export type SlurmLogStream = 'stdout' | 'stderr';
export interface SlurmLogCursor {
  fileId: string;
  offset: number;
}
export type SlurmLogChunk =
  | { status: 'ready'; data: string; cursor: SlurmLogCursor; reset: boolean; truncated: boolean; shared: boolean }
  | { status: 'missing' | 'unreadable' | 'unconfigured'; shared: boolean };
export interface SlurmJob {
  id: string;
  partition: string;
  name: string;
  user: string;
  stateCode: string;
  stateLabel: string;
  stateTone: 'positive' | 'pending' | 'negative' | 'neutral';
  elapsed: string;
  nodes: number | null;
  gpuIndices?: number[];
  nodeList: string;
  reasonCode: string;
  reasonLabel: string;
  priority?: number | null;
  cluster?: string;
}
export interface SlurmState {
  availability: 'unknown' | 'available' | 'unavailable';
  status: 'unknown' | 'loading' | 'ready' | 'error';
  scope: SlurmScope;
  jobs: SlurmJob[];
  lastUpdated?: number | string | null;
  nextPollAt?: number | string | null;
  intervalSec: number;
  error?: string | null;
  availabilityReason?: string | null;
}

export interface StorageState {
  status: 'unknown' | 'loading' | 'ready' | 'error';
  homePath: string;
  homeBytes: number | null;
  tmpBytes: number | null;
  totalBytes: number | null;
  lastUpdated?: number | string | null;
  nextPollAt?: number | string | null;
  intervalSec: number;
  error?: string | null;
  warnings?: string[];
  partial?: boolean;
}
export interface JobCancelPreview {
  jobId: string;
  owner: string;
  priority?: number;
  token: string;
  expiresAt: number;
}
export interface TmpCleanupPreview {
  token: string;
  expiresAt: number;
  username: string;
  uid: number;
  root: '/tmp';
  fileCount: number;
  bytes: number | null;
  warnings?: string[];
}

export interface TerminalSession {
  id: string;
  profileId: string;
  title: string;
  defaultTitleNumber?: number | null;
  status: 'opening' | 'running' | 'exited' | 'error';
  exitCode: number | null;
  error: string | null;
  cols: number;
  rows: number;
}
export interface TerminalRead {
  data: string;
  cursor: number;
  startCursor: number;
  endCursor?: number;
  session: TerminalSession;
}

export interface TaskSummary {
  cpuPercent: number;
  memoryPercent: number;
  memoryUsedBytes: number;
  memoryTotalBytes: number;
  diskPercent: number;
  netPercent: number;
  netBytesPerSec: number;
  processCount: number;
}
export interface TaskProcess {
  pid: number;
  ppid: number;
  uid: number;
  username: string;
  name: string;
  command: string;
  state: string;
  threads: number;
  startTicks: string;
  isOwn: boolean;
  protected: boolean;
  canStop: boolean;
  cpuPercent: number;
  memoryBytes: number;
  diskBytesPerSec: number | null;
  netBytesPerSec: number | null;
}
export interface TaskProcessStopPreview {
  pid: number;
  name: string;
  username: string;
  command: string;
  token: string;
  expiresAt: number;
}
export interface TaskCorePerf {
  index: number;
  utilization: number;
  history: number[];
}
export interface TaskCpuPerf {
  model: string;
  architecture: string;
  utilization: number;
  kernelUtilization: number;
  currentSpeedMhz: number | null;
  baseSpeedMhz: number | null;
  maxSpeedMhz: number | null;
  sockets: number | null;
  physicalCores: number | null;
  logicalCores: number;
  virtualization: string;
  l1Cache: string;
  l2Cache: string;
  l3Cache: string;
  processes: number;
  threads: number;
  runningThreads: number;
  handles: number;
  uptimeSeconds: number;
  loadAvg: [number, number, number];
  history: number[];
  kernelHistory: number[];
  perCore: TaskCorePerf[];
}
export interface TaskMemoryPerf {
  totalBytes: number;
  usedBytes: number;
  availableBytes: number;
  cachedBytes: number;
  buffersBytes: number;
  committedBytes: number;
  commitLimitBytes: number;
  slabReclaimableBytes: number;
  slabUnreclaimableBytes: number;
  swapTotalBytes: number;
  swapUsedBytes: number;
  utilization: number;
  history: number[];
}
export interface SlurmJobResources {
  jobId: string;
  name: string;
  user: string;
  partition: string;
  stateCode: string;
  stateLabel: string;
  stateTone: 'positive' | 'pending' | 'negative' | 'neutral';
  nodeList: string;
  nodes: number | null;
  gpu: { count: number | null; label: string; indices: number[] | null };
  cpu: { count: number | null; numTasks: number | null; cpusPerTask: number | null; cpusPerTres: string | null };
  memory: { total: string | null; minPerNode: string | null; minPerTres?: string | null; minPerCpu: string | null; perTres: string | null };
  timeLimit: string | null;
  account: string | null;
  qos: string | null;
  reqTres: string | null;
  allocTres: string | null;
  tresPerNode: string | null;
  submitTime: string | null;
}

export interface TaskDiskMountUsage {
  path: string;
  totalBytes: number;
  usedBytes: number;
  availableBytes: number;
  usagePercent: number;
}
export interface TaskDiskPerf {
  name: string;
  model: string;
  mediaType: string;
  sizeBytes: number;
  fsTotalBytes: number | null;
  usedBytes: number | null;
  availableBytes: number | null;
  usagePercent: number | null;
  mountUsages: TaskDiskMountUsage[];
  mountPoints: string[];
  activePercent: number;
  readBytesPerSec: number;
  writeBytesPerSec: number;
  avgResponseMs: number;
  queueDepth: number;
  activeHistory: number[];
  readHistory: number[];
  writeHistory: number[];
}
export interface TaskNetworkPerf {
  name: string;
  state: string;
  speedMbps: number | null;
  isWireless: boolean;
  ipv4: string[];
  ipv6: string[];
  rxBytesPerSec: number;
  txBytesPerSec: number;
  rxTotalBytes: number;
  txTotalBytes: number;
  rxHistory: number[];
  txHistory: number[];
}
export interface TaskPerformance {
  cpu: TaskCpuPerf;
  memory: TaskMemoryPerf;
  disks: TaskDiskPerf[];
  networks: TaskNetworkPerf[];
}
export interface TaskManagerSnapshot {
  sampledAt: number;
  sampleCount: number;
  currentUid: number;
  currentUser: string;
  hidePid: boolean;
  collectorMode: 'python3' | 'fallback';
  perProcessNetAvailable: boolean;
  summary: TaskSummary;
  processes: TaskProcess[];
  performance: TaskPerformance;
}
export interface TaskManagerUiSnapshot {
  activeTab: 'processes' | 'performance';
  perfSection: string;
  cpuView: 'overall' | 'cores';
  scope: 'all' | 'mine';
  search: string;
  sortKey: 'name' | 'pid' | 'username' | 'state' | 'cpuPercent' | 'memoryBytes' | 'diskBytesPerSec' | 'netBytesPerSec';
  sortDir: 'asc' | 'desc';
  refreshMs: number;
}

export interface ServerState {
  profileId: string;
  revision?: number;
  status: string;
  error?: string;
  gpu: {
    scope?: GpuSettings['scope'];
    effectiveScope?: GpuScope;
    scopeMode?: 'node' | 'slurm-job' | 'user-process';
    autoSwitchedToMine?: boolean;
    jobGpuStatus?: 'ready' | 'no-running-jobs' | 'no-job-gpus' | 'error' | null;
    jobCount?: number;
    probedJobCount?: number;
    totalJobCount?: number;
    partial?: boolean;
    ownershipUnknown?: boolean;
    status: string;
    availability?: 'unknown' | 'available' | 'absent' | 'unavailable';
    availabilityReason?: string | null;
    availabilityCheckedAt?: number | string | null;
    cards: GpuCard[];
    idleCount: number;
    total: number;
    lastUpdated?: number | string | null;
    nextPollAt?: number | string | null;
    intervalSec: number;
    initialConfirming?: boolean;
    processError?: string | null;
    error?: string;
  };
  slurm?: SlurmState;
  storage?: StorageState;
  tunnels: { id: string; status: string; error?: string; lastChecked?: number | string; healthVerified?: boolean; healthStatus?: 'pending' | 'tcp-ok' | 'probe-restricted' | 'unverified' | 'target-unavailable'; healthDetail?: string }[];
  events: { id: string; time: number | string; level: string; message: string }[];
}

export interface HostKeyRequest {
  profileId: string;
  fingerprint: string;
  keyType: string;
  host: string;
  port: number;
  changed: boolean;
  routeIndex?: number;
  endpointName?: string;
  isJumpHost?: boolean;
  connectionTest?: boolean;
}

export interface LoginSecret { password?: string; passphrase?: string; remember?: boolean }
export interface Secrets extends LoginSecret { jumpHosts?: Record<string, LoginSecret> }
export interface ConnectionTestResult { ok: boolean; elapsedMs: number; host: string; port: number; hops: number }

export type ThemePreference = 'light' | 'dark' | 'system';
export interface ThemeState { preference: ThemePreference; resolved: 'light' | 'dark' }
export interface BackgroundState { file: string | null; opacity: number; blur?: number; revision: number }
export interface StagedBackground { token: string; file: string }
export interface AppearanceState { skin: import('./themes/registry').SkinId; background: BackgroundState; revision: number }
export type LanguagePreference = 'system' | 'zh' | 'en';
export interface LanguageState { preference: LanguagePreference; resolved: 'zh' | 'en' }
export interface ShutdownNotice { phase: 'closing'; message: string }
export type DetachedKind = 'terminal' | 'files' | 'tasks';
export interface DetachedWindowEntry { profileId: string; kind: DetachedKind; label: string }
export interface DetachedFlushRequest { token: string }
export interface DraftEntry { profileId: string; path: string; saving: boolean; detached?: boolean; error?: string }
export interface DraftWorkspace {
  listUnsaved(profileId?: string): DraftEntry[];
  saveUnsaved(profileId?: string): Promise<void>;
  settleSaves(profileId?: string): Promise<void>;
  getDraft(profileId: string, path: string): {text: string; encoding: string} | undefined;
}
export type DraftAction = 'check' | 'save' | 'release';
export interface DetachedSnapshotEnvelope { revision: number; snapshot: unknown }

export interface UpdateState {
  status: string;
  currentVersion: string;
  version: string | null;
  notes: string | null;
  publishedAt: string | null;
  error: string | null;
  downloaded: number;
  total: number | null;
  lastChecked: number | null;
  nextCheckAt: number | null;
  portable: boolean;
  configured: boolean;
  manualOnly?: boolean;
  releaseUrl?: string;
}

export interface SshConfigSettings {
  path: string | null;
  defaultPath: string;
  resolvedPath: string;
  exists: boolean;
  hostCount: number;
  error: string | null;
}
export interface SshConfigPreview {
  devices: string[];
  unlinked: string[];
  token: string;
}
export interface SshConfigHost extends Partial<JumpHost> {
  alias: string;
  jumpCount?: number;
  draft: Profile | null;
  error?: string;
}
export interface LionApi {
  getSshConfigSettings(): Promise<SshConfigSettings>;
  setSshConfigPath(path: string | null, token?: string): Promise<SshConfigSettings>;
  previewSshConfigPath?(path: string | null): Promise<SshConfigPreview>;
  pickSshConfigFile(): Promise<string | null>;
  listSshConfigHosts(): Promise<SshConfigHost[]>;
  setGpuScope(id: string, scope: GpuScope): Promise<Profile>;
  fileRequest?<T = unknown>(action: string, args: Record<string, unknown>): Promise<T>;
  fileDialog?(kind: 'upload-files' | 'upload-folder' | 'download'): Promise<string[] | null>;
  onFiles?(callback: (event: import('./file-types').FileTransfer | { removed: string } | { deleteProgress: import('./file-types').FileDeleteProgress }) => void): () => void;
  onFileDrop?(callback: (event: import('./file-types').FileDrop) => void): () => void;
  dragFiles?(sources: import('./file-types').FileLocation[]): Promise<void>;
  setFileDropRegion?(region: import('./file-types').FileDropRegion | null): Promise<void>;
  readonly initialTheme?: ThemeState;
  readonly initialLanguage?: LanguageState;
  getInitial(): Promise<{ sshConfig?: SshConfigSettings; profiles: Profile[]; states: ServerState[]; version: string; theme?: ThemeState; appearance?: AppearanceState; language?: LanguageState; shutdown?: ShutdownNotice | null; pendingHostKeys?: HostKeyRequest[]; update?: UpdateState; detachedWindows?: DetachedWindowEntry[] }>;
  setSkin(skin: AppearanceState['skin']): Promise<AppearanceState>;
  pickBackgroundImage(): Promise<StagedBackground | null>;
  getStagedBackgroundImage(token: string): Promise<Uint8Array<ArrayBuffer>>;
  commitBackgroundImage(token: string): Promise<AppearanceState>;
  discardBackgroundImage(token: string): Promise<void>;
  clearBackgroundImage(): Promise<AppearanceState>;
  setBackgroundOpacity(opacity: number): Promise<AppearanceState>;
  setBackgroundBlur?(blur: number): Promise<AppearanceState>;
  getBackgroundImage(revision: number): Promise<Uint8Array<ArrayBuffer>>;
  onAppearance(callback: (appearance: AppearanceState) => void): () => void;
  listDetachedWindows?(): Promise<DetachedWindowEntry[]>;
  openDetachedWindow?(kind: DetachedKind, profileId: string, snapshot?: unknown): Promise<DetachedWindowEntry>;
  reclaimDetachedWindow?(kind: DetachedKind, profileId: string): Promise<DetachedSnapshotEnvelope | null>;
  peekDetachedSnapshot?(kind: DetachedKind, profileId: string): Promise<DetachedSnapshotEnvelope | null>;
  commitDetachedSnapshot?(kind: DetachedKind, profileId: string, revision: number): Promise<boolean>;
  focusMainWindow?(): Promise<void>;
  saveDetachedSnapshot?(snapshot: unknown): Promise<void>;
  ackDetachedFlush?(token: string, snapshot?: unknown): Promise<void>;
  onDetachedWindows?(callback: (entries: DetachedWindowEntry[]) => void): () => void;
  onDetachedFlush?(callback: (request: DetachedFlushRequest) => void): () => void;
  onDetachedCloseRequest?(callback: (request: DetachedFlushRequest) => void): () => void;
  onDraftReview?(callback: (event: {action: DraftAction; token: string}) => void): () => void;
  reviewDrafts?(action: DraftAction, profileId?: string): Promise<DraftEntry[]>;
  saveLocalCopy?(file: {name: string; text: string; encoding: string}): Promise<boolean>;
  onQuitRequested?(callback: () => void): () => void;
  confirmQuit?(): Promise<void>;
  onProfileUpdated?(callback: (profile: Profile) => void): () => void;
  getUpdateState?(): Promise<UpdateState>;
  checkUpdate?(): Promise<UpdateState>;
  installUpdate?(): Promise<void>;
  openUpdateDownload?(): Promise<void>;
  openWebLink?(url: string): Promise<void>;
  onUpdate?(callback: (state: UpdateState) => void): () => void;
  setTheme(preference: ThemePreference): Promise<ThemeState>;
  setLanguage?(preference: LanguagePreference): Promise<LanguageState>;
  onLanguage?(callback: (language: LanguageState) => void): () => void;
  saveProfile(profile: Profile, secrets?: Secrets): Promise<Profile>;
  deleteProfile(id: string): Promise<void>;
  reorderProfiles?(ids: string[]): Promise<Profile[]>;
  connect(id: string, secrets?: Secrets): Promise<void>;
  testConnection(id: string, profile: Profile, secrets?: Secrets, throughHopId?: string): Promise<ConnectionTestResult>;
  cancelTestConnection(id: string): Promise<void>;
  disconnect(id: string): Promise<void>;
  refreshGpu(id: string): Promise<void>;
  prepareGpuProcessStop(id: string, gpuUuid: string, pid: number): Promise<GpuProcessStopPreview>;
  stopGpuProcess(id: string, token: string, mode: 'terminate' | 'kill'): Promise<{ pid: number; signalled: true }>;
  refreshSlurm(id: string): Promise<void>;
  setSlurmScope(id: string, scope: SlurmScope): Promise<void>;
  readJobLog(id: string, jobId: string, stream: SlurmLogStream, cursor?: SlurmLogCursor): Promise<SlurmLogChunk>;
  readJobResources?(id: string, jobId: string): Promise<SlurmJobResources>;
  prepareJobCancel(id: string, jobId: string): Promise<JobCancelPreview>;
  cancelJob(id: string, jobId: string, token: string): Promise<{ jobId: string; cancelled: true }>;
  refreshStorage(id: string): Promise<void>;
  sampleTaskManager?(id: string): Promise<TaskManagerSnapshot>;
  prepareTaskProcessStop?(id: string, pid: number, startTicks: string): Promise<TaskProcessStopPreview>;
  stopTaskProcess?(id: string, token: string, mode: 'terminate' | 'kill'): Promise<{ pid: number; signalled: true }>;
  listTerminals(profileId: string): Promise<TerminalSession[]>;
  openTerminal(profileId: string, cols: number, rows: number): Promise<TerminalSession>;
  readTerminal(profileId: string, id: string, cursor: number): Promise<TerminalRead>;
  waitTerminal?(profileId: string, id: string, cursor: number, waitMs: number): Promise<TerminalRead>;
  writeTerminal(profileId: string, id: string, data: string): Promise<void>;
  resizeTerminal(profileId: string, id: string, cols: number, rows: number): Promise<void>;
  renameTerminal(profileId: string, id: string, title: string): Promise<TerminalSession>;
  closeTerminal(profileId: string, id: string): Promise<void>;
  prepareTmpCleanup(id: string): Promise<TmpCleanupPreview>;
  cleanupTmp(id: string, token: string): Promise<{ deletedCount: number | null; cleanupStatus: 'complete' | 'partial' | 'unknown'; warnings?: string[] }>;
  updateGpu(id: string, gpu: GpuSettings): Promise<void>;
  setTunnel(id: string, tunnelId: string, enabled: boolean): Promise<void>;
  restartTunnel(id: string, tunnelId: string): Promise<void>;
  pickKey(): Promise<string | null>;
  trustHost(id: string, accepted: boolean, fingerprint: string): Promise<void>;
  onState(callback: (state: ServerState) => void): () => void;
  onHostKey(callback: (request: HostKeyRequest) => void): () => void;
  onTheme(callback: (theme: ThemeState) => void): () => void;
  onShutdown(callback: (notice: ShutdownNotice | null) => void): () => void;
  onBackendError?(callback: (error: { message: string }) => void): () => void;
}

declare global {
  interface Window { lion?: LionApi }
}
