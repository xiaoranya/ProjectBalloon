<template>
  <ElCard v-if="batchResults.length" shadow="never">
    <template #header>
      <div class="card-header">
        <div>
          <strong>{{ t('后台批次结果') }}</strong
          ><small>{{
            t('成功 {success} / {total}', { success: successfulCount, total: batchResults.length })
          }}</small>
        </div>
        <div>
          <ElButton v-if="credentials.length" @click="emit('copy-credentials')">{{
            t('一次性复制账号')
          }}</ElButton>
          <ElButton v-if="credentials.length" @click="emit('download-credentials')">{{
            t('一次性下载 CSV')
          }}</ElButton>
          <ElButton
            v-if="credentials.length"
            type="danger"
            plain
            @click="emit('clear-credentials')"
            >{{ t('清除密码') }}</ElButton
          >
        </div>
      </div>
    </template>
    <ElTable :data="batchResults" row-key="number">
      <ElTableColumn prop="number" :label="t('批次')" width="70" />
      <ElTableColumn prop="range" :label="t('输入范围')" width="120" />
      <ElTableColumn prop="idempotencyKey" :label="t('幂等键')" min-width="300" />
      <ElTableColumn prop="batchId" :label="t('后台 batchId')" min-width="220" />
      <ElTableColumn :label="t('状态')" width="130"
        ><template #default="{ row }"
          ><ElTag
            :type="
              row.status === 'SUCCESS' ? 'success' : row.status === 'FAILED' ? 'danger' : 'info'
            "
            >{{ resultStatusLabel(row.status) }}</ElTag
          ></template
        ></ElTableColumn
      >
      <ElTableColumn prop="message" :label="t('结果')" min-width="260" />
    </ElTable>
    <ElAlert
      v-if="credentials.length"
      type="warning"
      show-icon
      :closable="false"
      :title="
        t(
          '密码只保存在当前页面内存中；复制、下载或清除后即从结果中移除，不写入 localStorage/sessionStorage。',
        )
      "
    />
    <ElTable v-if="credentials.length" :data="credentials" row-key="inputIndex">
      <ElTableColumn prop="inputIndex" :label="t('原始行')" width="90"
        ><template #default="{ row }">{{ row.inputIndex + 1 }}</template></ElTableColumn
      >
      <ElTableColumn prop="teamName" :label="t('队伍')" />
      <ElTableColumn prop="username" :label="t('账号')" />
      <ElTableColumn prop="initialPassword" :label="t('初始密码')" />
    </ElTable>
  </ElCard>
</template>

<script setup lang="ts">
import { translate as t } from '../../i18n';
import type { BatchResult, CredentialResult } from './model';

/**
 * Batch progress plus the one-time credential panel. It only renders and emits
 * intents — clipboard, download and clearing all live in the view (P3-087).
 */
defineProps<{
  batchResults: BatchResult[];
  credentials: CredentialResult[];
  successfulCount: number;
}>();

const emit = defineEmits<{
  'copy-credentials': [];
  'download-credentials': [];
  'clear-credentials': [];
}>();

const labels: Record<BatchResult['status'], string> = {
  PENDING: '等待',
  SUCCESS: '成功',
  FAILED: '失败',
  SKIPPED: '未提交',
};

function resultStatusLabel(status: BatchResult['status']): string {
  return t(labels[status]);
}
</script>

<style scoped>
.card-header > div {
  min-width: 0;
}
.card-header small {
  display: block;
  margin: 4px 0 0;
  color: var(--muted);
}
</style>
