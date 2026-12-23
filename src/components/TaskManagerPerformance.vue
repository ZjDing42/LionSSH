<script setup lang="ts">
import { computed, ref } from 'vue';
import Icon from './Icon.vue';
import TaskManagerChart from './TaskManagerChart.vue';
import { t } from '../i18n';
import type { TaskDiskPerf, TaskManagerSnapshot, TaskNetworkPerf } from '../types';

const props = defineProps<{
  snapshot: TaskManagerSnapshot | null;
  sampling: boolean;
  connected: boolean;
  section: string;
  cpuView: 'overall' | 'cores';
}>();

const emit = defineEmits<{
  'update:section': [value: string];
  'update:cpuView': [value: 'overall' | 'cores'];
}>();

const diskRateCeiling = ref(1024 * 1024);
const netRateCeiling = ref(1024);

const perf = computed(() => props.snapshot?.performance);
const cpu = computed(() => perf.value?.cpu);
const mem = computed(() => perf.value?.memory);
const disks = computed(() => perf.value?.disks || []);
const networks = computed(() => perf.value?.networks || []);

const activeSection = computed(() => {
  if (props.section === 'cpu' || props.section === 'memory') return props.section;
  if (props.section.startsWith('disk:')) {
    const name = props.section.slice(5);
    if (disks.value.some(d => d.name === name)) return props.section;
  }
  if (props.section.startsWith('net:')) {
    const name = props.section.slice(4);
    if (networks.value.some(n => n.name === name)) return props.section;
  }
  return 'cpu';
});

const selectedDisk = computed<TaskDiskPerf | undefined>(() =>
  activeSection.value.startsWith('disk:') ? disks.value.find(d => `disk:${d.name}` === activeSection.value) : undefined,
);
const selectedNet = computed<TaskNetworkPerf | undefined>(() =>
  activeSection.value.startsWith('net:') ? networks.value.find(n => `net:${n.name}` === activeSection.value) : undefined,
);

function formatGiB(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 GB';
  const gib = bytes / (1024 ** 3);
  if (gib >= 100) return `${gib.toFixed(0)} GB`;
  return `${gib.toFixed(1)} GB`;
}

function formatSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return '—';
  if (bytes === 0) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
  const exp = Math.min(units.length - 1, Math.floor(Math.log(bytes) / Math.log(1024)));
  const value = bytes / (1024 ** exp);
  return `${value.toFixed(exp === 0 ? 0 : value >= 100 ? 0 : 1)} ${units[exp]}`;
}

function formatSpeed(mhz: number | null): string {
  if (!mhz || !Number.isFinite(mhz)) return '—';
  return `${(mhz / 1000).toFixed(2)} GHz`;
}

function formatDiskRate(bps: number): string {
  if (!Number.isFinite(bps) || bps <= 0) return '0 KB/s';
  if (bps >= 1024 * 1024) return `${(bps / (1024 * 1024)).toFixed(1)} MB/s`;
  return `${(bps / 1024).toFixed(0)} KB/s`;
}

function formatNetRate(bps: number): string {
  if (!Number.isFinite(bps) || bps <= 0) return '0 Kbps';
  const bits = bps * 8;
  if (bits >= 1_000_000_000) return `${(bits / 1_000_000_000).toFixed(2)} Gbps`;
  if (bits >= 1_000_000) return `${(bits / 1_000_000).toFixed(1)} Mbps`;
  return `${(bits / 1_000).toFixed(0)} Kbps`;
}

function formatUptime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return '0:00:00:00';
  const total = Math.floor(seconds);
  const days = Math.floor(total / 86400);
  const hours = Math.floor((total % 86400) / 3600);
  const mins = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${days}:${pad(hours)}:${pad(mins)}:${pad(secs)}`;
}

const memUsedPercent = computed(() => mem.value && mem.value.totalBytes > 0 ? (mem.value.usedBytes / mem.value.totalBytes) * 100 : 0);
const memCachedPercent = computed(() => mem.value && mem.value.totalBytes > 0 ? Math.min(100 - memUsedPercent.value, (mem.value.cachedBytes / mem.value.totalBytes) * 100) : 0);
</script>

<template>
  <div class="tm-perf" data-testid="tm-performance">
    <aside class="tm-perf-nav" role="tablist" :aria-label="t('性能')">
      <button
        type="button"
        class="tm-perf-item"
        :class="{ active: activeSection === 'cpu' }"
        data-testid="tm-perf-nav-cpu"
        role="tab"
        :aria-selected="activeSection === 'cpu'"
        @click="emit('update:section', 'cpu')"
      >
        <div class="tm-perf-spark">
          <TaskManagerChart mode="sparkline" :series="cpu?.history || []" color="blue" :height="38" />
        </div>
        <div class="tm-perf-meta">
          <strong>{{ t('CPU') }}</strong>
          <span>{{ cpu ? `${Math.round(cpu.utilization)}% ${cpu.currentSpeedMhz ? formatSpeed(cpu.currentSpeedMhz) : ''}` : '—' }}</span>
        </div>
      </button>

      <button
        type="button"
        class="tm-perf-item"
        :class="{ active: activeSection === 'memory' }"
        data-testid="tm-perf-nav-memory"
        role="tab"
        :aria-selected="activeSection === 'memory'"
        @click="emit('update:section', 'memory')"
      >
        <div class="tm-perf-spark">
          <TaskManagerChart mode="sparkline" :series="mem?.history || []" color="purple" :height="38" />
        </div>
        <div class="tm-perf-meta">
          <strong>{{ t('内存') }}</strong>
          <span>{{ mem ? `${formatGiB(mem.usedBytes)} / ${formatGiB(mem.totalBytes)} (${Math.round(mem.utilization)}%)` : '—' }}</span>
        </div>
      </button>

      <button
        v-for="(disk, idx) in disks"
        :key="disk.name"
        type="button"
        class="tm-perf-item"
        :class="{ active: activeSection === `disk:${disk.name}` }"
        :data-testid="`tm-perf-nav-disk-${disk.name}`"
        role="tab"
        :aria-selected="activeSection === `disk:${disk.name}`"
        @click="emit('update:section', `disk:${disk.name}`)"
      >
        <div class="tm-perf-spark">
          <TaskManagerChart mode="sparkline" :series="disk.activeHistory" color="green" :height="38" />
        </div>
        <div class="tm-perf-meta">
          <strong>{{ t('磁盘') }} {{ idx }} ({{ disk.name }})</strong>
          <span>{{ disk.mediaType }}</span>
          <span v-if="disk.usagePercent !== null">{{ Math.round(disk.activePercent) }}% · {{ t('已用') }} {{ Math.round(disk.usagePercent) }}%</span>
          <span v-else>{{ Math.round(disk.activePercent) }}%</span>
        </div>
      </button>

      <button
        v-for="net in networks"
        :key="net.name"
        type="button"
        class="tm-perf-item"
        :class="{ active: activeSection === `net:${net.name}` }"
        :data-testid="`tm-perf-nav-net-${net.name}`"
        role="tab"
        :aria-selected="activeSection === `net:${net.name}`"
        @click="emit('update:section', `net:${net.name}`)"
      >
        <div class="tm-perf-spark">
          <TaskManagerChart mode="sparkline" :series="net.rxHistory" :secondary="net.txHistory" color="amber" secondary-color="blue" :auto-scale="true" :max="1024" :height="38" />
        </div>
        <div class="tm-perf-meta">
          <strong>{{ net.name }}</strong>
          <span>{{ net.isWireless ? t('无线网络') : t('以太网') }}</span>
          <span>{{ t('发送') }}: {{ formatNetRate(net.txBytesPerSec) }} · {{ t('接收') }}: {{ formatNetRate(net.rxBytesPerSec) }}</span>
        </div>
      </button>
    </aside>

    <section class="tm-perf-detail">
      <div v-if="!perf" class="tm-perf-empty">
        <template v-if="sampling">
          <Icon name="refresh" :size="19" class="spinning" />
          <span>{{ t('正在采集进程与性能数据…') }}</span>
        </template>
        <template v-else-if="!connected">
          <Icon name="info" :size="19" />
          <span>{{ t('已连接服务器后开始实时采集。') }}</span>
        </template>
        <template v-else>
          <Icon name="gauge" :size="19" />
          <span>{{ t('暂无性能数据') }}</span>
        </template>
      </div>

      <!-- CPU -->
      <template v-else-if="activeSection === 'cpu' && cpu">
        <header class="tm-detail-head">
          <div>
            <h2>{{ t('CPU') }}</h2>
            <p class="tm-detail-sub">{{ cpu.model || cpu.architecture || 'CPU' }}</p>
          </div>
          <div class="tm-view-switch" role="group" :aria-label="t('CPU')">
            <button
              type="button"
              data-testid="tm-cpu-overall"
              :class="{ active: cpuView === 'overall' }"
              :aria-pressed="cpuView === 'overall'"
              @click="emit('update:cpuView', 'overall')"
            >{{ t('总体利用率') }}</button>
            <button
              type="button"
              data-testid="tm-cpu-cores"
              :class="{ active: cpuView === 'cores' }"
              :aria-pressed="cpuView === 'cores'"
              @click="emit('update:cpuView', 'cores')"
            >{{ t('逻辑处理器') }} ({{ cpu.logicalCores }})</button>
          </div>
        </header>

        <div class="tm-chart-caption">
          <span>{{ t('60 秒内的利用率 %') }}</span>
          <span>100%</span>
        </div>

        <div class="tm-chart-stage" :class="{ scrollable: cpuView === 'cores' && cpu.perCore.length > 24 }">
          <TaskManagerChart
            v-if="cpuView === 'overall'"
            mode="single"
            :series="cpu.history"
            :secondary="cpu.kernelHistory"
            color="blue"
            secondary-color="blue"
            :dashed-secondary="true"
            :max="100"
            :height="260"
            data-testid="tm-cpu-overall-chart"
          />
          <TaskManagerChart
            v-else
            mode="cores"
            :cores="cpu.perCore"
            color="blue"
            data-testid="tm-cpu-cores-chart"
          />
        </div>

        <div class="tm-stats-layout">
          <div class="tm-stats-big">
            <div><span>{{ t('利用率') }}</span><strong>{{ Math.round(cpu.utilization) }}%</strong></div>
            <div><span>{{ t('速度') }}</span><strong>{{ formatSpeed(cpu.currentSpeedMhz) }}</strong></div>
            <div><span>{{ t('内核时间') }}</span><strong>{{ cpu.kernelUtilization.toFixed(1) }}%</strong></div>
            <div><span>{{ t('进程') }}</span><strong>{{ cpu.processes.toLocaleString() }}</strong></div>
            <div><span>{{ t('线程') }}</span><strong>{{ cpu.threads.toLocaleString() }}</strong></div>
            <div><span>{{ t('句柄') }}</span><strong>{{ cpu.handles.toLocaleString() }}</strong></div>
            <div class="wide"><span>{{ t('正常运行时间') }}</span><strong>{{ formatUptime(cpu.uptimeSeconds) }}</strong></div>
          </div>
          <dl class="tm-stats-kv">
            <div><dt>{{ t('基准速度') }}</dt><dd>{{ formatSpeed(cpu.baseSpeedMhz) }}</dd></div>
            <div><dt>{{ t('最大速度') }}</dt><dd>{{ formatSpeed(cpu.maxSpeedMhz) }}</dd></div>
            <div><dt>{{ t('插槽') }}</dt><dd>{{ cpu.sockets ?? '—' }}</dd></div>
            <div><dt>{{ t('内核') }}</dt><dd>{{ cpu.physicalCores ?? '—' }}</dd></div>
            <div><dt>{{ t('逻辑处理器') }}</dt><dd>{{ cpu.logicalCores }}</dd></div>
            <div><dt>{{ t('虚拟化') }}</dt><dd>{{ cpu.virtualization || t('未检测到') }}</dd></div>
            <div v-if="cpu.l1Cache"><dt>{{ t('L1 缓存') }}</dt><dd>{{ cpu.l1Cache }}</dd></div>
            <div v-if="cpu.l2Cache"><dt>{{ t('L2 缓存') }}</dt><dd>{{ cpu.l2Cache }}</dd></div>
            <div v-if="cpu.l3Cache"><dt>{{ t('L3 缓存') }}</dt><dd>{{ cpu.l3Cache }}</dd></div>
            <div><dt>{{ t('平均负载') }}</dt><dd>{{ cpu.loadAvg.map(v => v.toFixed(2)).join(' / ') }}</dd></div>
          </dl>
        </div>
      </template>

      <!-- Memory -->
      <template v-else-if="activeSection === 'memory' && mem">
        <header class="tm-detail-head">
          <div>
            <h2>{{ t('内存') }}</h2>
            <p class="tm-detail-sub">{{ formatGiB(mem.totalBytes) }}</p>
          </div>
          <strong class="tm-detail-hero">{{ Math.round(mem.utilization) }}%</strong>
        </header>

        <div class="tm-chart-caption">
          <span>{{ t('内存使用情况') }}</span>
          <span>{{ formatGiB(mem.totalBytes) }}</span>
        </div>
        <TaskManagerChart mode="single" :series="mem.history" color="purple" :max="100" :height="220" data-testid="tm-memory-chart" />

        <div class="tm-mem-bar" role="img" :aria-label="t('内存使用情况')">
          <span class="seg-used" :style="{ width: `${memUsedPercent}%` }" />
          <span class="seg-cached" :style="{ width: `${memCachedPercent}%` }" />
        </div>
        <div class="tm-mem-legend">
          <span><i class="dot-used" />{{ t('使用中') }}: {{ formatGiB(mem.usedBytes) }}</span>
          <span><i class="dot-cached" />{{ t('已缓存') }}: {{ formatGiB(mem.cachedBytes) }}</span>
          <span><i class="dot-avail" />{{ t('可用') }}: {{ formatGiB(mem.availableBytes) }}</span>
        </div>

        <div class="tm-stats-layout">
          <div class="tm-stats-big">
            <div><span>{{ t('使用中') }}</span><strong>{{ formatGiB(mem.usedBytes) }}</strong></div>
            <div><span>{{ t('可用') }}</span><strong>{{ formatGiB(mem.availableBytes) }}</strong></div>
            <div><span>{{ t('已提交') }}</span><strong>{{ formatGiB(mem.committedBytes) }} / {{ formatGiB(mem.commitLimitBytes) }}</strong></div>
            <div><span>{{ t('已缓存') }}</span><strong>{{ formatGiB(mem.cachedBytes) }}</strong></div>
            <div><span>{{ t('可回收 Slab') }}</span><strong>{{ formatGiB(mem.slabReclaimableBytes) }}</strong></div>
            <div><span>{{ t('不可回收 Slab') }}</span><strong>{{ formatGiB(mem.slabUnreclaimableBytes) }}</strong></div>
          </div>
          <dl class="tm-stats-kv">
            <div><dt>{{ t('容量') }}</dt><dd>{{ formatGiB(mem.totalBytes) }}</dd></div>
            <div><dt>{{ t('交换空间') }}</dt><dd>{{ formatGiB(mem.swapUsedBytes) }} / {{ formatGiB(mem.swapTotalBytes) }}</dd></div>
          </dl>
        </div>
      </template>

      <!-- Disk -->
      <template v-else-if="selectedDisk">
        <header class="tm-detail-head">
          <div>
            <h2>{{ t('磁盘') }} ({{ selectedDisk.name }})</h2>
            <p class="tm-detail-sub">{{ selectedDisk.model || selectedDisk.mediaType }}</p>
          </div>
          <strong class="tm-detail-hero">{{ Math.round(selectedDisk.activePercent) }}%</strong>
        </header>

        <div class="tm-chart-caption">
          <span>{{ t('活动时间') }}</span>
          <span>100%</span>
        </div>
        <TaskManagerChart mode="single" :series="selectedDisk.activeHistory" color="green" :max="100" :height="170" data-testid="tm-disk-active-chart" />

        <div class="tm-chart-caption" style="margin-top: 10px;">
          <span>{{ t('磁盘传输速率') }}</span>
          <span>{{ formatDiskRate(diskRateCeiling) }}</span>
        </div>
        <TaskManagerChart mode="dual" :series="selectedDisk.readHistory" :secondary="selectedDisk.writeHistory" color="green" secondary-color="amber" :auto-scale="true" :max="1024 * 1024" :height="130" data-testid="tm-disk-rate-chart" @ceiling="diskRateCeiling = $event" />

        <div class="tm-disk-space" data-testid="tm-disk-space">
          <div class="tm-disk-space-head">
            <span>{{ t('磁盘空间') }}</span>
            <span v-if="selectedDisk.fsTotalBytes && selectedDisk.usedBytes !== null && selectedDisk.usagePercent !== null" data-testid="tm-disk-usage-summary">
              {{ formatSize(selectedDisk.usedBytes) }} / {{ formatSize(selectedDisk.fsTotalBytes) }} ({{ selectedDisk.usagePercent.toFixed(1) }}%)
            </span>
            <span v-else>{{ t('未挂载') }}</span>
          </div>
          <div v-if="selectedDisk.fsTotalBytes && selectedDisk.usagePercent !== null" class="tm-disk-bar" role="progressbar" aria-valuemin="0" aria-valuemax="100" :aria-valuenow="selectedDisk.usagePercent" :aria-label="t('磁盘空间')">
            <span class="seg-used" :style="{ width: `${Math.min(100, Math.max(0, selectedDisk.usagePercent))}%` }" />
          </div>
          <div v-if="selectedDisk.mountUsages.length > 1" class="tm-disk-mounts">
            <span v-for="mu in selectedDisk.mountUsages" :key="mu.path" :title="`${mu.path}: ${formatSize(mu.usedBytes)} / ${formatSize(mu.totalBytes)}`">
              {{ mu.path }} · {{ formatSize(mu.usedBytes) }} / {{ formatSize(mu.totalBytes) }} ({{ mu.usagePercent.toFixed(0) }}%)
            </span>
          </div>
        </div>

        <div class="tm-stats-layout">
          <div class="tm-stats-big">
            <div><span>{{ t('活动时间') }}</span><strong>{{ Math.round(selectedDisk.activePercent) }}%</strong></div>
            <div><span>{{ t('平均响应时间') }}</span><strong>{{ selectedDisk.avgResponseMs.toFixed(1) }} ms</strong></div>
            <div><span>{{ t('读取速度') }}</span><strong>{{ formatDiskRate(selectedDisk.readBytesPerSec) }}</strong></div>
            <div><span>{{ t('写入速度') }}</span><strong>{{ formatDiskRate(selectedDisk.writeBytesPerSec) }}</strong></div>
          </div>
          <dl class="tm-stats-kv">
            <div><dt>{{ t('总容量') }}</dt><dd>{{ formatSize(selectedDisk.sizeBytes) }}</dd></div>
            <div><dt>{{ t('已用空间') }}</dt><dd>{{ selectedDisk.usedBytes !== null ? formatSize(selectedDisk.usedBytes) : '—' }}</dd></div>
            <div><dt>{{ t('可用空间') }}</dt><dd>{{ selectedDisk.availableBytes !== null ? formatSize(selectedDisk.availableBytes) : '—' }}</dd></div>
            <div><dt>{{ t('类型') }}</dt><dd>{{ selectedDisk.mediaType }}</dd></div>
            <div><dt>{{ t('队列深度') }}</dt><dd>{{ selectedDisk.queueDepth }}</dd></div>
            <div><dt>{{ t('挂载点') }}</dt><dd>{{ selectedDisk.mountPoints.length ? selectedDisk.mountPoints.join(', ') : '—' }}</dd></div>
          </dl>
        </div>
      </template>

      <!-- Network -->
      <template v-else-if="selectedNet">
        <header class="tm-detail-head">
          <div>
            <h2>{{ selectedNet.name }}</h2>
            <p class="tm-detail-sub">{{ selectedNet.isWireless ? t('无线网络') : t('以太网') }} · {{ selectedNet.state }}</p>
          </div>
          <strong class="tm-detail-hero">{{ formatNetRate(selectedNet.rxBytesPerSec + selectedNet.txBytesPerSec) }}</strong>
        </header>

        <div class="tm-chart-caption">
          <span>{{ t('吞吐量') }} ({{ t('接收') }} / {{ t('发送') }})</span>
          <span>{{ formatNetRate(netRateCeiling) }}</span>
        </div>
        <TaskManagerChart mode="dual" :series="selectedNet.rxHistory" :secondary="selectedNet.txHistory" color="amber" secondary-color="blue" :auto-scale="true" :max="1024" :height="240" data-testid="tm-net-chart" @ceiling="netRateCeiling = $event" />

        <div class="tm-stats-layout">
          <div class="tm-stats-big">
            <div><span>{{ t('发送') }}</span><strong>{{ formatNetRate(selectedNet.txBytesPerSec) }}</strong></div>
            <div><span>{{ t('接收') }}</span><strong>{{ formatNetRate(selectedNet.rxBytesPerSec) }}</strong></div>
            <div><span>{{ t('累计接收') }}</span><strong>{{ formatSize(selectedNet.rxTotalBytes) }}</strong></div>
            <div><span>{{ t('累计发送') }}</span><strong>{{ formatSize(selectedNet.txTotalBytes) }}</strong></div>
          </div>
          <dl class="tm-stats-kv">
            <div><dt>{{ t('链路速度') }}</dt><dd>{{ selectedNet.speedMbps ? `${selectedNet.speedMbps} Mbps` : '—' }}</dd></div>
            <div><dt>IPv4</dt><dd>{{ selectedNet.ipv4.length ? selectedNet.ipv4.join(', ') : '—' }}</dd></div>
            <div><dt>IPv6</dt><dd>{{ selectedNet.ipv6.length ? selectedNet.ipv6.join(', ') : '—' }}</dd></div>
          </dl>
        </div>
      </template>
    </section>
  </div>
</template>

<style scoped>
.tm-perf { display: grid; grid-template-columns: 230px minmax(0, 1fr); gap: 16px; flex: 1; min-height: 0; }
.tm-perf-nav { display: flex; flex-direction: column; gap: 6px; overflow-y: auto; padding-right: 4px; border-right: 1px solid var(--line); }
.tm-perf-item { display: flex; align-items: center; gap: 10px; padding: 8px; border: 1px solid transparent; border-radius: var(--radius-sm); background: transparent; color: var(--text); text-align: left; cursor: pointer; }
.tm-perf-item:hover { background: var(--surface-soft); }
.tm-perf-item.active { background: var(--accent-soft); border-color: var(--accent-border); }
.tm-perf-spark { width: 64px; flex-shrink: 0; }
.tm-perf-meta { display: flex; flex-direction: column; gap: 2px; min-width: 0; flex: 1; }
.tm-perf-meta strong { font-size: 12.5px; font-weight: 600; color: var(--text); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.tm-perf-meta span { font-size: 11px; color: var(--text-subtle); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-variant-numeric: tabular-nums; }

.tm-perf-detail { display: flex; flex-direction: column; min-width: 0; min-height: 0; overflow-y: auto; padding-right: 4px; }
.tm-perf-empty { display: flex; align-items: center; justify-content: center; gap: 10px; flex: 1; color: var(--text-subtle); font-size: 13px; }
.tm-detail-head { display: flex; align-items: flex-start; justify-content: space-between; gap: 12px; margin-bottom: 12px; flex-wrap: wrap; }
.tm-detail-head h2 { font-size: 20px; font-weight: 700; color: var(--text); line-height: 1.2; }
.tm-detail-sub { font-size: 12px; color: var(--text-subtle); margin-top: 3px; }
.tm-detail-hero { font-size: 20px; font-weight: 700; color: var(--text); font-variant-numeric: tabular-nums; }
.tm-view-switch { display: inline-flex; padding: 2px; border-radius: 999px; background: var(--segment-bg, var(--surface-soft)); border: 1px solid var(--line); }
.tm-view-switch button { border: 0; background: transparent; color: var(--text-secondary); font-size: 12px; padding: 4px 12px; border-radius: 999px; cursor: pointer; font-weight: 500; }
.tm-view-switch button.active { background: var(--segment-active-bg, var(--primary-bg)); color: var(--segment-active-fg, var(--primary-fg)); box-shadow: var(--segment-active-shadow, none); font-weight: 600; }
.tm-chart-caption { display: flex; justify-content: space-between; font-size: 11px; color: var(--text-subtle); margin-bottom: 4px; }
.tm-chart-stage.scrollable { max-height: 360px; overflow-y: auto; border: 1px solid var(--line); border-radius: 6px; padding: 6px; background: var(--surface-input); }

.tm-mem-bar { display: flex; height: 14px; border-radius: 4px; overflow: hidden; margin-top: 12px; background: var(--surface-input); border: 1px solid var(--surface-border); }
.tm-mem-bar .seg-used { background: var(--purple); transition: width 0.25s ease; }
.tm-mem-bar .seg-cached { background: color-mix(in srgb, var(--purple) 36%, transparent); transition: width 0.25s ease; }
.tm-mem-legend { display: flex; gap: 16px; margin-top: 6px; font-size: 11.5px; color: var(--text-secondary); flex-wrap: wrap; }
.tm-mem-legend span { display: inline-flex; align-items: center; gap: 6px; }
.tm-mem-legend i { width: 9px; height: 9px; border-radius: 2px; display: inline-block; }
.tm-mem-legend .dot-used { background: var(--purple); }
.tm-mem-legend .dot-cached { background: color-mix(in srgb, var(--purple) 36%, transparent); border: 1px solid var(--purple); }
.tm-mem-legend .dot-avail { background: var(--surface-input); border: 1px solid var(--surface-border); }
.tm-disk-space { margin-top: 12px; display: flex; flex-direction: column; gap: 6px; }
.tm-disk-space-head { display: flex; justify-content: space-between; gap: 12px; font-size: 11.5px; color: var(--text-secondary); font-variant-numeric: tabular-nums; }
.tm-disk-bar { display: flex; height: 10px; border-radius: 4px; overflow: hidden; background: var(--surface-input); border: 1px solid var(--surface-border); }
.tm-disk-bar .seg-used { background: var(--green); transition: width 0.25s ease; }
.tm-disk-mounts { display: flex; flex-wrap: wrap; gap: 6px 12px; font-size: 11px; color: var(--text-subtle); font-variant-numeric: tabular-nums; }

.tm-stats-layout { display: grid; grid-template-columns: minmax(220px, 1.1fr) minmax(200px, 1fr); gap: 20px; margin-top: 16px; padding-top: 14px; border-top: 1px solid var(--line); }
.tm-stats-big { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 12px 16px; align-content: start; }
.tm-stats-big div { display: flex; flex-direction: column; gap: 2px; }
.tm-stats-big div.wide { grid-column: span 2; }
.tm-stats-big span { font-size: 11px; color: var(--text-subtle); }
.tm-stats-big strong { font-size: 17px; font-weight: 700; color: var(--text); font-variant-numeric: tabular-nums; overflow-wrap: anywhere; }
.tm-stats-kv { display: flex; flex-direction: column; gap: 6px; margin: 0; font-size: 12px; }
.tm-stats-kv div { display: flex; justify-content: space-between; gap: 12px; border-bottom: 1px dashed var(--line); padding-bottom: 4px; }
.tm-stats-kv dt { color: var(--text-subtle); white-space: nowrap; }
.tm-stats-kv dd { margin: 0; color: var(--text); font-weight: 500; text-align: right; overflow-wrap: anywhere; font-variant-numeric: tabular-nums; }

@media (max-width: 900px) {
  .tm-perf { grid-template-columns: 1fr; }
  .tm-perf-nav { flex-direction: row; border-right: 0; border-bottom: 1px solid var(--line); padding-bottom: 8px; }
  .tm-perf-item { min-width: 150px; }
  .tm-stats-layout { grid-template-columns: 1fr; }
}
</style>
