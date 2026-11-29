<template>
  <el-container direction="vertical" class="bank-page">
    <el-header height="auto" class="page-head"
      ><div>
        <h1>{{ t('公开题库') }}</h1>
      </div>
      <RouterLink to="/training">{{ t('训练计划') }}</RouterLink></el-header
    >
    <el-main class="page-body">
      <div class="filters">
        <ElSpace wrap :size="10"
          ><ElInput
            v-model="tag"
            clearable
            :placeholder="t('标签')"
            @change="applyFilters"
          /><ElSelect v-model="difficulty" clearable :placeholder="t('难度')" @change="applyFilters"
            ><ElOption
              v-for="value in 11"
              :key="value - 1"
              :label="value - 1"
              :value="value - 1" /></ElSelect
          ><ElButton :loading="loading" @click="load">{{ t('刷新') }}</ElButton></ElSpace
        >
      </div>
      <ElTable v-loading="loading" :data="page.content" row-key="id" @row-click="open">
        <ElTableColumn prop="slug" :label="t('编号')" width="150" /><ElTableColumn
          prop="title"
          :label="t('题目')"
          min-width="260"
        />
        <ElTableColumn :label="t('难度')" width="90"
          ><template #default="{ row }">{{
            row.difficulty ?? t('未标注')
          }}</template></ElTableColumn
        >
        <ElTableColumn :label="t('标签')"
          ><template #default="{ row }"
            ><ElTag v-for="item in row.tags" :key="item" size="small">{{ item }}</ElTag></template
          ></ElTableColumn
        >
      </ElTable>
      <ElRow v-if="page.totalPages > 1" justify="end" class="pagination-row">
        <ElPagination
          v-model:current-page="currentPage"
          :page-size="page.size"
          :total="page.totalElements"
          layout="prev, pager, next, total"
          @current-change="load"
        />
      </ElRow>
      <!-- eslint-disable vue/no-v-html -- statement HTML is rendered and
        ammonia-sanitized by the API (render_safe); no client-side trust here. -->
      <ElDrawer v-model="drawer" :title="selected?.title" size="min(760px, 92vw)"
        ><div
          v-if="selected"
          class="statement"
          v-html="selected.statement || `<p>${t('暂无题面')}</p>`"
      /></ElDrawer>
      <!-- eslint-enable vue/no-v-html -->
    </el-main>
  </el-container>
</template>
<script setup lang="ts">
import { onMounted, ref } from 'vue';
import { ElMessage } from 'element-plus';
import { trainingApi, type BankProblem } from '../api/training';
import { getErrorMessage } from '../api/client';
import { useI18n } from '../i18n';
const { t } = useI18n();
const page = ref({
  content: [] as BankProblem[],
  page: 0,
  size: 50,
  totalElements: 0,
  totalPages: 0,
});
const currentPage = ref(1);
const tag = ref('');
const difficulty = ref<number>();
const loading = ref(false);
const drawer = ref(false);
const selected = ref<BankProblem>();
async function load() {
  loading.value = true;
  try {
    page.value = await trainingApi.problemBank(
      currentPage.value - 1,
      page.value.size,
      tag.value || undefined,
      difficulty.value,
    );
  } catch (e) {
    ElMessage.error(getErrorMessage(e));
  } finally {
    loading.value = false;
  }
}
function applyFilters() {
  currentPage.value = 1;
  void load();
}
async function open(row: BankProblem) {
  try {
    selected.value = await trainingApi.problem(row.slug);
    drawer.value = true;
  } catch (e) {
    ElMessage.error(getErrorMessage(e));
  }
}
onMounted(load);
</script>
<style scoped>
.bank-page {
  max-width: 1120px;
  margin: 0 auto;
}
.page-head {
  display: flex;
  align-items: end;
  justify-content: space-between;
  margin-bottom: 22px;
  border-bottom: 1px solid var(--border);
  padding: 28px 20px 18px;
}
.page-body {
  padding: 0 20px 28px;
}
.page-head h1 {
  margin: 0;
  font-size: 28px;
}
.filters {
  margin-bottom: 14px;
}
.filters .el-input {
  width: min(320px, 100%);
}
.filters .el-select {
  width: 150px;
}
.el-tag + .el-tag {
  margin-left: 6px;
}
.statement:deep(img) {
  max-width: 100%;
}
.pagination-row {
  margin-top: 24px;
}
@media (max-width: 640px) {
  .page-head {
    align-items: start;
  }
}
</style>
