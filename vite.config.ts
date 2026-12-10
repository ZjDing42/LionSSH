import { defineConfig } from 'vite';
import vue from '@vitejs/plugin-vue';
import { getSkin, skins } from './src/themes/registry';

const startupColors = Object.fromEntries(skins.map(skin => [skin.id, skin.metaThemeColor]));
const defaultSkin = getSkin(undefined).id;

const startupFile = 'appearance-bootstrap.js';
const startupScript = `(() => {
  const colors = ${JSON.stringify(startupColors)};
  let skin = ${JSON.stringify(defaultSkin)};
  let mode = matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  try {
    const cached = localStorage.getItem('lion-skin');
    if (Object.hasOwn(colors, cached)) skin = cached;
    const preference = localStorage.getItem('lion-theme');
    if (preference === 'light' || preference === 'dark') mode = preference;
  } catch {}
  const root = document.documentElement;
  root.dataset.skin = skin;
  root.dataset.theme = mode;
  root.style.colorScheme = mode;
  root.style.setProperty('--startup-color', colors[skin][mode]);
  document.querySelector('meta[name="theme-color"]').content = colors[skin][mode];
})();`;

export default defineConfig({
  plugins: [vue(), {
    name: 'lion-appearance-startup',
    configureServer(server) {
      server.middlewares.use(`/${startupFile}`, (_request, response) => {
        response.setHeader('Content-Type', 'text/javascript');
        response.end(startupScript);
      });
    },
    generateBundle() {
      this.emitFile({ type: 'asset', fileName: startupFile, source: startupScript });
    },
    transformIndexHtml: {
      order: 'post',
      handler: html => html.replace('<!-- appearance-bootstrap-script -->', `<script src="./${startupFile}"></script>`),
    },
  }],
  base: './',
  resolve: { preserveSymlinks: true },
  server: {
    host: '127.0.0.1',
    watch: { ignored: ['**/test-output/**', '**/release/**', '**/src-tauri/**', '**/data/**'] },
  },
  build: { outDir: 'dist', emptyOutDir: true },
});
