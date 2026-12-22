# 联齐消防工作台 · 项目记忆（本机项目级）

> 2026-12-18 从 Claude Code 的项目记忆迁移而来；后来在本项目内持续更新（最近一次：2026-12-18 词库语义补正 + dist 重导）。
> DSH 每次在本项目工作会自动加载本文件；完整细节按索引到 `.dsh/memory/` 读，和 Claude 原来的「索引 + 明细」一致。
> 开发红线仍以 `AGENTS.md` 为准；本文件与代码/实测冲突时以实测为准。

## 当前状态速览（2026-12-18 第五批后）

- **项目**：`D:\Backup\Documents\agent-workspace\itm-workben-dev`，ITM 版本 1.0.3；workspace 六 crate（app → store/sync/docs → core），旧 1.x 代码只读归档、不在本仓库演化。
- **数据格式**：SQLite schema **v19**（v16 `tenant_order`、v17 `manual_ledger_tombstone`、v18 `photo_tombstone`、v19 `library_edit.is_empty` 词库清空墓碑）；同步协议 **v7**（v7 新增 `EntityKind::Library` 词库同步）。
- **测试**：`cargo test --offline --workspace` → **410 通过 / 0 失败 / 5 ignored**。
- **发版状态**：v1.0.3 已按用户新规则提交并发布；**以后稍大改动完成后自动 commit/tag/push/发版，版本号末位 +1**（用户 2026-12-22 明确授权，见全局记忆 `itm-auto-release-after-changes.md`）。
- **构建命令**：先把 MinGW 放 PATH 最前：`export PATH="/d/tools/mingw/mingw64/bin:$HOME/.rustup/toolchains/stable-x86_64-pc-windows-gnu/lib/rustlib/x86_64-pc-windows-gnu/bin:$PATH"`，再 `cargo test --offline --workspace`。
- **界面验证一律后台离屏**：`--offscreen` 启动 + 离屏截图；截图工具/临时数据已随 2026-12-18 的 test-tmp 清理一起删掉，下次要重新准备。绝不把窗口弹到用户屏幕。
- **`target/test-tmp` 已清空**（2026-12-18，用户确认；清前 269 个目录 + 113 个顶层文件共约 2.1 GB）；清理清单留在 `target/test-tmp-cleanup-list.txt`。
- **`dist` 已重导并升级**（2026-12-18，用户同意）：`dist/data/import` 由当前导入器重导 = 770 实体 / 台账对上 85 / 隔离 0 / 隐患 48 / 照片 753；两次导入 11 个产物逐字节一致；`dist` 的 exe 换成新构建（9.12 MB），`dist/data/itm.db` 已由新版本迁移到 **schema v19**。
- **release exe 约 9.12 MB**（移除 Typst 与内嵌字体后，原 52.8 MB）。

## 2026-12-18 第五批（词库语义补正 + dist 重导）

1. **词库「清空 vs 从没编辑」分家（schema v18 → v19）**：`library_edit` 增 `is_empty` 列；用户删空词库写墓碑行（`position = -1`）；加载改为按 `library_touched(kind)` 判断是否覆盖导入基线（原来按「读出来非空」，导致删空后重启被基线复活）。
2. **恢复内置与主动清空分开**：`library_reset` 写 `reset="1"` + deleted → 投影删除本机全部行、回落导入基线；普通 `library_replace` 显式写 `reset="0"`，避免字段级合并残留旧 `reset=1` 使新词条重启消失。`write_projection` 里 `reset` 只在「不早于 items」时生效（`>=`，同一条 Op 时间戳相同也算），修掉冲突收件箱「采用落败值」只写单个字段时被旧 reset 清空的坑。
3. **升级设备补写**：`ensure_initial_ops` 在 `op_log` 非空时不再整体跳过，改走 `backfill_library_ops()`，只补 `op_log` 里还没有的 kind。
4. **照片包导出移到后台**：新增 `BgJob::PhotoPack`，大目录压缩不再卡界面线程（仍无中间进度与取消，后续可加）。
5. **dist 重导并升级**（用户同意）：import 基线 770/85/0（隐患 48、照片 753），两次导入 11 产物逐字节一致；dist exe 换新构建 9.12 MB；dist 库迁移到 schema v19。
6. **测试**：213 通过 / 0 失败 / 1 ignored（core 30、store 52、sync 63、docs 11、ui 52、import 6）。

## 2026-12-18 第四批（用户指示）

1. **词库接入同步（协议 v6 → v7）**：新增 `EntityKind::Library`（tag `library`）；`library_replace` / `library_reset` 改为写 Op（整表有序列表编码在 `items` 文本字段，kind = problem / note 各一条实体）；`apply_op_projection` 与 `write_projection` 增加 Library 分支重建 `library_edit`；`ensure_initial_ops` 覆盖词库；并发整表冲突进冲突收件箱。新增 store 同步/初始化两个测试。
2. **移除 PDF 导出**：报告页 9 张卡 → 8 张（去掉「PDF 台账」）；卡片编号/焦点/读屏/点击分支从 10..=18 改为 10..=17；删除 `itm-docs` 的 Typst 代码（`write_ledger_pdf` 等）与对应测试；删除导出完成窗「转成 PDF」按钮、`convert_docx_to_pdf`、`PDF_SCRIPT_BODY`、`BgJob::ConvertPdf`；移除 workspace 的 `typst`/`typst-pdf`/`typst-layout`/`rayon` 依赖、`assets/fonts`（NotoSansSC 两个 OTF + OFL.txt）。保留 Word / Excel / CSV 导出。release exe 52.8 MB → 约 9.1 MB。
3. **清理 `target/test-tmp`**：用户确认后清空（清前约 2.1 GB），清单在 `target/test-tmp-cleanup-list.txt`。
4. **文档**：README/AGENTS 去掉 PDF/Typst 描述并更新测试数、协议 v7、exe 大小；设计文档顶部标注 PDF 导出已移除；CHANGELOG 新增第四批。

## 2026-12-18 第三批（上一轮已完成）

- 旧版承租报告模板文件读取（项目级优先、旧全局模板回退，标题/检查单位/人员/报告说明占位符/默认整改建议/结尾/附照片开关）；旧版界面无模板编辑入口，不新增编辑页。
- 承租报告自动建议按当前词库重算；手填优先；无问题项回落模板默认建议。
- 承租自定义排序：承租单位页 + 导出快照都按 `tenant_names`（tenant_order）排。
- 恢复旧备份后重新同步提示：设置页/回收站两个入口统一文案，成功提示也带提醒。
- 导入器无旧来源 ID 的多段拆分不再撞实体 ID（楼栋 + 承租两侧）。
- 脚本：`ci-gates.ps1` 0–6 秒每 100ms 轮询 `PeakWorkingSet64` 取峰值；`soak.ps1` 改 `target/test-tmp/soak-run` 隔离副本；补 UTF-8 BOM。
- 交互/无障碍：多行输入补 `ES_WANTRETURN`；读屏快捷键解析兼容无冒号；冲突收件箱显示「名称（短ID）」；手工台账多段粘贴先确认。
- 测试补强：导入器 11 产物逐字节一致、公钥冲突、客户端身份拒绝、因果测试脱离设备 ID、清理占位断言等。

## 明确未做 / 需用户决定

- **72h 长跑**：**已按用户决定不做**（2026-12-18 从 AGENTS.md M5 出口移除；`scripts/soak.ps1` 保留备用，不作发布门槛）。
- **commit / 发版**：用户明确「先不提交 不发版 先改 改完再说」，保持未提交。
- **照片包导出**：已移后台，但仍无中间进度百分比与取消按钮。
- **`dist` 里的旧产物**（旧 PDF 输出、旧 backup zip、旧 outputs、`data/sync/identity.bin`）：未清理，需要时列清单再删。

## 记忆索引（完整细节在 `.dsh/memory/`）

- [v1.0.0 重写状态](.dsh/memory/v1-rewrite-state.md) — 交接快照（后附本轮更新说明）
- [已定功能取舍](.dsh/memory/agreed-feature-scope.md) — 用户逐项定下的必做与明确不做清单
- [数据全在程序目录](.dsh/memory/data-all-in-program-dir.md) — 运行数据布局，禁止写程序目录外
- [开发期间不提交不发版](.dsh/memory/no-commit-during-development.md) — 未明确要求就不 git commit/推送/发版
- [后台操作不打扰](.dsh/memory/background-only-operations.md) — 测试与自动化一律后台/离屏，不弹窗不抢前台
- [资源占用最小化](.dsh/memory/minimize-resource-usage.md) — 常驻资源压到最小但不能牺牲功能
- [重写保留旧逻辑](.dsh/memory/preserve-old-logic-on-rewrite.md) — 功能细节与旧版 Word 模板必须完整还原
- [无旧版兼容层](.dsh/memory/no-legacy-compat-layer.md) — 运行时不兼容旧 1.x 数据，导入只是一次性迁移工具
- [主动做设计决策](.dsh/memory/design-decisions-autonomy.md) — 界面摆放交互由 agent 直接定完整方案
- [主题全量变量化](.dsh/memory/theme-variables-not-patches.md) — 深色模式走语义变量，禁止补丁式覆盖
- [先证据后归因](.dsh/memory/diagnose-with-evidence-not-assumption.md) — 归因故障先查日志/配置/源码证据
- [台账来源 ID 撞车风险](.dsh/memory/ledger-source-id-collision-risk.md) — 旧来源 ID 哈希不含楼栋/月份，匹配须带组合身份
- [目录与测试约定](.dsh/memory/testing-and-dir-conventions.md) — Rust cargo 工作区、cargo test 回归、在用版只读
- [原 Claude 索引（迁移留存）](.dsh/memory/MEMORY.md) — 迁移前 Claude Code 项目记忆的原始 MEMORY.md
