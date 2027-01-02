<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import Icon from './Icon.vue';
import SkinPreview from './SkinPreview.vue';
import { t, message } from '../i18n';
import { skins, type SkinId } from '../themes/registry';
import { clampOpacity } from '../useAppearance';
import type { LanguagePreference, LanguageState, SshConfigPreview, ThemePreference, ThemeState } from '../types';

const props = defineProps<{
  api?: import('../types').LionApi;
  theme: ThemeState;
  themeOptions: { value: ThemePreference; label: string; icon: string; title: string }[];
  themeBusy: boolean;
  language: LanguageState;
  languageBusy: boolean;
  skin: SkinId;
  hasBackground: boolean;
  backgroundUrl?: string;
  backgroundOpacity: number;
  backgroundBlur: number;
  appearanceBusy: boolean;
  nativePicker: boolean;
}>();

const emit = defineEmits<{
  close: [];
  changeTheme: [preference: ThemePreference];
  changeLanguage: [preference: LanguagePreference];
  changeSkin: [skin: SkinId];
  pickBackground: [file?: File];
  clearBackground: [];
  previewOpacity: [opacity: number];
  commitOpacity: [opacity: number];
  previewBlur: [blur: number];
  commitBlur: [blur: number];
}>();

const config = ref<import('../types').SshConfigSettings>();
const configPath = ref('');
const configError = ref('');
const configBusy = ref(false);
const configConfirm = ref<SshConfigPreview & { path: string | null }>();
async function changeConfig(mode: 'load' | 'pick' | 'reset' | 'apply' | 'confirm') {
  if (!props.api?.getSshConfigSettings || configBusy.value) return;
  configBusy.value = true;
  configError.value = '';
  try {
    let preview = mode === 'confirm' ? configConfirm.value : undefined;
    if (mode === 'confirm' && !preview) return;
    const path = preview ? preview.path
      : mode === 'pick' ? await props.api.pickSshConfigFile() : mode === 'reset' ? null : configPath.value;
    if (mode === 'pick' && path === null) return;
    configConfirm.value = undefined;
    if (mode !== 'load' && mode !== 'confirm' && props.api.previewSshConfigPath) {
      preview = { path, ...await props.api.previewSshConfigPath(path) };
      if (preview.devices.length || preview.unlinked.length) {
        configPath.value = path || '';
        configConfirm.value = preview;
        return;
      }
    }
    config.value = mode === 'load' ? await props.api.getSshConfigSettings()
      : await props.api.setSshConfigPath(path, preview?.token);
    configPath.value = config.value.path || '';
  } catch (error) { configError.value = error instanceof Error ? error.message : String(error); }
  finally { configBusy.value = false; }
}
onMounted(() => changeConfig('load'));

const categories = [
  { id: 'general', labelKey: '通用', icon: 'settings' },
  { id: 'appearance', labelKey: '外观', icon: 'sun' },
] as const;

type CategoryId = (typeof categories)[number]['id'];
const activeCategory = ref<CategoryId>('general');
const activeCategoryItem = computed(
  () => categories.find(item => item.id === activeCategory.value) ?? categories[0],
);
const fileInput = ref<HTMLInputElement>();
const navigation = ref<HTMLElement>();
const narrowSettings = window.matchMedia('(max-width: 640px)');
const horizontalTabs = ref(narrowSettings.matches);
function syncOrientation(event: MediaQueryListEvent) { horizontalTabs.value = event.matches; }
onMounted(() => narrowSettings.addEventListener('change', syncOrientation));
onBeforeUnmount(() => narrowSettings.removeEventListener('change', syncOrientation));
const opacityInput = ref(String(props.backgroundOpacity));
const editingOpacity = ref(false);
let lastValidOpacity = props.backgroundOpacity;
const blurInput = ref(String(props.backgroundBlur));
const editingBlur = ref(false);
let lastValidBlur = props.backgroundBlur;

watch(() => props.backgroundOpacity, opacity => {
  if (!editingOpacity.value) opacityInput.value = String(opacity);
});
watch(() => props.backgroundBlur, blur => {
  if (!editingBlur.value) blurInput.value = String(blur);
});

async function navigateTabs(event: KeyboardEvent) {
  if (horizontalTabs.value ? ['ArrowUp', 'ArrowDown'].includes(event.key) : ['ArrowLeft', 'ArrowRight'].includes(event.key)) return;
  const index = categories.findIndex(item => item.id === activeCategory.value);
  let target: number;
  switch (event.key) {
    case 'ArrowRight': case 'ArrowDown': target = (index + 1) % categories.length; break;
    case 'ArrowLeft': case 'ArrowUp': target = (index + categories.length - 1) % categories.length; break;
    case 'Home': target = 0; break;
    case 'End': target = categories.length - 1; break;
    default: return;
  }
  event.preventDefault();
  activeCategory.value = categories[target].id;
  await nextTick();
  navigation.value?.querySelector<HTMLElement>('[aria-selected="true"]')?.focus();
}

function pickBackground() {
  if (props.nativePicker) emit('pickBackground');
  else fileInput.value?.click();
}

function onFileSelected(event: Event) {
  const input = event.target as HTMLInputElement;
  const file = input.files?.[0];
  if (file) emit('pickBackground', file);
  input.value = '';
}

function rangeOpacity(event: Event, commit: boolean) {
  const value = (event.target as HTMLInputElement).valueAsNumber;
  opacityInput.value = String(value);
  if (commit) emit('commitOpacity', value);
  else emit('previewOpacity', value);
}

function editOpacity(event: Event) {
  const input = event.target as HTMLInputElement;
  opacityInput.value = input.value;
  if (Number.isFinite(input.valueAsNumber)) {
    lastValidOpacity = clampOpacity(input.valueAsNumber);
    emit('previewOpacity', lastValidOpacity);
  }
}

function finishOpacity() {
  if (!editingOpacity.value) return;
  editingOpacity.value = false;
  opacityInput.value = String(lastValidOpacity);
  emit('commitOpacity', lastValidOpacity);
}

function rangeBlur(event: Event, commit: boolean) {
  const value = (event.target as HTMLInputElement).valueAsNumber;
  blurInput.value = String(value);
  if (commit) emit('commitBlur', value);
  else emit('previewBlur', value);
}

function editBlur(event: Event) {
  const input = event.target as HTMLInputElement;
  blurInput.value = input.value;
  if (Number.isFinite(input.valueAsNumber)) {
    lastValidBlur = clampOpacity(input.valueAsNumber);
    emit('previewBlur', lastValidBlur);
  }
}

function finishBlur() {
  if (!editingBlur.value) return;
  editingBlur.value = false;
  blurInput.value = String(lastValidBlur);
  emit('commitBlur', lastValidBlur);
}

onBeforeUnmount(() => {
  finishOpacity();
  finishBlur();
});

function onLanguageChange(event: Event) {
  const preference = (event.target as HTMLSelectElement).value;
  if (preference === 'system' || preference === 'zh' || preference === 'en') {
    emit('changeLanguage', preference);
  }
}
</script>

<template>
  <div class="modal-backdrop settings-backdrop" @click.self="emit('close')">
    <section
      class="modal settings-modal"
      data-testid="settings-dialog"
      role="dialog"
      aria-modal="true"
      aria-labelledby="settings-title"
    >
      <aside class="settings-nav">
        <h2 id="settings-title">{{ t('设置') }}</h2>
        <div
          ref="navigation" class="settings-nav-list" role="tablist" :aria-label="t('设置')"
          :aria-orientation="horizontalTabs ? 'horizontal' : 'vertical'" @keydown="navigateTabs"
        >
          <button
            v-for="item in categories"
            :key="item.id"
            type="button"
            role="tab"
            class="settings-nav-item"
            :class="{ active: activeCategory === item.id }"
            :data-testid="`settings-tab-${item.id}`"
            :id="`settings-tab-${item.id}`"
            :aria-selected="activeCategory === item.id"
            :aria-controls="`settings-panel-${item.id}`"
            :tabindex="activeCategory === item.id ? 0 : -1"
            @click="activeCategory = item.id"
          >
            <Icon :name="item.icon" :size="15" />
            <span>{{ t(item.labelKey) }}</span>
          </button>
        </div>
      </aside>

      <div class="settings-body">
        <header class="settings-body-header">
          <h3>{{ t(activeCategoryItem.labelKey) }}</h3>
          <button
            type="button"
            class="icon-button"
            data-testid="settings-close"
            :aria-label="t('关闭设置')"
            @click="emit('close')"
          >
            <Icon name="close" :size="18" />
          </button>
        </header>

        <div
          :hidden="activeCategory !== 'appearance'"
          id="settings-panel-appearance"
          class="settings-content"
          role="tabpanel"
          aria-labelledby="settings-tab-appearance"
        >
          <div class="settings-row">
            <span class="settings-row-label">{{ t('明暗模式') }}</span>
            <div class="theme-control settings-theme-control" data-testid="theme-select" role="group" :aria-label="t('明暗模式')">
              <button
                v-for="option in props.themeOptions"
                :key="option.value"
                type="button"
                :data-testid="`theme-${option.value}`"
                :class="{ active: props.theme.preference === option.value }"
                :aria-pressed="props.theme.preference === option.value"
                :aria-label="option.title"
                :disabled="props.themeBusy"
                @click="emit('changeTheme', option.value)"
              >
                <Icon :name="option.icon" :size="13" />
                <span>{{ option.label }}</span>
              </button>
            </div>
          </div>

          <section class="settings-section" aria-labelledby="settings-skin-title">
            <h4 id="settings-skin-title" class="settings-row-label">{{ t('外观主题') }}</h4>
            <div class="skin-grid">
              <button
                v-for="preset in skins"
                :key="preset.id"
                class="skin-card"
                type="button"
                :data-testid="`skin-${preset.id}`"
                :aria-pressed="props.skin === preset.id"
                :disabled="props.appearanceBusy"
                @click="emit('changeSkin', preset.id)"
              >
                <SkinPreview :skin="preset.id" :mode="props.theme.resolved" />
                <span class="skin-card-details">
                  <strong>{{ t(preset.nameKey) }}</strong>
                  <span class="skin-card-description">{{ t(preset.descKey) }}</span>
                  <span class="skin-card-badges">
                    <span v-if="preset.isDefault">{{ t('默认') }}</span>
                    <span v-if="props.skin === preset.id" class="skin-current"><Icon name="check" :size="12" />{{ t('当前使用') }}</span>
                  </span>
                </span>
              </button>
            </div>
          </section>

          <section class="settings-section" aria-labelledby="settings-background-title">
            <h4 id="settings-background-title" class="settings-row-label">{{ t('自定义背景图') }}</h4>
            <div class="background-controls">
              <div v-if="props.backgroundUrl" class="background-thumbnail">
                <img :src="props.backgroundUrl" :alt="t('背景图预览')" data-testid="background-thumbnail" />
              </div>
              <div class="background-actions">
                <button type="button" class="button secondary" data-testid="background-pick" :disabled="props.appearanceBusy" @click="pickBackground">
                  <Icon name="folder" :size="15" />{{ props.hasBackground ? t('更换图片') : t('上传图片') }}
                </button>
                <button v-if="props.hasBackground" type="button" class="button secondary" data-testid="background-clear" :disabled="props.appearanceBusy" @click="emit('clearBackground')">
                  {{ t('移除背景图') }}
                </button>
                <input v-if="!props.nativePicker" ref="fileInput" hidden type="file" accept="image/*" data-testid="background-file" @change="onFileSelected" />
              </div>
            </div>
            <div class="background-opacity">
              <label for="background-opacity-range">{{ t('不透明度') }}</label>
              <input
                id="background-opacity-range" type="range" min="0" max="100" step="1"
                data-testid="background-opacity-range"
                :value="props.backgroundOpacity" :disabled="!props.backgroundUrl"
                @input="rangeOpacity($event, false)" @change="rangeOpacity($event, true)"
              />
              <span class="background-opacity-value">
                <input
                  type="number" min="0" max="100" step="1"
                  data-testid="background-opacity-value"
                  :aria-label="t('不透明度（百分比）')"
                  :value="opacityInput" :disabled="!props.backgroundUrl"
                  @focus="editingOpacity = true; lastValidOpacity = props.backgroundOpacity"
                  @input="editOpacity" @blur="finishOpacity"
                  @keydown.enter.prevent="($event.target as HTMLInputElement).blur()"
                />
                <span aria-hidden="true">%</span>
              </span>
            </div>
            <div class="background-opacity">
              <label for="background-blur-range">{{ t('模糊程度') }}</label>
              <input
                id="background-blur-range" type="range" min="0" max="100" step="1"
                data-testid="background-blur-range"
                :value="props.backgroundBlur" :disabled="!props.backgroundUrl"
                @input="rangeBlur($event, false)" @change="rangeBlur($event, true)"
              />
              <span class="background-opacity-value">
                <input
                  type="number" min="0" max="100" step="1"
                  data-testid="background-blur-value"
                  :aria-label="t('模糊程度（百分比）')"
                  :value="blurInput" :disabled="!props.backgroundUrl"
                  @focus="editingBlur = true; lastValidBlur = props.backgroundBlur"
                  @input="editBlur" @blur="finishBlur"
                  @keydown.enter.prevent="($event.target as HTMLInputElement).blur()"
                />
                <span aria-hidden="true">%</span>
              </span>
            </div>
          </section>
        </div>

        <div :hidden="activeCategory !== 'general'" id="settings-panel-general" class="settings-content" role="tabpanel" aria-labelledby="settings-tab-general">
          <div class="settings-row">
            <label class="settings-row-label" for="settings-language-select">{{ t('界面语言') }}</label>
            <select
              id="settings-language-select"
              class="settings-select"
              data-testid="language-select"
              :value="props.language.preference"
              :aria-label="t('界面语言')"
              :disabled="props.languageBusy"
              @change="onLanguageChange"
            >
              <option value="system">{{ t('跟随系统') }}</option>
              <option value="zh">中文</option>
              <option value="en">English</option>
            </select>
          </div>
          <div v-if="props.api?.getSshConfigSettings" class="settings-row ssh-config-row">
            <label class="settings-row-label" for="settings-ssh-config-input">{{ t('SSH 配置文件') }}</label>
            <div class="ssh-config-control">
              <div class="ssh-config-input-row">
                <input
                  id="settings-ssh-config-input"
                  v-model="configPath"
                  @input="configConfirm = undefined"
                  class="settings-input"
                  maxlength="2048"
                  :placeholder="config?.defaultPath"
                  :disabled="configBusy"
                  @keydown.enter.prevent="changeConfig('apply')"
                />
                <button type="button" class="button primary small" :disabled="configBusy" @click="changeConfig('apply')">{{ t('应用路径') }}</button>
              </div>
              <div v-if="configConfirm" role="alert" data-testid="ssh-sync-confirm">
                <template v-if="configConfirm.devices.length">
                  <p>{{ t('应用此配置会断开以下设备的现有连接') }}</p>
                  <p style="overflow-wrap:anywhere;max-height:90px;overflow:auto">{{ configConfirm.devices.join(' · ') }}</p>
                </template>
                <template v-if="configConfirm.unlinked.length">
                  <p>{{ t('以下设备在新配置中没有对应别名，将保留当前连接参数并停止同步') }}</p>
                  <p style="overflow-wrap:anywhere;max-height:90px;overflow:auto">{{ configConfirm.unlinked.join(' · ') }}</p>
                </template>
                <div class="ssh-config-actions-row">
                  <button class="button secondary small" @click="configConfirm = undefined; configPath = config?.path || ''">{{ t('取消') }}</button>
                  <button class="button danger small" @click="changeConfig('confirm')">{{ configConfirm.devices.length ? t('断开并应用') : t('停止同步并应用') }}</button>
                </div>
              </div>
              <div class="ssh-config-actions-row">
                <button type="button" class="button secondary small" :disabled="configBusy" @click="changeConfig('pick')">{{ t('浏览') }}</button>
                <button type="button" class="text-button" :disabled="configBusy" @click="changeConfig('reset')">{{ t('恢复默认') }}</button>
                <small class="ssh-config-status" :class="{ error: Boolean(configError || config?.error) }" role="status" :title="config?.resolvedPath">{{ configError || config?.error ? message(configError || config?.error || '') : config?.exists ? t('检测到 {count} 个主机', { count: config.hostCount }) : t('未找到 SSH 配置文件') }}</small>
              </div>
            </div>
          </div>
        </div>
      </div>
    </section>
  </div>
</template>
