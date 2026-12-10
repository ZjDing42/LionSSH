<script setup lang="ts">
import { computed, ref } from 'vue';
import Icon from './Icon.vue';
import { t } from '../i18n';
import type { LanguagePreference, LanguageState, ThemePreference, ThemeState } from '../types';

const props = defineProps<{
  theme: ThemeState;
  themeOptions: { value: ThemePreference; label: string; icon: string; title: string }[];
  themeBusy: boolean;
  language: LanguageState;
  languageBusy: boolean;
}>();

const emit = defineEmits<{
  close: [];
  changeTheme: [preference: ThemePreference];
  changeLanguage: [preference: LanguagePreference];
}>();

const categories = [
  { id: 'general', labelKey: '通用', icon: 'settings' },
] as const;

type CategoryId = (typeof categories)[number]['id'];
const activeCategory = ref<CategoryId>('general');
const activeCategoryItem = computed(
  () => categories.find(item => item.id === activeCategory.value) ?? categories[0],
);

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
        <div class="settings-nav-list" role="tablist" aria-orientation="vertical" :aria-label="t('设置')">
          <button
            v-for="item in categories"
            :key="item.id"
            type="button"
            role="tab"
            class="settings-nav-item"
            :class="{ active: activeCategory === item.id }"
            :data-testid="`settings-tab-${item.id}`"
            :aria-selected="activeCategory === item.id"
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
          v-if="activeCategory === 'general'"
          class="settings-content"
          role="tabpanel"
          :aria-label="t('通用')"
        >
          <div class="settings-row">
            <span class="settings-row-label">{{ t('界面主题') }}</span>
            <div class="theme-control settings-theme-control" data-testid="theme-select" role="group" :aria-label="t('界面主题')">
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
        </div>
      </div>
    </section>
  </div>
</template>
