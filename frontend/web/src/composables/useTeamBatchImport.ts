import { computed, ref, type ComputedRef, type Ref } from 'vue';
import { ElMessage, ElMessageBox } from 'element-plus';
import { teamImportApi, type ParticipationType } from '../api/team-import';
import { getErrorMessage } from '../api/client';
import { copyText, randomId } from '../utils/browser';
import { translate as t } from '../i18n';
import {
  chunkDrafts,
  makeBatchKey,
  plannedBatchCount as countBatches,
  requestRows,
  type BatchResult,
  type CredentialResult,
  type TeamDraft,
} from '../components/team-import/model';
import { credentialCsv, downloadCredentialCsv } from '../components/team-import/credentials';

export interface TeamBatchImportOptions {
  contestId: Ref<number | null>;
  participationType: Ref<ParticipationType>;
  requirePasswordReset: Ref<boolean>;
  idempotencyKey: Ref<string>;
  drafts: Ref<TeamDraft[]>;
  errorMessage: Ref<string>;
  isSuperAdmin: ComputedRef<boolean>;
}

/**
 * The submit half of the team-import screen: split the drafts into independent
 * atomic batches, run them in order, then add the members the Rust batch
 * contract does not carry. A failed batch stops the run and marks the rest as
 * skipped, so the operator can fix the input and retry with the same keys.
 */
export function useTeamBatchImport(options: TeamBatchImportOptions) {
  const { contestId, participationType, requirePasswordReset, idempotencyKey, drafts } = options;
  const { errorMessage } = options;

  const batchResults = ref<BatchResult[]>([]);
  const credentials = ref<CredentialResult[]>([]);
  const importing = ref(false);
  const plannedBatchCount = computed(() => countBatches(drafts.value));
  const successfulBatchCount = computed(
    () => batchResults.value.filter((batch) => batch.status === 'SUCCESS').length,
  );

  async function confirmImport(): Promise<boolean> {
    try {
      await ElMessageBox.confirm(
        t('将 {teams} 支队伍拆为 {batches} 个独立原子批次。若后续批次失败，已成功批次不会回滚。', {
          teams: drafts.value.length,
          batches: plannedBatchCount.value,
        }),
        t('确认批量导入'),
        { type: 'warning' },
      );
      return true;
    } catch {
      return false;
    }
  }

  async function submitImport(): Promise<void> {
    if (!options.isSuperAdmin.value && contestId.value === null) {
      errorMessage.value = t('赛事管理员必须选择一个可管理比赛');
      return;
    }
    if (!(await confirmImport())) return;

    importing.value = true;
    errorMessage.value = '';
    credentials.value = [];
    try {
      const prefix = idempotencyKey.value.trim() || `team-import-${randomId()}`;
      const chunks = chunkDrafts(drafts.value);
      batchResults.value = chunks.map((chunk, index) => ({
        number: index + 1,
        range: `${index * 100 + 1}–${index * 100 + chunk.length}`,
        idempotencyKey: makeBatchKey(prefix, index + 1),
        status: 'PENDING',
        batchId: '',
        message: t('等待提交'),
      }));
      for (let index = 0; index < chunks.length; index++) {
        if (!(await submitBatch(chunks[index], index))) break;
      }
    } finally {
      // Whatever escapes the batch loop, the panel must not stay in "importing".
      importing.value = false;
    }
    if (!errorMessage.value)
      ElMessage.success(t('导入完成，共创建 {count} 个账号', { count: credentials.value.length }));
  }

  /** Runs one batch (and its member additions); false stops the loop. */
  async function submitBatch(chunk: TeamDraft[], index: number): Promise<boolean> {
    const resultRow = batchResults.value[index];
    let response;
    try {
      response = await teamImportApi.importTeams({
        teams: requestRows(chunk),
        contestId: contestId.value,
        participationType: contestId.value === null ? null : participationType.value,
        requirePasswordReset: requirePasswordReset.value,
        idempotencyKey: resultRow.idempotencyKey,
      });
    } catch (error) {
      resultRow.status = 'FAILED';
      resultRow.message = getErrorMessage(error);
      for (let later = index + 1; later < batchResults.value.length; later++) {
        batchResults.value[later].status = 'SKIPPED';
        batchResults.value[later].message = t('前序批次失败，未提交');
      }
      errorMessage.value = t('第 {batch} 批失败：{message}。输入已保留，可核对幂等键后重试。', {
        batch: index + 1,
        message: resultRow.message,
      });
      return false;
    }
    resultRow.status = 'SUCCESS';
    resultRow.batchId = response.batchId;
    resultRow.message = t('已创建 {count} 支队伍', { count: response.created.length });
    const memberErrors = await addMembers(response.created, index);
    if (memberErrors.length)
      resultRow.message += t('；成员添加失败 {count} 项：{errors}', {
        count: memberErrors.length,
        errors: memberErrors.join('；'),
      });
    return true;
  }

  /** Member rows are not part of the Rust batch contract; add them one by one. */
  async function addMembers(
    created: { index: number; teamId: number; userId: number | null; username: string | null }[],
    batchIndex: number,
  ): Promise<string[]> {
    const memberErrors: string[] = [];
    for (const team of created) {
      const inputIndex = batchIndex * 100 + team.index;
      const draft = drafts.value[inputIndex];
      if (!draft) {
        // The returned index can point past the batch we sent if a draft was
        // removed mid-import; skip the row instead of throwing on undefined.
        memberErrors.push(
          t('第 {index} 项与本地草稿不匹配，已跳过成员添加', { index: inputIndex + 1 }),
        );
        continue;
      }
      if (team.username)
        credentials.value.push({
          inputIndex,
          teamName: draft.name,
          username: team.username,
          initialPassword: draft.initialPassword,
          teamId: team.teamId,
          userId: team.userId,
        });
      for (const member of draft.members) {
        try {
          await teamImportApi.addMember(team.teamId, {
            name: member.name.trim(),
            email: member.email ? member.email.trim() || null : null,
            phone: member.phone ? member.phone.trim() || null : null,
            roleName: member.roleName ? member.roleName.trim() || null : null,
          });
        } catch (error) {
          memberErrors.push(`${draft.name}/${member.name}: ${getErrorMessage(error)}`);
        }
      }
    }
    return memberErrors;
  }

  function clearCredentials(): void {
    credentials.value = [];
  }

  async function copyCredentials(): Promise<void> {
    if (!(await copyText(credentialCsv(credentials.value)))) {
      // Keep the credentials on screen: clearing them on a failed copy would
      // destroy the only copy of the generated passwords.
      ElMessage.error(t('复制失败，请改用“下载 CSV”或手动选择文本复制'));
      return;
    }
    clearCredentials();
    ElMessage.success(t('账号已复制，页面中的密码已清除'));
  }

  function downloadCredentials(): void {
    downloadCredentialCsv(credentials.value);
    clearCredentials();
    ElMessage.success(t('CSV 已下载，页面中的密码已清除'));
  }

  return {
    batchResults,
    credentials,
    importing,
    plannedBatchCount,
    successfulBatchCount,
    submitImport,
    copyCredentials,
    downloadCredentials,
    clearCredentials,
  };
}
