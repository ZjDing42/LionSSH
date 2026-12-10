<script setup lang="ts">
import type { SkinId } from '../themes/registry';
import type { ThemeState } from '../types';
import Icon from './Icon.vue';

defineProps<{ skin: SkinId; mode: ThemeState['resolved'] }>();
</script>

<template>
  <span class="skin-preview" :data-skin="skin" :data-theme="mode" aria-hidden="true">
    <span class="skin-preview-sidebar">
      <span class="skin-preview-brand"><Icon name="shield" :size="14" /><i /></span>
      <span class="skin-preview-server selected"><Icon name="server" :size="11" /><i /></span>
      <span class="skin-preview-server"><Icon name="server" :size="11" /><i /></span>
    </span>
    <span class="skin-preview-workspace">
      <span class="skin-preview-toolbar"><i /><span /></span>
      <span class="skin-preview-panel skin-preview-gpu">
        <span class="skin-preview-gpu-heading"><Icon name="chip" :size="11" /><i /></span>
        <span class="gpu-meter utilization-meter"><span style="width: 67%" /></span>
        <span class="gpu-meter memory-meter"><span style="width: 49%" /></span>
      </span>
      <span class="skin-preview-panel skin-preview-table"><i /><i /></span>
    </span>
  </span>
</template>
