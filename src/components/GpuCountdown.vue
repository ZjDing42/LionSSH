<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import Icon from './Icon.vue';
import { t } from '../i18n';

const props = defineProps<{
  active: boolean; sampling: boolean; confirming: boolean;
  next: number; duration: number; interval: number; updated: string;
}>();
const remaining = ref(0);
const progress = computed(() => Math.min(1, remaining.value / props.duration));
const countdown = computed(() => {
  if (!props.active) return '—';
  if (props.confirming) return t('确认中');
  if (props.sampling) return t('采样中');
  if (!props.next) return t('等待采样');
  return t('{0} 秒', { '0': Math.min(props.interval, Math.ceil(remaining.value / 1000)) });
});

const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
let timer: ReturnType<typeof setTimeout> | undefined;
function sync() {
  clearTimeout(timer);
  if (document.hidden) return;
  if (!props.active || props.sampling || !props.next) { remaining.value = 0; return; }

  // SVG dash animations repaint every frame. Align sparse updates with the
  // worker's deadline so delayed timers never accumulate drift.
  remaining.value = Math.max(0, props.next - Date.now());
  const step = props.duration < 10000 && !reducedMotion.matches ? 250 : 1000;
  if (remaining.value) timer = setTimeout(sync, remaining.value % step || step);
}
watch(() => [props.active, props.sampling, props.next, props.duration], sync);
onMounted(() => {
  reducedMotion.addEventListener('change', sync);
  document.addEventListener('visibilitychange', sync);
  sync();
});
onBeforeUnmount(() => {
  reducedMotion.removeEventListener('change', sync);
  document.removeEventListener('visibilitychange', sync);
  clearTimeout(timer);
});
</script>

<template>
  <div class="poll-clock">
    <span class="clock-circle gpu-progress-ring" :class="{ paused: !active, sampling }" data-testid="gpu-progress-ring"
      :data-progress="progress.toFixed(4)" :data-sampling="sampling" aria-hidden="true">
      <svg width="44" height="44" viewBox="0 0 44 44">
        <circle class="gpu-progress-track" cx="22" cy="22" r="18" pathLength="100" />
        <circle class="gpu-progress-value" cx="22" cy="22" r="18" pathLength="100" transform="rotate(-90 22 22)"
          :stroke-dasharray="sampling ? '25 100' : `${progress * 100} 100`"
          :stroke-linecap="sampling || progress > 0 ? 'round' : 'butt'" />
      </svg>
      <Icon class="gpu-progress-center" name="clock" :size="19" />
    </span>
    <div>
      <span class="clock-label">{{ t('下一次检测') }}</span>
      <strong data-testid="gpu-countdown">{{ countdown }}</strong>
      <small>{{ t('更新于') }} {{ updated }}</small>
    </div>
  </div>
</template>
