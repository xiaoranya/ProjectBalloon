<template>
  <ElCard v-if="drafts.length" shadow="never">
    <template #header>
      <div class="card-header">
        <strong>{{ t('队伍与成员') }}</strong
        ><small>{{
          invalidCount ? t('{count} 项待修正', { count: invalidCount }) : t('字段校验通过')
        }}</small>
      </div>
    </template>
    <div v-for="(team, index) in drafts" :key="team.clientId" class="team-import-editor">
      <div class="team-import-editor-heading">
        <strong>{{
          t('第 {index} 支：{name}', { index: index + 1, name: team.name || t('未命名') })
        }}</strong>
        <ElButton text type="danger" :disabled="importing" @click="emit('remove-team', index)">{{
          t('删除')
        }}</ElButton>
      </div>
      <div class="team-import-grid">
        <ElInput v-model="team.name" :placeholder="t('队名 *')" />
        <ElInput v-model="team.school" :placeholder="t('学校')" />
        <ElInput v-model="team.seatNo" :placeholder="t('座位号')" />
        <ElInput v-model="team.groupName" :placeholder="t('分组')" />
        <ElInput v-model="team.username" :placeholder="t('登录名 *')" />
        <ElInput v-model="team.initialPassword" :placeholder="t('初始密码 *')" show-password />
        <ElCheckbox v-model="team.star">{{ t('该队强制按打星队导入') }}</ElCheckbox>
      </div>
      <div v-if="teamErrors(team).length" class="field-error">
        {{ teamErrors(team).join('；') }}
      </div>
      <div class="team-import-members">
        <div
          v-for="(member, memberIndex) in team.members"
          :key="member.clientId"
          class="team-import-member-row"
        >
          <ElInput v-model="member.name" :placeholder="t('成员姓名 *')" />
          <ElInput v-model="member.email" :placeholder="t('邮箱')" />
          <ElInput v-model="member.phone" :placeholder="t('电话')" />
          <ElInput v-model="member.roleName" :placeholder="t('角色（如教练/队员）')" />
          <ElButton text type="danger" @click="emit('remove-member', { team, memberIndex })">{{
            t('移除')
          }}</ElButton>
        </div>
        <ElButton text @click="emit('add-member', team)">{{ t('添加成员') }}</ElButton>
      </div>
    </div>
    <ElButton @click="emit('add-team')">{{ t('添加队伍') }}</ElButton>
  </ElCard>
</template>

<script setup lang="ts">
import { translate as t } from '../../i18n';
import { teamErrors, type TeamDraft } from './model';

/**
 * The editable draft rows. Adding and removing rows is emitted upward: the view
 * owns the draft list because the JSON textarea mirrors it (P3-087).
 */
defineProps<{
  drafts: TeamDraft[];
  invalidCount: number;
  importing: boolean;
}>();

const emit = defineEmits<{
  'add-team': [];
  'remove-team': [index: number];
  'add-member': [team: TeamDraft];
  'remove-member': [payload: { team: TeamDraft; memberIndex: number }];
}>();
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
.team-import-editor {
  margin-bottom: 18px;
  padding: 14px;
  border: 1px solid var(--border);
  background: #f8fafc;
}
.team-import-editor-heading {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 10px;
}
.team-import-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
  gap: 10px;
  align-items: end;
}
.team-import-grid .el-input {
  width: 100%;
}
.field-error {
  margin-top: 8px;
  color: var(--danger);
  font-size: 12px;
}
.team-import-members {
  display: flex;
  margin-top: 10px;
  flex-direction: column;
  align-items: flex-start;
  gap: 8px;
}
.team-import-member-row {
  display: flex;
  width: 100%;
  flex-wrap: wrap;
  gap: 8px;
}
.team-import-member-row .el-input {
  width: auto;
  flex: 1 1 150px;
}
</style>
