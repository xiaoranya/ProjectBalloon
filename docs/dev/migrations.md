# 数据库迁移流程约束

`migrations/` 由 sqlx 管理，且受两层冻结机制保护。改任何一条已合并的迁移都会
同时触发这两层失败——这是刻意设计（P3-060 将该约束显式成文）。

## 规则

1. **已合并的迁移文件永不修改。** sqlx 在 `_sqlx_migrations` 表里记录每个已
   执行迁移的校验和；任何编辑（哪怕一个空格）都会让下一个连库的进程
   `migrations drifted` 拒绝启动。
2. **新的变更 = 新文件。** 命名 `NNNN_描述.sql`（四位序号顺延），内容自包含
   且幂等目标明确（PostgreSQL 不支持重放同一条迁移）。
3. **改完迁移必须重算 `migrations/FROZEN.txt`**：

   ```sh
   cd migrations && sha256sum *.sql | sed 's/  / /' > FROZEN.txt
   ```

   注意输出必须是**单空格**分隔（`migration_freeze` 测试按第一个空格切分），
   `sha256sum` 默认的双空格输出会解析成带前导空格的文件名并失败。

## 测试

- `apps/api/tests/migration_freeze.rs`：断言目录内容与 FROZEN.txt 一致。
- `#[sqlx::test]` 每个测试在空库上按序跑全部迁移——新迁移里的语法错误、
  约束名冲突、触发器缺陷都会在集成测试阶段暴露。

## 常见陷阱

- 行级 CHECK 无法表达跨行约束（如「队伍成员数 ≤ 20」）——这类约束用
  AFTER INSERT 触发器，并 `USING CONSTRAINT = '名字'` 以便 API 侧精确映射。
- 需要修改既有列类型时，写 `ALTER TABLE ... TYPE ...` 的新迁移，不要复用
  旧文件。
