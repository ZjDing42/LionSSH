<script setup lang="ts">
import { nextTick, onMounted, onUnmounted, ref, watch } from 'vue';
import Icon from './Icon.vue';
import { message, t } from '../i18n';
import type { LionApi, SlurmJob, SlurmJobResources } from '../types';

const props = defineProps<{ api: LionApi; profileId: string; job: SlurmJob }>();
const emit = defineEmits<{ close: [] }>();

const loading = ref(true);
const error = ref('');
const data = ref<SlurmJobResources | null>(null);
const closeBtn = ref<HTMLButtonElement | null>(null);
let disposed = false;
let reqSeq = 0;

function cleanError(reason: unknown): string {
  return (reason instanceof Error ? reason.message : String(reason)).replace(/^Error invoking remote method '[^']+': (?:Error: )?/, '').replace(/^Error:\s*/, '');
}

async function load() {
  if (!props.api.readJobResources) {
    error.value = t('当前界面未连接支持资源查询的桌面后台。');
    loading.value = false;
    return;
  }
  const seq = ++reqSeq;
  loading.value = true;
  error.value = '';
  try {
    const res = await props.api.readJobResources(props.profileId, props.job.id);
    if (disposed || seq !== reqSeq) return;
    data.value = res;
  } catch (reason) {
    if (disposed || seq !== reqSeq) return;
    error.value = cleanError(reason);
  } finally {
    if (!disposed && seq === reqSeq) loading.value = false;
  }
}

watch(() => [props.profileId, props.job.id], () => {
  data.value = null;
  void load();
});

onMounted(() => {
  void nextTick(() => closeBtn.value?.focus({ preventScroll: true }));
  void load();
});

onUnmounted(() => {
  disposed = true;
  reqSeq += 1;
});
</script>

<template>
  <div class="modal-backdrop" @click.self="emit('close')">
    <section
      class="modal slurm-resource-modal"
      data-testid="slurm-resource-dialog"
      role="dialog"
      aria-modal="true"
      aria-labelledby="slurm-resource-title"
    >
      <header class="slurm-res-head">
        <div class="slurm-res-title-wrap">
          <div class="slurm-res-title-line">
            <h2 id="slurm-resource-title">{{ t('申请资源') }} · {{ job.id }}</h2>
            <span class="status-badge" :class="data?.stateTone || job.stateTone">
              <i class="status-dot" :class="data?.stateTone || job.stateTone" />
              {{ message(data?.stateLabel || job.stateLabel) }}
            </span>
          </div>
          <p class="slurm-res-sub">{{ job.name || '—' }} · {{ job.user || '—' }}</p>
        </div>
        <div class="slurm-res-actions">
          <button
            type="button"
            class="icon-button"
            :title="t('刷新')"
            :aria-label="t('刷新')"
            :disabled="loading"
            @click="load()"
          >
            <Icon name="refresh" :size="16" :class="{ spinning: loading }" />
          </button>
          <button
            ref="closeBtn"
            type="button"
            class="icon-button"
            data-testid="slurm-resource-close"
            :title="t('关闭')"
            :aria-label="t('关闭')"
            @click="emit('close')"
          >
            <Icon name="close" :size="18" />
          </button>
        </div>
      </header>

      <div v-if="loading && !data" class="slurm-res-state" role="status">
        <Icon name="refresh" :size="18" class="spinning" />
        <span>{{ t('正在读取作业资源…') }}</span>
      </div>

      <div v-else-if="error && !data" class="slurm-res-state error" role="alert">
        <Icon name="alert" :size="18" />
        <span>{{ message(error) }}</span>
        <button type="button" class="button secondary small" @click="load()">{{ t('重试') }}</button>
      </div>

      <template v-else-if="data">
        <div v-if="error" class="slurm-res-warn" role="alert">
          <Icon name="alert" :size="14" />
          <span>{{ message(error) }}</span>
        </div>

        <div class="slurm-res-grid">
          <div class="slurm-res-tile gpu">
            <span class="slurm-res-label"><Icon name="chip" :size="14" />GPU</span>
            <strong data-testid="slurm-res-gpu">{{ data.gpu.label || (data.gpu.count ?? '—') }}</strong>
            <small v-if="data.gpu.indices?.length">GPU #{{ data.gpu.indices.join(', ') }}</small>
          </div>
          <div class="slurm-res-tile cpu">
            <span class="slurm-res-label"><Icon name="gauge" :size="14" />CPU</span>
            <strong data-testid="slurm-res-cpu">{{ data.cpu.count ?? '—' }}</strong>
            <small v-if="data.cpu.numTasks || data.cpu.cpusPerTask">
              {{ data.cpu.numTasks ? `${data.cpu.numTasks} ${t('任务')}` : '' }}{{ data.cpu.numTasks && data.cpu.cpusPerTask ? ' · ' : '' }}{{ data.cpu.cpusPerTask ? `${data.cpu.cpusPerTask} ${t('核/任务')}` : '' }}
            </small>
          </div>
          <div class="slurm-res-tile mem">
            <span class="slurm-res-label"><Icon name="memory" :size="14" />{{ t('内存') }}</span>
            <strong data-testid="slurm-res-mem">{{ data.memory.total || '—' }}</strong>
            <small v-if="data.memory.minPerNode && data.memory.minPerNode !== data.memory.total">{{ t('每节点') }} {{ data.memory.minPerNode }}</small>
            <small v-if="data.memory.minPerTres">{{ t('每 TRES') }} {{ data.memory.minPerTres }}</small>
            <small v-if="data.memory.minPerCpu">{{ t('每核') }} {{ data.memory.minPerCpu }}</small>
          </div>
          <div class="slurm-res-tile node">
            <span class="slurm-res-label"><Icon name="server" :size="14" />{{ t('节点数') }}</span>
            <strong data-testid="slurm-res-nodes">{{ data.nodes ?? '—' }}</strong>
            <small v-if="data.nodeList" :title="data.nodeList">{{ data.nodeList }}</small>
          </div>
        </div>

        <dl class="confirmation-details slurm-res-details">
          <div><dt>{{ t('分区') }}</dt><dd>{{ data.partition || '—' }}</dd></div>
          <div v-if="data.timeLimit"><dt>{{ t('时长上限') }}</dt><dd>{{ data.timeLimit }}</dd></div>
          <div v-if="data.account || data.qos"><dt>{{ t('账户') }} / QOS</dt><dd>{{ data.account || '—' }} / {{ data.qos || '—' }}</dd></div>
          <div v-if="data.reqTres"><dt>{{ t('申请 TRES') }}</dt><dd class="mono">{{ data.reqTres }}</dd></div>
          <div v-if="data.allocTres"><dt>{{ t('已分配 TRES') }}</dt><dd class="mono">{{ data.allocTres }}</dd></div>
          <div v-if="data.tresPerNode"><dt>{{ t('每节点 TRES') }}</dt><dd class="mono">{{ data.tresPerNode }}</dd></div>
          <div v-if="data.submitTime"><dt>{{ t('提交时间') }}</dt><dd class="mono">{{ data.submitTime }}</dd></div>
        </dl>
      </template>

      <div class="modal-actions">
        <button type="button" class="button primary" @click="emit('close')">{{ t('关闭') }}</button>
      </div>
    </section>
  </div>
</template>

<style scoped>
.slurm-resource-modal { width: 500px; max-width: calc(100vw - 32px); max-height: 86vh; overflow-y: auto; }
.slurm-res-head { display: flex; align-items: flex-start; justify-content: space-between; gap: 12px; margin-bottom: 16px; }
.slurm-res-title-wrap { min-width: 0; }
.slurm-res-title-line { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
.slurm-res-head h2 { margin: 0; font-size: 16px; font-weight: 700; color: var(--text); }
.slurm-res-sub { margin: 4px 0 0; font-size: 12px; color: var(--text-subtle); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.slurm-res-actions { display: flex; align-items: center; gap: 4px; flex-shrink: 0; }
.slurm-res-state { display: flex; align-items: center; justify-content: center; gap: 10px; padding: 36px 16px; color: var(--text-subtle); font-size: 13px; flex-wrap: wrap; }
.slurm-res-state.error { color: var(--red); }
.slurm-res-warn { display: flex; align-items: center; gap: 6px; padding: 8px 10px; margin-bottom: 12px; border-radius: var(--radius-sm); background: var(--red-soft); color: var(--red); font-size: 12px; }
.slurm-res-grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 10px; margin-bottom: 14px; }
.slurm-res-tile { display: flex; flex-direction: column; gap: 4px; padding: 11px 13px; border-radius: var(--radius-md); border: 1px solid var(--line); background: var(--surface-soft); min-width: 0; }
.slurm-res-label { display: inline-flex; align-items: center; gap: 5px; font-size: 11.5px; color: var(--text-subtle); font-weight: 600; }
.slurm-res-tile strong { font-size: 17px; font-weight: 700; color: var(--text); font-variant-numeric: tabular-nums; overflow-wrap: anywhere; }
.slurm-res-tile small { font-size: 11px; color: var(--text-subtle); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.slurm-res-tile.gpu .slurm-res-label { color: var(--purple); }
.slurm-res-tile.cpu .slurm-res-label { color: var(--blue); }
.slurm-res-tile.mem .slurm-res-label { color: var(--amber); }
.slurm-res-tile.node .slurm-res-label { color: var(--green); }
.slurm-res-details { margin-top: 0; }
.slurm-res-details dd.mono { font-family: var(--font-mono); font-size: 11.5px; overflow-wrap: anywhere; }
</style>
