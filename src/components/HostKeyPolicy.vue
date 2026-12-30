<script setup lang="ts">
import type { JumpHost } from '../types';
import { t } from '../i18n';
defineProps<{ endpoint: JumpHost }>();
</script>
<template>
  <details class="host-policy" :open="Boolean(endpoint.userKnownHostsFile || (endpoint.strictHostKeyChecking && endpoint.strictHostKeyChecking !== 'ask'))">
    <summary>{{ t('主机指纹策略') }} · {{ endpoint.strictHostKeyChecking || 'ask' }}</summary>
    <label class="field">StrictHostKeyChecking
      <select :value="endpoint.strictHostKeyChecking || 'ask'" @change="endpoint.strictHostKeyChecking = ($event.target as HTMLSelectElement).value as JumpHost['strictHostKeyChecking']">
        <option v-for="value in ['ask','accept-new','yes','no']" :key="value">{{ value }}</option>
      </select>
    </label>
    <label class="field">UserKnownHostsFile<input v-model="endpoint.userKnownHostsFile" placeholder="~/.ssh/known_hosts" maxlength="2048" /></label>
    <small v-if="endpoint.strictHostKeyChecking === 'no'">{{ t('将跳过服务器指纹验证。') }}</small>
  </details>
</template>
