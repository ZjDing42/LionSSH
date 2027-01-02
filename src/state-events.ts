import type { ServerState, SlurmState } from './types';

type StateChange = {
  profileId: string;
  baseRevision: number;
  revision: number;
  changes: Partial<Omit<ServerState, 'profileId' | 'revision'>>;
  resetPolling?: boolean;
  slurmMeta?: Omit<SlurmState, 'jobs'>;
  slurmIndices?: {
    scope: SlurmState['scope'];
    updates: { index: number; id: string; user: string; cluster: string | null; gpuIndices: number[] }[];
  };
};
export type StateEvent = StateChange | ServerState;
type Listener = (state: ServerState) => void;

function applyChange(previous: ServerState, packet: StateChange): ServerState | undefined {
  // Monitor payloads replace the entire module. A shallow merge inside a
  // module would retain stale optional errors, warnings or job details.
  const state = { ...previous, ...packet.changes, revision: packet.revision };
  if (packet.slurmMeta) {
    if (!previous.slurm || previous.slurm.scope !== packet.slurmMeta.scope) return;
    let jobs = previous.slurm.jobs;
    // A ready metadata packet starts a new sample with identical primary rows.
    // Old allocation details are invalid until this sample's own GRES arrives.
    if (packet.slurmMeta.status === 'ready' && jobs.some(job => job.gpuIndices)) {
      jobs = jobs.map(job => {
        if (!job.gpuIndices) return job;
        const row = { ...job };
        delete row.gpuIndices;
        return row;
      });
    }
    state.slurm = { ...packet.slurmMeta, jobs };
  }
  if (packet.slurmIndices) {
    if (!previous.slurm || previous.slurm.scope !== packet.slurmIndices.scope) return;
    const jobs = previous.slurm.jobs.slice();
    for (const { index, id, user, cluster, gpuIndices } of packet.slurmIndices.updates) {
      const job = jobs[index];
      if (!job || job.id !== id || job.user !== user || (job.cluster ?? null) !== cluster) return;
      jobs[index] = { ...job, gpuIndices };
    }
    state.slurm = { ...previous.slurm, jobs };
  }
  if (packet.resetPolling) {
    state.gpu = { ...state.gpu, status: 'unknown', nextPollAt: null };
    if (state.slurm) state.slurm = { ...state.slurm, status: 'unknown', nextPollAt: null };
    if (state.storage) state.storage = { ...state.storage, status: 'unknown', nextPollAt: null };
  }
  return state;
}

// Keep a single current snapshot per profile in this window. Consumers keep
// receiving ServerState, with unchanged modules retaining their identity.
export function createStateStream(
  listen: (receive: (packet: StateEvent) => void) => () => void,
  reload: (profileId: string) => Promise<ServerState | null>,
) {
  const current = new Map<string, ServerState>();
  const listeners = new Set<Listener>();
  const pending = new Map<string, { target: number; timer?: ReturnType<typeof setTimeout> }>();
  let stop: (() => void) | undefined;

  function forget(id: string) {
    current.delete(id);
    clearTimeout(pending.get(id)?.timer);
    pending.delete(id);
  }

  function accept(state: ServerState, notify: boolean): ServerState {
    const previous = current.get(state.profileId);
    // A live, unversioned full event is authoritative for a legacy stream.
    // Its startup snapshot can still arrive later and must not replace it.
    const legacyEvent = notify && previous?.revision == null && state.revision == null;
    if (previous && !legacyEvent && (previous.revision ?? 0) >= (state.revision ?? 0)) return previous;
    current.set(state.profileId, state);
    const recovery = pending.get(state.profileId);
    if (recovery && (state.revision ?? 0) >= recovery.target) {
      clearTimeout(recovery.timer);
      pending.delete(state.profileId);
    }
    if (notify) for (const listener of listeners) listener(state);
    return state;
  }

  // Coalesce missing revisions. Re-read if additional changes were missed
  // while the preceding response was already in flight.
  function recover(id: string, revision: number) {
    const active = pending.get(id);
    if (active) {
      active.target = Math.max(active.target, revision);
      return;
    }
    const task: { target: number; timer?: ReturnType<typeof setTimeout> } = { target: revision };
    pending.set(id, task);
    async function load() {
      let snapshot: ServerState | null;
      try {
        snapshot = await reload(id);
      } catch {
        if (pending.get(id) === task) task.timer = setTimeout(load, 1000);
        return;
      }
      if (pending.get(id) !== task) return;
      pending.delete(id);
      if (!snapshot || snapshot.profileId !== id) return;
      const latest = accept(snapshot, true);
      if ((latest.revision ?? 0) < task.target) recover(id, task.target);
    }
    void load();
  }

  function receive(packet: StateEvent) {
    if (!('changes' in packet)) {
      accept(packet, true);
      return;
    }
    const previous = current.get(packet.profileId);
    if (previous && (previous.revision ?? 0) >= packet.revision) return;
    if (!previous || (previous.revision ?? 0) !== packet.baseRevision) {
      recover(packet.profileId, packet.revision);
      return;
    }
    const state = applyChange(previous, packet);
    if (state) accept(state, true);
    else recover(packet.profileId, packet.revision);
  }

  function subscribe(callback: Listener) {
    listeners.add(callback);
    stop ??= listen(receive);
    return () => {
      listeners.delete(callback);
      if (listeners.size) return;
      stop?.();
      stop = undefined;
      for (const id of pending.keys()) forget(id);
      current.clear();
    };
  }

  return {
    subscribe,
    initialize: (states: ServerState[]) => states.map(state => accept(state, false)),
    forget,
    // The main window checks revisions first. Detached windows have only a
    // single lightweight connection projection, with no global list access.
    refresh: (revisions?: Record<string, number>) => {
      if (!revisions) {
        for (const id of current.keys()) recover(id, 0);
        return;
      }
      // Also recover the first event of a newly added device if it was lost.
      for (const [id, revision] of Object.entries(revisions)) {
        const state = current.get(id);
        if (!state || revision > (state.revision ?? 0)) recover(id, revision);
      }
    },
  };
}
