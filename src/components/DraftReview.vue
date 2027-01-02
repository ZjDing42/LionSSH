<script setup lang="ts">
import { nextTick, ref } from 'vue';
import { message, t } from '../i18n';
import type { DraftEntry, DraftWorkspace, LionApi, Profile } from '../types';

const props = defineProps<{
  api?: LionApi;
  workspace: DraftWorkspace | null;
  profiles: Profile[];
}>();
const emit = defineEmits<{ lock: [value: boolean] }>();
type Reason = 'quit' | 'update' | 'remove';
const titles = {
  quit: '退出前保存修改？',
  update: '更新前保存修改？',
  remove: '移除设备前保存修改？',
};
const modal = ref<HTMLDialogElement>();
const reason = ref<Reason>('quit');
const files = ref<DraftEntry[]>([]);
const error = ref('');
const copied = ref(new Set<string>());
const busy = ref(false);
let reviewing = false;
let answer: ((accept: boolean) => void) | undefined;
let scope: string | undefined;
const key = (entry: DraftEntry) => JSON.stringify([entry.profileId, entry.path]);
const errorText = (e: unknown) => message(e instanceof Error ? e.message : String(e));

function settle(accept: boolean) {
  if (busy.value || !answer) return;
  const resolve = answer;
  answer = undefined;
  modal.value?.close();
  resolve(accept);
}

async function copy(entry: DraftEntry) {
  if (!props.api?.saveLocalCopy || busy.value) return;
  busy.value = true;
  error.value = '';
  try {
    let draft;
    if (entry.detached) {
      const envelope = await props.api.peekDetachedSnapshot?.('files', entry.profileId);
      const snapshot = envelope?.snapshot as { tabs?: {path: string; text?: string; encoding?: string}[] } | undefined;
      draft = snapshot?.tabs?.find(tab => tab.path === entry.path);
    } else draft = props.workspace?.getDraft(entry.profileId, entry.path);
    if (typeof draft?.text !== 'string') throw Error(t('未找到待保存的文件'));
    if (await props.api.saveLocalCopy({ name: entry.path.split('/').pop() || 'draft.txt',
      text: draft.text, encoding: draft.encoding || 'utf8' })) copied.value.add(key(entry));
  } catch (e) { error.value = errorText(e); }
  finally { busy.value = false; }
}

async function saveAll() {
  if (busy.value) return;
  busy.value = true;
  error.value = '';
  try {
    await props.workspace?.saveUnsaved(scope);
    const remaining = await props.api?.reviewDrafts?.('save', scope) ?? [];
    files.value = [...(props.workspace?.listUnsaved(scope) ?? []), ...remaining];
    if (files.value.length) throw Error(remaining.find(file => file.error)?.error || t('部分文件未保存，请检查独立窗口或连接状态'));
  } catch (e) {
    files.value = [...(props.workspace?.listUnsaved(scope) ?? []), ...files.value.filter(f => f.detached)];
    error.value = errorText(e);
    return;
  } finally { busy.value = false; }
  settle(true);
}

// Keep all file editors frozen until the guarded operation finishes. A failed
// update can then return to the exact same tabs, even after choosing discard.
async function run(kind: Reason, operation: () => Promise<void>, profileId?: string): Promise<boolean> {
  if (reviewing) return false;
  reviewing = true;
  emit('lock', true);
  reason.value = kind;
  scope = profileId;
  copied.value.clear();
  error.value = '';
  try {
    const workspace = props.workspace;
    const saving = workspace?.listUnsaved(scope).filter(f => f.saving).map(f => f.profileId) ?? [];
    await Promise.all([...new Set(saving)].map(id => workspace?.settleSaves(id)));
    const detached = await props.api?.reviewDrafts?.('check', scope) ?? [];
    files.value = [...(workspace?.listUnsaved(scope) ?? []), ...detached];
    if (files.value.length) {
      await nextTick();
      if (!modal.value) throw Error(t('未找到待保存的文件'));
      modal.value.showModal();
      const accept = await new Promise<boolean>(resolve => { answer = resolve; });
      if (!accept) return false;
    }
    await operation();
    return true;
  } finally {
    await props.api?.reviewDrafts?.('release', scope).catch(() => {});
    emit('lock', false);
    reviewing = false;
    files.value = [];
  }
}
defineExpose({ run });
</script>

<template>
  <dialog ref="modal" class="draft-review" data-testid="draft-review" aria-labelledby="draft-title" @cancel.prevent="settle(false)">
    <h2 id="draft-title">{{ t(titles[reason]) }}</h2>
    <p>{{ t('未保存的远程修改会丢失。另存到本地不会修改服务器上的文件。') }}</p>
    <ul>
      <li v-for="entry in files" :key="key(entry)">
        <div><strong>{{ profiles.find(p => p.id === entry.profileId)?.name || entry.profileId }}</strong>
          <span>{{ entry.path }}</span></div>
        <button v-if="api?.saveLocalCopy" class="button secondary small" :disabled="busy" @click="copy(entry)">
          {{ t(copied.has(key(entry)) ? '已保存副本' : '另存到本地') }}
        </button>
      </li>
    </ul>
    <p v-if="error" role="alert" class="negative">{{ error }}</p>
    <div class="modal-actions">
      <button class="button secondary" :disabled="busy" autofocus @click="settle(false)">{{ t('取消') }}</button>
      <button class="button danger" :disabled="busy" data-testid="draft-discard" @click="settle(true)">{{ t('放弃修改并继续') }}</button>
      <button class="button primary" :disabled="busy" data-testid="draft-save" @click="saveAll">{{ t(busy ? '正在保存…' : '全部保存并继续') }}</button>
    </div>
  </dialog>
</template>

<style scoped>
.draft-review { width:min(540px,92vw); margin:auto; padding:24px; border:1px solid var(--line); border-radius:16px; background:var(--surface); color:var(--text); box-shadow:0 24px 60px #0003; }
.draft-review::backdrop { background:rgb(12 22 36 / 44%); }
h2 { margin:0 0 10px; font-size:18px; }
p { font-size:13px; line-height:1.6; overflow-wrap:anywhere; }
ul { margin:16px 0; padding:0; max-height:42vh; list-style:none; overflow:auto; }
li { display:flex; align-items:center; justify-content:space-between; gap:14px; padding:10px 0; border-top:1px solid var(--line); font-size:13px; }
li div { min-width:0; overflow-wrap:anywhere; }
li span { display:block; margin-top:4px; color:var(--muted); font-family:var(--font-mono); }
li button { flex:none; }
.modal-actions { flex-wrap:wrap; }
</style>
