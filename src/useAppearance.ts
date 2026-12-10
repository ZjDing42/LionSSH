import { computed, onMounted, onUnmounted, provide, ref, watch } from 'vue';
import type { ComputedRef, InjectionKey, Ref } from 'vue';
import type { ITheme } from '@xterm/xterm';
import { applyAppearanceRoot, readAppearanceCache, writeAppearanceCache } from './appearance-bootstrap';
import { previewBackground } from './preview-background';
import { getSkin, terminalTheme } from './themes/registry';
import type { SkinId } from './themes/registry';
import type { AppearanceState, LionApi, ThemeState } from './types';

const IMAGE_TYPES: Readonly<Record<string, string>> = {
  png: 'image/png', jpg: 'image/jpeg', jpeg: 'image/jpeg', webp: 'image/webp',
  gif: 'image/gif', bmp: 'image/bmp', avif: 'image/avif',
};
const IMAGE_LIMIT = 15 * 1024 * 1024;
const MAX_IMAGE_SIDE = 16_384;
const MAX_IMAGE_PIXELS = 64_000_000;

export const terminalThemeKey: InjectionKey<ComputedRef<ITheme>> = Symbol('terminalTheme');

export const DEFAULT_BLUR = 45;
export const MAX_BLUR_PX = 40;

export function clampOpacity(value: number) {
  return Math.min(100, Math.max(0, Math.round(value)));
}

export function blurPercentToPx(percent: number) {
  return Number((clampOpacity(percent) * (MAX_BLUR_PX / 100)).toFixed(2));
}

export function useAppearance(api: LionApi | undefined, theme: Ref<ThemeState>, onError?: (error: unknown) => void) {
  const cachedOpacity = readAppearanceCache('lion-background-opacity');
  const previewOpacityValue = cachedOpacity?.trim() ? Number(cachedOpacity) : Number.NaN;
  const cachedBlur = readAppearanceCache('lion-background-blur');
  const previewBlurValue = cachedBlur?.trim() ? Number(cachedBlur) : Number.NaN;
  const state = ref<AppearanceState>({
    skin: getSkin(readAppearanceCache('lion-skin')).id,
    background: {
      file: null,
      opacity: !api && Number.isFinite(previewOpacityValue) ? clampOpacity(previewOpacityValue) : 30,
      blur: !api && Number.isFinite(previewBlurValue) ? clampOpacity(previewBlurValue) : DEFAULT_BLUR,
      revision: 0,
    },
    revision: -1,
  });
  const imageUrl = ref<string>();
  const draftOpacity = ref<number>();
  const opacity = computed(() => draftOpacity.value ?? state.value.background.opacity);
  const draftBlur = ref<number>();
  const blur = computed(() => draftBlur.value ?? state.value.background.blur ?? DEFAULT_BLUR);
  const busy = ref(false);
  const liveTerminalTheme = computed(() => terminalTheme(state.value.skin, theme.value.resolved, Boolean(imageUrl.value)));
  provide(terminalThemeKey, liveTerminalTheme);

  const root = document.documentElement;
  watch(() => [state.value.skin, theme.value.resolved] as const, ([skin, mode]) => {
    applyAppearanceRoot(skin, mode);
  }, { immediate: true, flush: 'sync' });
  watch([imageUrl, opacity, blur, liveTerminalTheme], ([url, opacityValue, blurValue, palette]) => {
    if (url) root.dataset.hasBg = 'true';
    else delete root.dataset.hasBg;
    const blurPx = blurPercentToPx(blurValue);
    const scale = blurPx > 0 ? Number((1 + blurPx / 450).toFixed(4)) : 1;
    const saturate = blurPx > 0 ? Number((1 + Math.min(0.2, blurPx / 100)).toFixed(3)) : 1;
    root.style.setProperty('--app-bg-opacity', String(opacityValue / 100));
    root.style.setProperty('--app-bg-blur', `${blurPx}px`);
    root.style.setProperty('--app-bg-scale', String(scale));
    root.style.setProperty('--app-bg-saturate', String(saturate));
    root.style.setProperty('--terminal-bg', palette.background!);
    root.style.setProperty('--terminal-fg', palette.foreground!);
  }, { immediate: true, flush: 'sync' });

  let unsubscribe: (() => void) | undefined;
  let imageGeneration = 0;
  let disposed = false;
  let decodedCandidate: { file: string; url: string } | undefined;
  function setImageUrl(url?: string) {
    const oldUrl = imageUrl.value;
    imageUrl.value = url;
    if (oldUrl) URL.revokeObjectURL(oldUrl);
  }

  async function decodeImage(blob: Blob) {
    const url = URL.createObjectURL(blob);
    const image = new Image();
    image.src = url;
    try {
      await image.decode();
    } catch {
      URL.revokeObjectURL(url);
      throw Error('背景图片格式无效');
    }
    if (!image.naturalWidth || !image.naturalHeight || image.naturalWidth > MAX_IMAGE_SIDE
      || image.naturalHeight > MAX_IMAGE_SIDE || image.naturalWidth * image.naturalHeight > MAX_IMAGE_PIXELS) {
      URL.revokeObjectURL(url);
      throw Error('背景图片尺寸超出限制');
    }
    return url;
  }

  async function loadImage(generation: number, read: () => Promise<Blob | undefined>) {
    try {
      const blob = await read();
      if (disposed || generation !== imageGeneration) return;
      const url = blob ? await decodeImage(blob) : undefined;
      if (disposed || generation !== imageGeneration) {
        if (url) URL.revokeObjectURL(url);
      } else {
        setImageUrl(url);
      }
    } catch (error) {
      if (disposed || generation !== imageGeneration) return;
      setImageUrl();
      onError?.(error);
    }
  }

  function receive(next?: AppearanceState) {
    if (!next || disposed || next.revision < state.value.revision) return;
    const previous = state.value.background;
    const { file, revision } = next.background;
    const skin = getSkin(next.skin).id;
    const normalizedBlur = typeof next.background.blur === 'number' && Number.isFinite(next.background.blur)
      ? clampOpacity(next.background.blur)
      : state.value.background.blur ?? DEFAULT_BLUR;
    state.value = { ...next, skin, background: { ...next.background, blur: normalizedBlur } };
    writeAppearanceCache('lion-skin', skin);
    if (previous.file === file && previous.revision === revision) return;
    const generation = ++imageGeneration;
    if (!file) {
      setImageUrl();
      return;
    }
    if (decodedCandidate?.file === file) {
      setImageUrl(decodedCandidate.url);
      decodedCandidate = undefined;
      return;
    }
    const mime = IMAGE_TYPES[file.split('.').pop() ?? ''];
    if (api?.getBackgroundImage && mime) {
      void loadImage(generation, async () => new Blob([await api.getBackgroundImage(revision)], { type: mime }));
    }
  }

  onMounted(() => {
    unsubscribe = api?.onAppearance?.(receive);
    if (!api) void loadImage(++imageGeneration, () => previewBackground());
  });
  onUnmounted(() => {
    disposed = true;
    unsubscribe?.();
    setImageUrl();
    if (decodedCandidate) {
      URL.revokeObjectURL(decodedCandidate.url);
      decodedCandidate = undefined;
    }
    delete root.dataset.hasBg;
    root.style.removeProperty('--app-bg-opacity');
    root.style.removeProperty('--app-bg-blur');
    root.style.removeProperty('--app-bg-scale');
    root.style.removeProperty('--app-bg-saturate');
    root.style.removeProperty('--terminal-bg');
    root.style.removeProperty('--terminal-fg');
  });

  async function change(mutator: () => Promise<void> | void) {
    if (busy.value) return;
    busy.value = true;
    try { await mutator(); }
    catch (error) { if (!disposed) onError?.(error); }
    finally { busy.value = false; }
  }

  function selectSkin(skin: SkinId) {
    if (skin === state.value.skin) return;
    return change(async () => {
      if (api?.setSkin) receive(await api.setSkin(skin));
      else {
        state.value = { ...state.value, skin };
        writeAppearanceCache('lion-skin', skin);
      }
    });
  }

  async function pickNativeImage(native: LionApi) {
    const staged = await native.pickBackgroundImage();
    if (!staged) return;
    let committed = false;
    try {
      if (disposed) return;
      const type = IMAGE_TYPES[staged.file.split('.').pop() ?? ''];
      if (!type) throw Error('背景图片格式无效');
      const bytes = await native.getStagedBackgroundImage(staged.token);
      if (disposed) return;
      const url = await decodeImage(new Blob([bytes], { type }));
      if (disposed) {
        URL.revokeObjectURL(url);
        return;
      }
      decodedCandidate = { file: staged.file, url };
      const next = await native.commitBackgroundImage(staged.token);
      committed = true;
      receive(next);
    } finally {
      if (decodedCandidate?.file === staged.file) {
        URL.revokeObjectURL(decodedCandidate.url);
        decodedCandidate = undefined;
      }
      if (!committed) await native.discardBackgroundImage(staged.token).catch(() => {});
    }
  }

  function pickImage(file?: File) {
    return change(async () => {
      if (api?.pickBackgroundImage) {
        await pickNativeImage(api);
        return;
      }
      if (!file) return;
      if (file.size > IMAGE_LIMIT) throw Error('背景图片须小于或等于 15 MB');
      const type = IMAGE_TYPES[file.name.split('.').pop()?.toLowerCase() ?? ''];
      if (!type) throw Error('背景图片格式无效');
      const generation = ++imageGeneration;
      const image = new File([file], file.name, { type, lastModified: file.lastModified });
      const url = await decodeImage(image);
      try {
        await previewBackground(image);
        if (!disposed && generation === imageGeneration) {
          setImageUrl(url);
          return;
        }
      } catch (error) {
        URL.revokeObjectURL(url);
        throw error;
      }
      URL.revokeObjectURL(url);
    });
  }

  function clearImage() {
    return change(async () => {
      if (api?.clearBackgroundImage) receive(await api.clearBackgroundImage());
      else {
        ++imageGeneration;
        await previewBackground(null);
        setImageUrl();
      }
    });
  }

  let savingOpacity = false;
  let pendingOpacity: number | undefined;
  let opacityEdit = 0;
  function previewOpacity(value: number) {
    opacityEdit++;
    draftOpacity.value = clampOpacity(value);
  }
  async function commitOpacity(value: number) {
    previewOpacity(value);
    pendingOpacity = draftOpacity.value;
    if (savingOpacity) return;
    savingOpacity = true;
    try {
      while (pendingOpacity !== undefined && !disposed) {
        const next = pendingOpacity;
        const edit = opacityEdit;
        pendingOpacity = undefined;
        try {
          if (next !== state.value.background.opacity) {
            if (api?.setBackgroundOpacity) receive(await api.setBackgroundOpacity(next));
            else {
              state.value.background.opacity = next;
              writeAppearanceCache('lion-background-opacity', String(next));
            }
          }
        } catch (error) {
          if (!disposed) onError?.(error);
        }
        if (edit === opacityEdit) draftOpacity.value = undefined;
      }
    } finally {
      savingOpacity = false;
    }
  }

  let savingBlur = false;
  let pendingBlur: number | undefined;
  let blurEdit = 0;
  function previewBlur(value: number) {
    blurEdit++;
    draftBlur.value = clampOpacity(value);
  }
  async function commitBlur(value: number) {
    previewBlur(value);
    pendingBlur = draftBlur.value;
    if (savingBlur) return;
    savingBlur = true;
    try {
      while (pendingBlur !== undefined && !disposed) {
        const next = pendingBlur;
        const edit = blurEdit;
        pendingBlur = undefined;
        try {
          if (next !== (state.value.background.blur ?? DEFAULT_BLUR)) {
            if (api?.setBackgroundBlur) receive(await api.setBackgroundBlur(next));
            else {
              state.value.background.blur = next;
              writeAppearanceCache('lion-background-blur', String(next));
            }
          }
        } catch (error) {
          if (!disposed) onError?.(error);
        }
        if (edit === blurEdit) draftBlur.value = undefined;
      }
    } finally {
      savingBlur = false;
    }
  }

  return { state, imageUrl, opacity, blur, busy, nativePicker: Boolean(api?.pickBackgroundImage), receive,
    selectSkin, pickImage, clearImage, previewOpacity, commitOpacity, previewBlur, commitBlur };
}
