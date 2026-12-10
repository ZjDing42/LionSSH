import { getSkin } from './themes/registry';
import type { SkinId } from './themes/registry';
import type { ThemeState } from './types';

export function readAppearanceCache(key: string): string | null {
  try { return localStorage.getItem(key); } catch { return null; }
}

export function writeAppearanceCache(key: string, value: string) {
  try { localStorage.setItem(key, value); } catch { /* Keep the current appearance without a cache. */ }
}

export function cachedTheme(): ThemeState {
  const saved = readAppearanceCache('lion-theme');
  const preference = saved === 'light' || saved === 'dark' ? saved : 'system';
  const resolved = preference === 'system'
    ? window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'
    : preference;
  return { preference, resolved };
}

export function applyAppearanceRoot(skin: SkinId, mode: ThemeState['resolved']) {
  const root = document.documentElement;
  root.dataset.skin = skin;
  root.dataset.theme = mode;
  root.style.colorScheme = mode;
  document.querySelector('meta[name="theme-color"]')?.setAttribute('content', getSkin(skin).metaThemeColor[mode]);
}

applyAppearanceRoot(getSkin(readAppearanceCache('lion-skin')).id, cachedTheme().resolved);
