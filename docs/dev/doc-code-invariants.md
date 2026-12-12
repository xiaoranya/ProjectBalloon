---
title: 文档-代码一致性门禁
description: ADR 与设计文档里写明的行为不变量，以及固化它的测试。改动这些行为时先看对应断言。
---

# 文档-代码一致性门禁

审计 S3 指出：几处 ADR / 设计文档写得很清楚的行为，代码没做，测试也没测，于是偏差长期存在。
本表把这类「文档声称的行为」逐条绑到一个可执行的测试上——测试就是门禁，文档只是索引。

改动对应行为时：先读这里 → 找到测试 → 一起改。删掉断言等于删掉门禁，需要在 PR 里说明理由。

## S3 四条不变量

| 文档声明 | 来源 | 实现 | 门禁测试 |
| --- | --- | --- | --- |
| 比赛结束后榜单仍冻结，只有显式 reveal 解冻 | `docs/architecture/scoreboard-resolver.md` | `scoreboard/service.rs`（冻结只看 `freeze_at`） | `scoreboard/tests.rs::public_board_stays_frozen_after_the_contest_ends` |
| 首杀只属于 official 非打星队 | 同上（"First Blood … official non-star teams only"） | `scoreboard/helpers.rs::assemble`、`resolver/plan.rs`、`balloons/service.rs`（三处同一 `participation_type = 'OFFICIAL'` 过滤） | `scoreboard/tests.rs::first_blood_skips_a_star_team_that_solved_first`<br>`balloons/tests.rs::star_balloon_never_takes_first_blood` |
| cgroup v2 不可用且 `JUDGE_CGROUP_REQUIRED=false` 时降级为 rlimit + GNU time | `docs/architecture/ADR-003-bubblewrap-sandbox.md` | `sandbox/bwrap.rs::rlimit_args`（nproc / as / cpu / fsize） | `sandbox/bwrap.rs::rlimit_flags_cover_processes_address_space_cpu_and_file_size` |
| preflight 必须覆盖 RabbitMQ | `docs/architecture/ADR-001-production-judge-sandbox.md` | `rabbit.rs::probe_broker`（`main.rs` 启动时调用） | `rabbit.rs::preflight_fails_when_the_broker_is_unreachable` |

## 顺带补上的契约不变量

| 文档声明 | 来源 | 实现 | 门禁测试 |
| --- | --- | --- | --- |
| 心跳 `capacity`/`active_tasks` 是 u16，不得被 i16 截断 | 判题契约 `WorkerHeartbeat` + 迁移 `0007` | `judge_dispatch/heartbeat_processor.rs`（写 integer 列） | `heartbeat_processor.rs::a_heartbeat_above_smallint_range_is_stored` |
| 运维的 `systemctl stop`（SIGTERM）或 Ctrl-C（SIGINT）单独就能关停 API，不需要另一个信号 | `docs/ops/ops.md`（`systemctl stop`）+ 审计 P0-05（「SIGTERM 后进程永久挂起」） | `main.rs::shutdown_signal`（两个处理器先装好再 `select!`） | `tests/process_shutdown.rs::api_shuts_down_on_a_single_sigint_or_sigterm` |

## 维护约定

- 新增 ADR 或设计文档里带「必须 / 不得 / only」的句子时，同批补一条测试并登记到本表。
- 测试名写成断言句（`..._stays_frozen_...`、`..._never_takes_...`），便于失败时直接读出被破坏的约定。
- 标注 `#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]` 的测试在小门禁里不会跑；
  跑 DB 门禁用 `cargo test -- --include-ignored`（本机环境见 `docs/dev/local-development.md`）。
