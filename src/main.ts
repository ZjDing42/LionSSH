import './appearance-bootstrap';
import { createApp } from 'vue';
import App from './App.vue';
import DetachedApp from './DetachedApp.vue';
import './style.css';
import type { DetachedKind } from './types';

import.meta.glob('./themes/*.css', { eager: true });

// Keep the webview's browser menu out of the app without intercepting terminal input.
document.addEventListener('contextmenu', (event) => event.preventDefault(), { capture: true });

const params = new URLSearchParams(window.location.search);
const detachedKind = params.get('detached');
const detachedProfileId = params.get('profileId') || '';

if ((detachedKind === 'terminal' || detachedKind === 'files' || detachedKind === 'tasks') && detachedProfileId) {
  createApp(DetachedApp, { kind: detachedKind as DetachedKind, profileId: detachedProfileId }).mount('#app');
} else {
  createApp(App).mount('#app');
}
document.getElementById('startup-shell')?.remove();
