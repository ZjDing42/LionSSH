import type { ITheme } from '@xterm/xterm';
import type { ThemeState } from '../types';
import manifest from './skins.json';

const ansi = {
  cursor: '#b4d0ff', black: '#1b2330', red: '#ed8796', green: '#8cd4ae',
  yellow: '#e9c58d', blue: '#85acf4', magenta: '#c7a0ed', cyan: '#8bd7df', white: '#d5dce8',
  brightBlack: '#7b879b', brightRed: '#f7a7b2', brightGreen: '#b0e7c9', brightYellow: '#f4dca9',
  brightBlue: '#b4ccff', brightMagenta: '#dbbdf5', brightCyan: '#b3e9ee', brightWhite: '#fff',
};

const frostTerminal = {
  ...ansi, background: '#080c12', foreground: '#e5eaf2', cursorAccent: '#080c12',
  selectionBackground: '#3e608c99',
};
const slateTerminal = {
  ...ansi, background: '#22252d', foreground: '#cfd6e0', cursorAccent: '#22252d',
  selectionBackground: '#2f476399',
};

const presets = {
  classic: {
    nameKey: '晴光霜璃', descKey: '柔蓝与暖杏渐变、磨砂玻璃与钴蓝点缀。',
    metaThemeColor: { light: '#f4f6fa', dark: '#141a24' },
    xterm: { light: frostTerminal, dark: frostTerminal },
  },
  slate: {
    nameKey: '静谧石板', descKey: '低反光的哑光灰、沉稳石板蓝与暖琥珀。',
    metaThemeColor: { light: '#e8edf3', dark: '#22252d' },
    xterm: { light: slateTerminal, dark: slateTerminal },
  },
} as const;

export type SkinId = keyof typeof presets;

function skinId(id: string): SkinId {
  if (!Object.hasOwn(presets, id)) throw Error(`Missing skin preset: ${id}`);
  return id as SkinId;
}

const defaultSkinId = skinId(manifest.defaultSkin);
export const skins = manifest.skins.map(skinId).map(id => ({
  ...presets[id], id, isDefault: id === defaultSkinId,
}));
if (!skins.some(skin => skin.isDefault)) throw Error('Default skin is missing from the manifest');
const defaultSkin = { ...presets[defaultSkinId], id: defaultSkinId, isDefault: true };

export function getSkin(id: unknown) {
  return skins.find(skin => skin.id === id) ?? defaultSkin;
}

export function terminalTheme(id: SkinId, mode: ThemeState['resolved'], hasBackground: boolean): ITheme {
  const theme = getSkin(id).xterm[mode];
  // xterm accepts eight-digit RGBA hex colors. AD (~68% opacity) lets the frosted wallpaper glow softly through while keeping ANSI text crisp.
  return hasBackground ? { ...theme, background: `${theme.background}ad` } : theme;
}
