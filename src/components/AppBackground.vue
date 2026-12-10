<script setup lang="ts">
defineProps<{ url?: string }>();
</script>

<template>
  <div v-if="url" class="app-background" aria-hidden="true">
    <img :src="url" alt="" />
  </div>
</template>
