<script setup lang="ts">
import { onMounted, onUnmounted, ref, watch } from 'vue';
import type { TaskCorePerf } from '../types';

const props = withDefaults(defineProps<{
  mode: 'single' | 'dual' | 'sparkline' | 'cores';
  series?: number[];
  secondary?: number[];
  cores?: TaskCorePerf[];
  max?: number;
  autoScale?: boolean;
  color?: 'blue' | 'purple' | 'green' | 'amber';
  secondaryColor?: 'blue' | 'purple' | 'green' | 'amber';
  dashedSecondary?: boolean;
  showGrid?: boolean;
  height?: number;
}>(), {
  series: () => [],
  secondary: () => [],
  cores: () => [],
  max: 100,
  autoScale: false,
  color: 'blue',
  secondaryColor: 'green',
  dashedSecondary: true,
  showGrid: true,
  height: 220,
});

const host = ref<HTMLElement | null>(null);
const canvas = ref<HTMLCanvasElement | null>(null);
const POINTS = 60;

const emit = defineEmits<{ ceiling: [value: number] }>();

let observer: ResizeObserver | undefined;
let themeObserver: MutationObserver | undefined;
let dprMedia: MediaQueryList | undefined;
let rafId: number | null = null;
let lastCeiling: number | null = null;

function emitCeiling(value: number) {
  if (lastCeiling !== value) {
    lastCeiling = value;
    emit('ceiling', value);
  }
}

function cssVar(name: string, fallback: string): string {
  if (typeof getComputedStyle === 'undefined') return fallback;
  const el = host.value || document.documentElement;
  const val = getComputedStyle(el).getPropertyValue(name).trim();
  return val || fallback;
}

function strokeFor(name: 'blue' | 'purple' | 'green' | 'amber'): string {
  switch (name) {
    case 'purple': return cssVar('--purple', '#795c9f');
    case 'green': return cssVar('--green', '#28745f');
    case 'amber': return cssVar('--amber', '#866329');
    default: return cssVar('--blue', '#315eb8');
  }
}

function withAlpha(color: string, alpha: number): string {
  const hex = color.match(/^#([0-9a-f]{3}|[0-9a-f]{6}|[0-9a-f]{8})$/i);
  if (hex) {
    let h = hex[1];
    if (h.length === 3) h = h.split('').map(c => c + c).join('');
    const r = parseInt(h.slice(0, 2), 16);
    const g = parseInt(h.slice(2, 4), 16);
    const b = parseInt(h.slice(4, 6), 16);
    return `rgba(${r}, ${g}, ${b}, ${alpha})`;
  }
  const rgb = color.match(/^rgba?\(([^)]+)\)$/i);
  if (rgb) {
    const parts = rgb[1].split(',').map(s => s.trim());
    if (parts.length >= 3) return `rgba(${parts[0]}, ${parts[1]}, ${parts[2]}, ${alpha})`;
  }
  return color;
}

function padded(values: number[], length = POINTS): number[] {
  const slice = values.slice(-length);
  if (slice.length >= length) return slice;
  return [...new Array<number>(length - slice.length).fill(0), ...slice];
}

function computeCeiling(a: number[], b: number[]): number {
  if (!props.autoScale) return Math.max(1, props.max);
  let peak = 0;
  for (const v of a) if (v > peak) peak = v;
  for (const v of b) if (v > peak) peak = v;
  if (peak <= 0) return Math.max(1, props.max);
  const target = peak * 1.18;
  const pow = 10 ** Math.floor(Math.log10(target));
  const norm = target / pow;
  const nice = norm <= 1.2 ? 1.2 : norm <= 2 ? 2 : norm <= 2.5 ? 2.5 : norm <= 5 ? 5 : 10;
  return Math.max(1, nice * pow);
}

function drawGrid(ctx: CanvasRenderingContext2D, x: number, y: number, w: number, h: number, cols: number, rows: number, lineColor: string) {
  ctx.save();
  ctx.strokeStyle = lineColor;
  ctx.lineWidth = 1;
  ctx.beginPath();
  for (let i = 1; i < cols; i += 1) {
    const gx = Math.round(x + (w * i) / cols) + 0.5;
    ctx.moveTo(gx, y);
    ctx.lineTo(gx, y + h);
  }
  for (let j = 1; j < rows; j += 1) {
    const gy = Math.round(y + (h * j) / rows) + 0.5;
    ctx.moveTo(x, gy);
    ctx.lineTo(x + w, gy);
  }
  ctx.stroke();
  ctx.restore();
}

function drawSeries(
  ctx: CanvasRenderingContext2D,
  values: number[],
  x: number,
  y: number,
  w: number,
  h: number,
  ceiling: number,
  stroke: string,
  fillAlpha: number,
  lineWidth = 1.6,
  dashed = false,
) {
  const data = padded(values);
  const step = w / Math.max(1, data.length - 1);
  ctx.save();
  ctx.beginPath();
  ctx.rect(x, y, w, h);
  ctx.clip();

  ctx.beginPath();
  data.forEach((raw, idx) => {
    const val = Math.max(0, Math.min(ceiling, Number.isFinite(raw) ? raw : 0));
    const px = x + idx * step;
    const py = y + h - (val / ceiling) * h;
    if (idx === 0) ctx.moveTo(px, py);
    else ctx.lineTo(px, py);
  });

  if (fillAlpha > 0) {
    ctx.save();
    ctx.lineTo(x + w, y + h);
    ctx.lineTo(x, y + h);
    ctx.closePath();
    ctx.fillStyle = withAlpha(stroke, fillAlpha);
    ctx.fill();
    ctx.restore();
  }

  ctx.beginPath();
  data.forEach((raw, idx) => {
    const val = Math.max(0, Math.min(ceiling, Number.isFinite(raw) ? raw : 0));
    const px = x + idx * step;
    const py = y + h - (val / ceiling) * h;
    if (idx === 0) ctx.moveTo(px, py);
    else ctx.lineTo(px, py);
  });
  ctx.strokeStyle = stroke;
  ctx.lineWidth = lineWidth;
  ctx.lineJoin = 'round';
  if (dashed) ctx.setLineDash([4, 3]);
  ctx.stroke();
  ctx.restore();
}

function coreGridDims(count: number, width: number): { cols: number; rows: number; cellH: number } {
  const safeCount = Math.max(1, count);
  let cols: number;
  if (safeCount <= 2) cols = safeCount;
  else if (safeCount <= 4) cols = 2;
  else if (safeCount <= 8) cols = 4;
  else if (safeCount <= 16) cols = 4;
  else if (safeCount <= 36) cols = Math.max(4, Math.min(6, Math.floor(width / 120)));
  else cols = Math.max(4, Math.min(12, Math.floor(width / 96)));
  const rows = Math.ceil(safeCount / cols);
  const cellH = safeCount <= 8 ? 110 : safeCount <= 16 ? 88 : safeCount <= 36 ? 70 : 54;
  return { cols, rows, cellH };
}

function paint() {
  const el = canvas.value;
  const container = host.value;
  if (!el || !container) return;
  const width = Math.max(1, Math.floor(container.clientWidth));
  let height = Math.max(1, Math.floor(props.mode === 'cores'
    ? (() => {
        const gap = 8;
        const { rows, cellH } = coreGridDims(props.cores.length, width);
        return Math.max(240, rows * cellH + Math.max(0, rows - 1) * gap + 2);
      })()
    : (container.clientHeight || props.height)));

  const dpr = Math.min(2, window.devicePixelRatio || 1);
  if (el.width !== Math.round(width * dpr) || el.height !== Math.round(height * dpr)) {
    el.width = Math.round(width * dpr);
    el.height = Math.round(height * dpr);
    el.style.width = `${width}px`;
    el.style.height = `${height}px`;
  }

  const ctx = el.getContext('2d');
  if (!ctx) return;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, width, height);

  const primaryStroke = strokeFor(props.color);
  const secStroke = strokeFor(props.secondaryColor);
  const borderColor = cssVar('--surface-border', '#d9dfe8');
  const gridColor = withAlpha(cssVar('--text-subtle', '#747f91'), 0.14);
  const bg = cssVar('--surface-input', 'transparent');
  const textColor = cssVar('--text-secondary', '#55657b');
  const subtleColor = cssVar('--text-subtle', '#747f91');

  if (props.mode === 'cores') {
    const cores = props.cores;
    if (!cores.length) return;
    const gap = 8;
    const { cols, cellH } = coreGridDims(cores.length, width);
    const cellW = (width - gap * (cols - 1)) / cols;
    ctx.font = '600 10px ui-monospace, SFMono-Regular, Menlo, Consolas, monospace';
    ctx.textBaseline = 'top';

    cores.forEach((core, idx) => {
      const col = idx % cols;
      const row = Math.floor(idx / cols);
      const cx = col * (cellW + gap);
      const cy = row * (cellH + gap);

      ctx.fillStyle = bg;
      ctx.fillRect(cx, cy, cellW, cellH);
      drawGrid(ctx, cx, cy, cellW, cellH, 4, 2, gridColor);
      drawSeries(ctx, core.history || [], cx, cy, cellW, cellH, 100, primaryStroke, 0.16, 1.25);

      ctx.strokeStyle = withAlpha(primaryStroke, 0.35);
      ctx.lineWidth = 1;
      ctx.strokeRect(cx + 0.5, cy + 0.5, cellW - 1, cellH - 1);

      ctx.fillStyle = subtleColor;
      ctx.textAlign = 'left';
      ctx.fillText(`${core.index}`, cx + 4, cy + 3);
      ctx.fillStyle = textColor;
      ctx.textAlign = 'right';
      ctx.fillText(`${Math.round(core.utilization)}%`, cx + cellW - 4, cy + 3);
    });
    return;
  }

  ctx.fillStyle = bg;
  ctx.fillRect(0, 0, width, height);

  if (props.mode === 'sparkline') {
    const ceiling = computeCeiling(props.series, props.secondary);
    emitCeiling(ceiling);
    drawSeries(ctx, props.series, 0, 1, width, height - 2, ceiling, primaryStroke, 0.18, 1.25);
    if (props.secondary.length) {
      drawSeries(ctx, props.secondary, 0, 1, width, height - 2, ceiling, secStroke, 0, 1.15, true);
    }
    ctx.strokeStyle = withAlpha(primaryStroke, 0.45);
    ctx.lineWidth = 1;
    ctx.strokeRect(0.5, 0.5, width - 1, height - 1);
    return;
  }

  if (props.showGrid) {
    drawGrid(ctx, 0, 0, width, height, 10, 4, gridColor);
  }
  const ceiling = computeCeiling(props.series, props.secondary);
  emitCeiling(ceiling);
  drawSeries(ctx, props.series, 0, 1, width, height - 2, ceiling, primaryStroke, 0.18, 1.6);
  if (props.secondary.length) {
    drawSeries(ctx, props.secondary, 0, 1, width, height - 2, ceiling, secStroke, props.mode === 'dual' ? 0.08 : 0, 1.4, props.dashedSecondary);
  }
  ctx.strokeStyle = borderColor;
  ctx.lineWidth = 1;
  ctx.strokeRect(0.5, 0.5, width - 1, height - 1);
}

function schedulePaint() {
  if (rafId !== null) return;
  rafId = requestAnimationFrame(() => {
    rafId = null;
    paint();
  });
}

watch(() => [props.mode, props.series, props.secondary, props.cores, props.max, props.autoScale, props.color, props.secondaryColor, props.height], schedulePaint, { deep: true });

function watchDpr() {
  dprMedia?.removeEventListener('change', onDprChange);
  if (typeof window.matchMedia === 'function') {
    dprMedia = window.matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
    dprMedia.addEventListener('change', onDprChange);
  }
}

function onDprChange() {
  schedulePaint();
  watchDpr();
}

onMounted(() => {
  paint();
  if (host.value && typeof ResizeObserver !== 'undefined') {
    observer = new ResizeObserver(schedulePaint);
    observer.observe(host.value);
  }
  if (typeof MutationObserver !== 'undefined') {
    themeObserver = new MutationObserver(schedulePaint);
    themeObserver.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme', 'data-skin'] });
  }
  watchDpr();
});

onUnmounted(() => {
  if (rafId !== null) cancelAnimationFrame(rafId);
  observer?.disconnect();
  themeObserver?.disconnect();
  dprMedia?.removeEventListener('change', onDprChange);
});
</script>

<template>
  <div
    ref="host"
    class="tm-chart"
    :class="`tm-chart-${mode}`"
    :style="mode !== 'cores' ? { height: `${height}px` } : undefined"
  >
    <canvas ref="canvas" aria-hidden="true" />
  </div>
</template>

<style scoped>
.tm-chart { position: relative; width: 100%; min-width: 0; overflow: hidden; border-radius: 6px; }
.tm-chart canvas { display: block; width: 100%; }
.tm-chart-sparkline { border-radius: 4px; }
.tm-chart-cores { border-radius: 0; }
</style>
