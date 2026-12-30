import type { JumpHost, LoginSecret, Profile } from './types';

function sameStringList(a?: string[], b?: string[]): boolean {
    const left = a?.length ? a : [];
    const right = b?.length ? b : [];
    return left.length === right.length && left.every((value, index) => value === right[index]);
}

export function sameDraftLogin(a?: Partial<JumpHost>, b?: Partial<JumpHost>): boolean {
    if (!a || !b) return false;
    return (a.host ?? '') === (b.host ?? '')
        && a.port === b.port
        && (a.username ?? '') === (b.username ?? '')
        && (a.authType ?? '') === (b.authType ?? '')
        && (a.keyPath ?? '') === (b.keyPath ?? '')
        && sameStringList(a.identityFiles, b.identityFiles)
        && sameStringList(a.certificateFiles, b.certificateFiles)
        && (a.certificateFile || '') === (b.certificateFile || '')
        && (a.identityAgent || '') === (b.identityAgent || '')
        && Boolean(a.identitiesOnly) === Boolean(b.identitiesOnly);
}

export function sameRouteLogin(a?: Profile, b?: Profile): boolean {
    if (!a || !b || !sameDraftLogin(a, b)) return false;
    const left = a.jumpHosts || [];
    const right = b.jumpHosts || [];
    return left.length === right.length && left.every((hop, index) => {
        const other = right[index];
        return Boolean(other && hop.id === other.id && sameDraftLogin(hop, other));
    });
}

export function hopInputs(profile: Profile, inputs?: Record<string, LoginSecret>, previous?: Profile) {
    return Object.fromEntries((profile.jumpHosts || []).map(hop => {
        const keep = !previous || previous.jumpHosts?.some(old => old.id === hop.id && sameDraftLogin(old, hop));
        return [hop.id, keep ? { ...inputs?.[hop.id] } : { remember: Boolean(hop.hasSavedSecret) }];
    }));
}

// Only the latest update matters. Applying it while testing would fire the draft
// watcher that cancels a test whenever a connection field changes.
export function drawerUpdates() {
    let pending: Profile | undefined;
    return {
        queue(profile: Profile) { pending = profile; },
        take(testing: boolean, draft?: Profile) {
            if (testing || !pending) return;
            const profile = pending;
            pending = undefined;
            if (!draft?.syncWithSshConfig || draft.id !== profile.id ||
                (profile.sshConfigAlias && draft.sshConfigAlias !== profile.sshConfigAlias)) return;
            return {
                keep: sameDraftLogin(draft, profile),
                update: { ...profile, name: draft.name, tunnels: draft.tunnels, gpu: draft.gpu, autoReconnect: draft.autoReconnect },
            };
        },
    };
}
