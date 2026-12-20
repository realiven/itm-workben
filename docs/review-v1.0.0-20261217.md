# v1.0.0 代码审查与下一阶段规划

日期：2026-12-17　范围：`itm-core` / `itm-store` / `itm-sync` / `itm-docs` / `itm-ui` / `itm-import` / `scripts` / 仓库卫生
方法：4 个只读审查并行进行；关键结论逐条回读源码核实，标注「已核实 / 待复核」。本次未构建（当前环境无 cargo）。

## 一句话结论

功能覆盖完整、测试底子好，但有 8 个「红线级」缺口：冲突收件箱实际没实现、名称当主键、首次启用同步会漏数据、Word 报告丢补测日期、照片目录键不统一、REKEY 时序反了、批量销号非原子、新楼栋不落库。单机演示没问题，但多设备数据正确性与报告交付会受影响，属于发布前必须处理。

## P0：发布前必须修（均已核实）

| # | 问题 | 证据 | 影响 | 建议 |
|---|---|---|---|---|
| P0-1 | 冲突收件箱未实现：投影重建按 (HLC,设备) 取最大，落败值直接丢弃；core 有 `merge.rs`/LostValue，但生产路径没有调用 | `itm-store/src/lib.rs:2090-2118`、`:2491-2520`；README:15/27 声称有 | 违反红线 2「冲突不静默」；两端并发改同一字段时另一端的值无声消失 | 投影重建改走 core 合并；落败值写入 conflict 表；UI 增加「冲突收件箱」入口 |
| P0-2 | 名称即身份：项目 key = 项目名；楼栋/单位 key = `项目名\|名称` | `itm-ui/src/data.rs:1338`；`itm-store/src/lib.rs:1734/1749` | 违反红线 3；改名=删旧建新、历史断链；跨设备同名会合并 | 实体表改稳定 UUID，名称降为字段；配一次性迁移 |
| P0-3 | 新增巡检时，若楼栋是新的，只 push 到内存，未调用 `store.save_building` | `itm-ui/src/main.rs:1741-1753`（同函数 `:1707` 只存巡检） | 重启后新楼栋消失，统计/照片路径错位 | 新增巡检时同事务写入楼栋实体 |
| P0-4 | 首次启用同步前的楼栋/单位/项目信息等本地编辑不进 `op_log`：无签名时 `write_op_in_tx` 直接应用投影后返回；`ensure_initial_ops` 只转 6 类表 | `itm-store/src/lib.rs:224-237`、`:433-508` | 这些数据不会同步到对端，空设备接管后缺失 | `ensure_initial_ops` 覆盖全部本地表；或统一「本地写即产生 Op」 |
| P0-5 | REKEY 先换钥、后解密验签 | `itm-sync/src/frame.rs:160-166` | 构造带 REKEY 标志的伪帧可让接收密钥错位，通道永久失步 | 先用候选钥解密成功，再提交换钥 |
| P0-6 | Word 实测报告丢失「补测」日期：两处都传 `&[]` | `itm-docs/src/legacy_report.rs:463/566`；UI 导出 `date_note: String::new()`（`itm-ui/src/main.rs:18428`） | 报告与旧版模板不一致，交付物缺内容 | 传入记录里的 extra_dates，按 `补测：MM-DD` 输出 |
| P0-7 | 照片目录键不统一：巡检保存用 `project_key`，照片包/承租报告用项目名；`export_photo_pack` 还少了 `safe_name` | `itm-ui/src/data.rs:1623-1628`；`itm-ui/src/main.rs:14018`、`:14277`、`:18475` | 项目改名后照片包与报告找不到照片，静默丢图 | 统一用 `project_key` + `safe_name`；旧目录做一次迁移 |
| P0-8 | 批量销号逐行 `save_edit`，每行独立事务；后续行日期校验失败时前面的行已落库 | `itm-ui/src/data.rs:1561-1596` | 批量操作可能「改了一半」，用户看到部分成功 | 先全量校验（日期按 date_key 比较），再单事务写入 |

## P1：发布前强烈建议

| # | 问题 | 证据 | 说明 |
|---|---|---|---|
| P1-1 | 快照接收端逐块无上限：只校验 meta 的 `db_size≤64MB`，但按 `db_chunks` 一直累加，最多 4096×2MB≈8GB | `itm-sync/src/replica.rs:463-481`（已核实） | 正常对端不会触发；恶意/故障对端可打爆内存。应逐块限额并累计校验 |
| P1-2 | 快照导入文件按单帧发送，单文件 >2MB 必失败（`MAX_FRAME=2MB`） | `itm-sync/src/replica.rs:436-438`、`frame.rs:18`（已核实） | 当前 `data/import` 最大 214KB，属潜在问题；新项目数据变大后会立刻踩中 |
| P1-3 | 照片 blob 未接入同步（服务端接口有 `Option<&BlobStore>`，UI 传 None） | `itm-sync/src/replica.rs:259`；`itm-ui/src/main.rs:8471`（待复核） | 与 README「内容寻址 blob」不符；换机后照片不同步 |
| P1-4 | 备份包含 `sync/identity.bin`，恢复会覆盖本机身份 | `itm-store/src/lib.rs:2902-2911`（已核实备份侧；恢复侧待复核） | 把备份复制到别的机器恢复 = 克隆设备身份；README:37 只写「DPAPI 保护」不够 |
| P1-5 | 恢复备份非原子：换库成功后才拷 import/照片/身份 | `itm-store/src/lib.rs:3011-3098`（待复核） | 中途失败会留下新库 + 旧附件；恢复旧库还会让 op_log/HLC 回退，对端可能永久卡同步 |
| P1-6 | release 配置 `panic=abort`，`catch_unwind` 失效；panic hook 在 release 为空 | `itm-ui/Cargo.toml:35`（已核实）；`itm-ui/src/main.rs:10159`（待复核） | 崩溃无日志、无法兜底 |
| P1-7 | 运行日志时间用 UTC 计算时分 | `itm-ui/src/main.rs:777`（待复核） | 东八区日志差 8 小时，排障会误判 |
| P1-8 | 无项目时「新建项目」先返回 Err、store 未保留 | `itm-ui/src/data.rs:504-506`（待复核） | 空库场景无法建第一个项目 |
| P1-9 | 删除楼栋/单位后按当前名册过滤巡检/走访，历史记录与台账行一起消失 | `itm-ui/src/data.rs:688-690`（待复核） | 与界面「历史保留」承诺矛盾 |
| P1-10 | 剪贴板图片上限 80MP，32bpp 最多约 320MB，且在 UI 线程解码 | `itm-ui/src/gallery.rs:225`（已核实） | 破坏 70MB 内存红线；应限 8–10MP 并移后台 |
| P1-11 | a11y 屏幕坐标未乘界面缩放 | `itm-ui/src/main.rs:11117-11120`（待复核） | 缩放后读屏定位错误 |
| P1-12 | 服务端同步失败、自动更新错误只写 debug 日志（release 为空） | `itm-ui/src/main.rs:8490/9401`（待复核） | 用户无感知 |

## P2：收尾与仓库卫生

- README 与代码不符：schema 写 v9（实际 v13）、测试数写 4/21（实际 10/24）、CHANGELOG 写 127+1（实际 136+1）——已核实 `README.md:29-32`。
- README 声称「冲突收件箱」但实现缺失（与 P0-1 同一问题）。
- `build/ci-gates.ps1`、`build/soak.ps1` 位于被忽略的 `build/`，与 AGENTS「门槛进 CI」冲突。
- `itm-import` 无测试；对账口径 71+331+1+15=418>416（desc_mismatch 同计 matched 与 quarantined），待复核。
- `report.rs:211` 直接写目标文件，未走 `.tmp→fsync→rename`，待复核。
- ~~PDF 字体每次重新解析（16.8MB），峰值 91.6MB 超 70MB 预算，待复核。~~ PDF 导出已于 2026-12-18 移除。
- 可清理残留：`build/*.png`、`build/*.log`、`build/patch_*.py` / `fix_*.py`、`build/e2e-*.ps1` / `verify*.ps1`、`build/itm.db*`、`build/import2`、`build/test-tmp`；`dist/soak-*.csv`、`dist/sync/identity.bin`、`dist/data/itm.db.old`、`dist/data/logs`、`dist/data/sync`、`dist/tmp`。
- 必须先入库/备份：`crates/itm-store`、`crates/itm-sync`、`crates/itm-docs`、`crates/itm-ui/src/{a11y,gallery,security}.rs`、`assets/fonts|pinyin|project-qr`、`docs/adr/0006|0007`；`build/keys/update-signing.key` 需离线备份（当前唯一副本在被忽略目录）。

## 误报 / 不成立

- 「Buildings/Library 行点击不可达」不成立：`handle_click` 在 `itm-ui/src/main.rs:15169/15243` 独立判断坐标，不依赖 `hit_test` 的 `Hit::Row` 分支。`hit_test` 未包含这两个页面只影响悬停/焦点，不影响点击。

## 下一阶段规划（建议顺序）

### 阶段 A：数据正确性小修（先做，预计 1–2 个开发日）
1. 新楼栋落库（P0-3）
2. 批量销号改单事务 + 全量预校验（P0-8）
3. 照片目录统一 `project_key` + `safe_name`，旧目录一次性迁移（P0-7）
4. Word 报告补测日期（P0-6）
5. REKEY 先验后换（P0-5）
6. README/CHANGELOG 数字校正（P2）
- 验收：`cargo test --offline --workspace` 全绿 + 新增 5 个针对性测试；真实数据导出一次 Word 核对补测日期；照片包在改名项目中能打全。

### 阶段 B：同步语义闭环（P0-1 / P0-2 / P0-4，单独立里程碑）
- 冲突收件箱：投影重建走 core 合并，落败值入 conflict 表 + UI 查看/处理入口。
- `ensure_initial_ops` 覆盖全部本地表，或统一「本地写即产生 Op」。
- 项目/楼栋/单位改 UUID 主键：一次性迁移 + 旧台账来源组合键兼容；改动面大（store schema、data.rs、main.rs、报表、同步），单独排期。
- 验收：并发字段冲突双端用例、首次启用同步迁移用例、改名/删除后历史保留用例。

### 阶段 C：可靠性硬化（P1）
- 快照逐块限额与流式校验；导入文件 1MB 分块；blob 接入同步；备份身份排除/提示；恢复原子化；release panic 日志；日志本地时间；解码限内存并后台化；a11y 缩放修正。

### 阶段 D：收尾验收与仓库整理
- ~~Word→PDF、含照片的全套 Word 在真机验收。~~ PDF 已移除；仅保留含照片 Word 的人工验收。
- 清理 build/dist 测试残留；`ci-gates.ps1` / `soak.ps1` 移入 `scripts/` 并提交。
- 版本号/文档一致性检查。
- 提交与发版按用户明确指令执行（开发期红线：不 commit / 不 tag）。

## 验证基线

- 记录在案：`cargo test --offline --workspace` 136 通过 / 1 ignored；本次未重跑（当前环境无 cargo）。
- 动手前必须在 Windows 本机重跑一次，确认基线；每个阶段结束再跑一次并记录数字。

## 实施记录

- 2026-12-17：阶段 A 已在代码中实施（P0-3/5/6/7/8 + 文档数字），未构建、未跑测试。改动文件：`crates/itm-ui/src/{main.rs,data.rs}`、`crates/itm-store/src/lib.rs`、`crates/itm-sync/src/frame.rs`、`crates/itm-docs/src/legacy_report.rs`、`README.md`、`CHANGELOG.md`。新增测试：`frame.rs::forged_rekey_frame_does_not_desync`、Word 报告补测断言。下一步需在 Windows 本机跑 `cargo test --offline --workspace` 并做真机验收。
- 2026-12-17（续）：Windows 本机已构建并通过全量测试。阶段 A 补齐测试（新楼栋同事务落库、批量销号预校验+单事务、`date_key` 比较、照片目录 key 回退、Word 补测日期）；阶段 A 编译问题修复（`ExportContext` 照片目录、新增巡检借用、`ProjectEditRow` PartialEq）。
- 2026-12-17（续）：阶段 B 完成 P0-1 冲突收件箱（schema v14 `conflict`/`conflict_resolution`；投影重建走 `itm_core::Entity::apply`，落败值入表；store `conflicts/resolve_conflict`；设置页入口与冲突弹窗，采用落败值生成新操作）与 P0-4 `ensure_initial_ops` 覆盖全部本地表并单事务写入。**P0-2（项目/楼栋/单位改稳定 UUID 主键）未实施**，需单独立里程碑（涉及 store schema、data.rs、报表、同步迁移）。
- 2026-12-17（续）：阶段 C 完成 P1-1（快照分块限额/累计校验）、P1-2（导入文件 1MB 分块，协议 v3 起）、P1-3（照片清单+`data/blobs/` 分块双向同步，协议 v4，同名不同内容另存 `-sync-<哈希>`；新增 `photosync.rs` 与 `photo_sync.rs` 集成测试）、P1-4（备份排除设备身份、旧备份身份忽略）、P1-5（恢复暂存+原子换入+失败回滚；旧备份库回退 op_log/HLC 的跨设备问题仍建议在恢复旧备份后重新同步核对）、P1-6（release 改 unwind、崩溃日志 `crash-YYYY-MM-DD.log`）、P1-7（运行日志本地时间、固定写程序目录）、P1-8（空库可建首项目）、P1-9（删除楼栋/单位保留历史；修正本地编辑 project_id 归一）、P1-10（剪贴板上限 1000 万像素+后台线程）、P1-11（a11y 坐标乘缩放）、P1-12（服务端同步/自动更新失败写日志并在状态条提示）。P2 顺带修复 `itm-import/report.rs` 原子写。
- 2026-12-17（续）：**P0-2 完成**。项目/楼栋/承租单位改稳定 UUID 主键，名称可改字段；schema v15 新增 `project_entity`/`building_entity`/`tenant_entity`/`entity_alias`，旧 v14 表与旧 Op 一次性迁移并幂等；巡检/走访/手工台账补稳定引用列并回填旧记录；旧忽略名单写回稳定 ID；照片目录迁为 `photos/<项目UUID>/<月份>/<主体UUID>/`（旧树一次性迁移、清理 `.thumbs`、冲突 `-legacy-N`）；同步协议 v4→v5。导入器旧台账来源改组合身份匹配，归档实测对上来源 84、隔离 2。新增测试：store v14→v15 迁移幂等、改名/删除双端收敛、旧 Op 别名归并；ui 照片目录迁移/改名/删除/回填/旧 ui-state；importer 组合键匹配与歧义隔离。
- 最终测试：`cargo test --offline --workspace` 163 通过 / 0 失败 / 1 ignored（core 28、store 38、sync 54、docs 10、ui 31、import 2）。仍未做：真机 Word→PDF 与含照片全套 Word 验收、build/dist 残留清理与脚本迁入 `scripts/`、提交发版（按用户指令）。
- 2026-12-17（续）：**遗留问题清理**。① 导入器补齐旧版「一条源描述拆多行」规则（`itm-core::ledger::split_source_issue/split_source_key`，来源 ID `X`、`X#2`…），归档只读重跑：台账 416 行全部对上来源（85）、隔离 0（原 `#2` 拆分行与描述不一致行均已消解），两次导入逐字节一致；② 回收站新增「已删除项目」并可恢复（`Dataset.deleted_projects`，`set_project_deleted(false)`）；③ 承租单位排序持久化：schema v16 `project_entity.tenant_order`（单位 UUID 列表，走 Op 同步），上移/下移落库，改名保持位置、新建排末尾；④ PDF 字体内嵌改为 `LazyLock` 一次解析复用；⑤ 备份 zip 与照片包在 rename 前 `sync_all`（导出红线）；⑥ `ci-gates.ps1`/`soak.ps1` 移入 `scripts/`（AGENTS 已注明用法）。测试 164 通过 / 1 ignored（core 29、store 39、sync 54、docs 10、ui 30、import 2）。另按用户要求移除设置页「静态加密」（Windows EFS）开关及全部相关代码与 2 个测试（首次启用会触发 Windows 证书备份提醒，对普通用户弊大于利）；`legacy_report.rs` 的 Word 导出补 `sync_all`。仍未做：真机 Word→PDF 与含照片全套 Word 验收、build/dist 残留清理（需用户确认清单）、提交发版。

- 2026-12-18（续）：**多代理审查与体验修复**。8 个维度并行审查 + 独立复核共 130 条（有效 126）。已修复：编辑异常项描述被拆分截断、管理系统删除后异常复活、名册外走访单位不落实体、恢复备份对话框卡死与回滚删旧副本、基线手工台账假删除（schema v17 `manual_ledger_tombstone`）、同步同序号异哈希分叉静默跳过、承租台账导出忽略月份/忽略名单、审查失败场景的更新回滚（看门狗进程 + 延迟确认）、报告页 3×3 导出卡编号错位与底部说明裁切、批量选择 Ctrl 点击无法取消/无高亮/筛选后隐藏选中、忽略设置勾选不刷新、矮窗侧栏重叠、最小窗口页头与表格列、清空项目字段/楼栋系统/巡检日期不生效、占位行走访取消残留、多处对话框 Esc/Enter 误触、照片窗口按钮重叠、ci-gates/soak 脚本编码等；并移除设置页 EFS 静态加密。全量测试 170 通过 + 1 ignored。遗留：恢复备份与后台同步的并发互斥、空设备快照传输原子性、照片画廊删除同步、旧版承租报告模板细节复刻、dist 基线仍是旧导入器产物（769/71/15）、真机 Word→PDF 验收。
