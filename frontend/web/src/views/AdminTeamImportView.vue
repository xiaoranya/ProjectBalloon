<template>
  <el-container direction="vertical" class="admin-page">
    <el-header height="auto" class="page-head">
      <div class="admin-page-header compact">
        <h1>{{ t('队伍批量导入') }}</h1>
        <ElButton @click="fillExample">{{ t('填入示例') }}</ElButton>
      </div>
    </el-header>
    <el-main class="page-body">
      <ElAlert
        v-if="!session.isSuperAdmin.value"
        type="warning"
        show-icon
        :closable="false"
        class="page-alert"
        :title="
          t('赛事管理员只能导入到已授权比赛。下拉框已请求可管理比赛；后端权限校验始终是最终边界。')
        "
      />
      <ElAlert
        v-if="errorMessage"
        type="error"
        show-icon
        :closable="false"
        class="page-alert"
        :title="errorMessage"
      />

      <ElCard shadow="never">
        <template #header
          ><strong>{{ t('批次设置') }}</strong></template
        >
        <ElRow :gutter="16" align="bottom" class="team-import-options-grid">
          <ElCol :xs="24" :md="11">
            <ElFormItem :label="t('比赛')">
              <ElSelect
                v-model="contestId"
                :clearable="session.isSuperAdmin.value"
                filterable
                :placeholder="t('超级管理员可不分配比赛')"
              >
                <ElOption
                  v-for="contest in contests"
                  :key="contest.id"
                  :label="`${contest.name} (#${contest.id})`"
                  :value="contest.id"
                />
              </ElSelect>
            </ElFormItem>
          </ElCol>
          <ElCol :xs="24" :md="5">
            <ElFormItem :label="t('参赛类型')">
              <ElSelect v-model="participationType" :disabled="contestId === null">
                <ElOption :label="t('正式队')" value="OFFICIAL" />
                <ElOption :label="t('打星队')" value="STAR" />
                <ElOption :label="t('练习队')" value="PRACTICE" />
              </ElSelect>
            </ElFormItem>
          </ElCol>
          <ElCol :xs="24" :md="8">
            <ElFormItem :label="t('幂等键前缀')">
              <ElInput
                v-model="idempotencyKey"
                maxlength="96"
                show-word-limit
                :placeholder="t('留空时生成 UUID')"
              />
            </ElFormItem>
          </ElCol>
          <ElCol :xs="24" :md="11">
            <ElFormItem :label="t('账号策略')">
              <ElCheckbox v-model="requirePasswordReset">{{
                t('账号须在首次登录时修改密码')
              }}</ElCheckbox>
            </ElFormItem>
          </ElCol>
        </ElRow>
        <p class="form-hint">
          {{
            t(
              '超过 100 行会拆成独立原子批次；批间不具备原子性。每批使用“前缀-part-N-UUID”唯一键。成员不属于 Rust 批次契约，将在队伍创建成功后逐个添加，成员失败不会伪装成队伍行失败。取消勾选“账号须在首次登录时修改密码”仅应在初始密码由线下渠道交付时使用。',
            )
          }}
        </p>
      </ElCard>

      <ElCard shadow="never">
        <template #header>
          <div class="card-header">
            <strong>{{ t('粘贴 / 编辑 JSON') }}</strong
            ><small>{{
              t('{teams} 支队伍，预计 {batches} 个后台批次', {
                teams: drafts.length,
                batches: batch.plannedBatchCount.value,
              })
            }}</small>
          </div>
        </template>
        <CodeEditor
          v-model="source"
          language="json"
          height="360px"
          :readonly="batch.importing.value"
          :placeholder="t('粘贴 JSON 数组')"
        />
        <ElRow justify="end" class="team-import-source-actions-row">
          <ElSpace wrap>
            <ElButton :disabled="batch.importing.value || !source.trim()" @click="parseSource">{{
              t('解析并编辑')
            }}</ElButton>
            <ElButton :disabled="batch.importing.value || !drafts.length" @click="syncSource">{{
              t('同步编辑到 JSON')
            }}</ElButton>
            <ElButton
              type="primary"
              :loading="batch.importing.value"
              :disabled="invalidCount > 0 || drafts.length === 0"
              @click="batch.submitImport"
              >{{ t('开始导入') }}</ElButton
            >
          </ElSpace>
        </ElRow>
      </ElCard>

      <TeamDraftEditor
        :drafts="drafts"
        :invalid-count="invalidCount"
        :importing="batch.importing.value"
        @add-team="addTeam"
        @remove-team="removeTeam"
        @add-member="addMember"
        @remove-member="removeMember"
      />

      <TeamBatchResultPanel
        :batch-results="batch.batchResults.value"
        :credentials="batch.credentials.value"
        :successful-count="batch.successfulBatchCount.value"
        @copy-credentials="batch.copyCredentials"
        @download-credentials="batch.downloadCredentials"
        @clear-credentials="batch.clearCredentials"
      />
    </el-main>
  </el-container>
</template>

<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import { adminApi } from '../api/admin';
import { getErrorMessage } from '../api/client';
import type { ContestResponse } from '../api/types';
import type { ParticipationType } from '../api/team-import';
import CodeEditor from '../components/CodeEditor.vue';
import TeamBatchResultPanel from '../components/team-import/TeamBatchResultPanel.vue';
import TeamDraftEditor from '../components/team-import/TeamDraftEditor.vue';
import {
  blankMember,
  blankTeam,
  exampleDraftsJson,
  parseDrafts,
  serializeDrafts,
  teamErrors,
  type TeamDraft,
} from '../components/team-import/model';
import { useTeamBatchImport } from '../composables/useTeamBatchImport';
import { useSession } from '../auth/session';
import { useI18n } from '../i18n';

const session = useSession();
const { t } = useI18n();

const contests = ref<ContestResponse[]>([]);
const contestId = ref<number | null>(null);
const participationType = ref<ParticipationType>('OFFICIAL');
const requirePasswordReset = ref(true);
const idempotencyKey = ref('');
const source = ref('');
const drafts = ref<TeamDraft[]>([]);
const errorMessage = ref('');

const batch = useTeamBatchImport({
  contestId,
  participationType,
  requirePasswordReset,
  idempotencyKey,
  drafts,
  errorMessage,
  isSuperAdmin: session.isSuperAdmin,
});

const invalidCount = computed(() =>
  drafts.value.reduce(
    (count, team) =>
      count + teamErrors(team).length + team.members.filter((member) => !member.name.trim()).length,
    0,
  ),
);

onMounted(async () => {
  try {
    contests.value = await adminApi.listAllManageableContests();
    if (!session.isSuperAdmin.value) contestId.value = contests.value[0]?.id ?? null;
  } catch (error) {
    errorMessage.value = getErrorMessage(error);
  }
});

function parseSource() {
  errorMessage.value = '';
  try {
    drafts.value = parseDrafts(source.value);
    batch.batchResults.value = [];
    batch.credentials.value = [];
  } catch (error) {
    errorMessage.value = getErrorMessage(error);
  }
}

function syncSource() {
  source.value = serializeDrafts(drafts.value);
}

function fillExample() {
  source.value = exampleDraftsJson();
  parseSource();
}

function addTeam() {
  drafts.value.push(blankTeam());
  syncSource();
}
function removeTeam(index: number) {
  drafts.value.splice(index, 1);
  syncSource();
}
function addMember(team: TeamDraft) {
  team.members.push(blankMember());
}
function removeMember({ team, memberIndex }: { team: TeamDraft; memberIndex: number }) {
  team.members.splice(memberIndex, 1);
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
.team-import-options-grid {
  margin-bottom: 14px;
}
.team-import-options-grid :deep(.el-form-item) {
  margin-bottom: 0;
}
.team-import-options-grid :deep(.el-select) {
  width: 100%;
}
.team-import-source-actions-row {
  margin-top: 14px;
}
.form-hint {
  margin: 14px 0 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.6;
}
</style>
