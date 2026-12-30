# 联齐消防工作台 · 开发规则（v1.0.0 起）

> 唯一版本：**1.0.31**。旧 1.x 代码已归档，不在本仓库演化。
> 规则冲突时：先看本文件红线，再看 `docs/design/ITM-从零设计.md`。

## 项目身份

- display_name: 联齐消防工作台（界面/文档使用）
- package: workspace 七个 crate：`itm-core` / `itm-import` / `itm-store` / `itm-sync` / `itm-docs` / `itm-view` / `itm-webui`
- exe: `itm-workben.exe`（Cargo `[[bin]]` 名为 `itm-workben`，发布版与本地 debug/release 构建同名）
- repo: `realiven/itm-workben`
- gitee_mirror: `realiven/itm-workben`（`https://gitee.com/realiven/itm-workben`，代码与 6 资产发行版镜像 + 默认第二更新通道；GitHub 仍主仓）
- conversation: `itm-workben vX.Y.Z`

## 目录

```
Cargo.toml          工作区，版本只在这里改
crates/             每个 crate 一个边界，依赖只能向下（app → store/sync/docs → core）
docs/design/        架构设计（改架构先改文档）
docs/adr/           决策记录，一号一文件
assets/             内置词表、图标（构建期嵌入；字体已于 2026-12-18 随 PDF 移除一并删除）
scripts/            构建、发布、校验
```

运行时只允许写程序目录：`data/ outputs/ backups/ downloads/ tmp/ updates/ webview/`。
禁止写系统「下载」、AppData、Windows 临时目录；测试临时目录用 `target/test-tmp/`。
默认数据布局（全部在程序目录内）：`data/import/`（导入基线）、`data/photos/`（原图+`.thumbs` 缩略图缓存）、`data/blobs/`（内容寻址对象库，照片同步用）、`data/logs/`（按天运行日志与崩溃日志）、`data/sync/`（设备身份）、`data/itm.db`（SQLite）、`data/ui-state.json`（窗口/主题/当前项目/缩放）；导出在 `outputs/`，备份与回收站在 `backups/`。

## 红线（做了就回滚）

1. **数据不丢**：任何写路径必须先落本地库再返回；禁止只写内存、禁止部分写入。
2. **冲突不静默**：字段级合并落败方必须进冲突收件箱；禁止「后者覆盖前者」而无记录。
3. **身份不是名字**：实体主键一律 UUID；名字只是可改字段。禁止用项目名/楼栋名/单位名当键或路径身份。
4. **派生不参与同步**：台账、统计、搜索索引、缩略图、报表一律本地重建，禁止写入操作日志。
5. **不启网络服务**：界面与后端同进程；唯一监听是同步端口，且必须先完成加密握手。
6. **无云无账号无中继服务器**：不得引入登录、遥测、云同步或中继服务器；数据层允许已配对设备之间对等转发第三方已签名操作（转发公钥需与设备 ID 自洽校验）。
7. **内存有预算**：托盘 ≤25 MB、开窗 ≤70 MB；新增缓存必须有上限与淘汰；大文件必须流式。
8. **空闲为零**：禁止新增周期轮询/全盘扫描；所有后台工作事件驱动。
9. **界面规范**：简约、协调、大方、开箱即用；颜色/间距/字号全部走设计令牌，禁止硬编码色值。
10. **导出确定性**：同数据同模板输出字节一致；写 `.tmp` → fsync → rename，禁止直接写目标路径。
11. **版本一致**：`Cargo.toml`、`CHANGELOG.md`、启动日志、`/api` 等任何暴露版本处必须一致。
12. **旧数据与在用版只读**：`D:\Backup\itm-workben-archive-20261215\` 只读归档与在用便携版 `D:\apps-portable\itm-workben-portable\` 只读，不写、不删、不移动（旧目录 `D:\apps-portable\itm-workben\` 已按用户确认删除）。
13. **删除先列清单**：任何 `rm`/`git reset`/重装类操作先列出将删除的路径，经确认后执行。
14. **测试先于功能**：合并收敛、崩溃恢复、迁移对账的测试不通过，不得进入下一里程碑。

## 构建与测试

```bash
# 日常测试统一入口（已自动配好 MinGW PATH；无论成败，跑完自动回收超预算旧哈希目录与超期 test-tmp 残留）
python scripts/dev_test.py
# 透传参数示例：python scripts/dev_test.py -p itm-webui --test write_test
# 手动执行一次磁盘回收（--dry-run 只看会清多少；CI 与发版脚本结束也会自动调用）
python scripts/dev_gc.py
# 导入器（如手动跑 cargo 命令，先 export MinGW PATH）
export PATH="/d/tools/mingw/mingw64/bin:$HOME/.rustup/toolchains/stable-x86_64-pc-windows-gnu/lib/rustlib/x86_64-pc-windows-gnu/bin:$PATH"
cargo run -p itm-import --offline -- --data "<备份目录>\data" --out "<程序目录>\data\import"
```

**为什么必须走 `dev_test.py` / 定期跑 `dev_gc.py`（2026-12-25 实验核实）**：Cargo 1.100 默认把每个编译单元放在 `target/<profile>/build/<包>/<metadata>/`，`<metadata>` 哈希包含包版本号与编译 profile——每次 bump 根 `Cargo.toml` 版本号再跑全量测试，7 个 crate 的所有测试目标都会另建一整套全新目录（约 30 套测试 exe），Cargo stable 从不自动删除旧哈希目录（`-Z gc` 仍为 nightly 专属）。同一配置重复跑测试本身是 Fresh 收敛的，堆积来自「多版本号/多编译配置历史留档 + 测试临时目录按 PID 命名跑完不自删」。因此：[profile.dev] 已配 `strip = "debuginfo"`（测试 exe 缩约 70%），日常测试请走 `dev_test.py` 而非裸 `cargo test`，让自动回收事件驱动执行（无需后台轮询）。测试基线目录 `.runtime/webui-write-test`、`.runtime/webui-test-data`、`baseline` 等由 `dev_gc.py` 永久保护，严禁当垃圾删除。

发布门槛：`powershell -ExecutionPolicy Bypass -File scripts\ci-gates.ps1 [-Perf]`（全量测试 + 内存预算 + 导出一致性 + 可选 624 MB 吞吐）。长跑监测脚本 `scripts\soak.ps1` 保留备用，不作为发布门槛。

发版双仓同步（经用户确认发版后执行）：commit/tag 同时推 `origin`（GitHub 主仓）与 `gitee`（SSH 加 `-o IPQoS=none -o ServerAliveInterval=15` 防断流）；GitHub Release 传齐 6 资产后，用 `python scripts/sync_gitee_release.py --repo realiven/itm-workben --version <ver> --pkg-dir build/release/updates/itm-update-<ver> --zip build/release/itm-workben-portable-<ver>.zip --keep 10 --include-loose --token-file "<本地令牌文件>"` 同步到 Gitee Release（同样 6 资产，自动做无令牌匿名下载 SHA-256 核验并保留最近 10 版附件）。严禁把客户端默认更新源设成只走 Gitee（保持 GitHub API→CDN 第一、Gitee 第二）。

MinGW 的 `dlltool.exe` 在 `/d/tools/mingw/mingw64/bin`，windows 依赖编译需要它。

本机已有 MinGW（`/d/tools/mingw/mingw64`），SQLite bundled 依赖可编译；构建时把 MinGW bin 放在 PATH 最前。

## 里程碑

| 阶段 | 内容 | 出口 |
|---|---|---|
| M1 | 内核（ID/HLC/Op/合并/台账）+ 导入器 + 原生窗口骨架 | **已完成**：25 测试全绿；导入两次逐字节一致；托盘 7.2 MB |
| M1.5 | 七页真实数据、台账/巡检/承租走访增改删、SQLite、CSV/Excel/Word、搜索、深浅双主题、托盘/单实例 | **已完成**：34 测试；SQLite schema v6；导出、备份恢复、走访增改删与主题切换实测通过 |
| M2 | 主链路页面 + 导出（DOCX/XLSX）一致性 | **已完成**：当时 36 测试；DOCX/XLSX 同数据同模板两次导出逐字节一致（PDF 导出于 2026-12-18 按要求移除） |
| M3 | 同步（Noise + 操作复制 + 内容寻址） | **已完成**：108 测试通过（另 1 ignored 基准）；本机双进程真实 TCP 收敛；空设备快照接管与篡改拒绝；120 次随机并发操作两端投影一致；624 MB 首传 3.40 s（183.8 MB/s） |
| M4 | 备份恢复、更新签名、诊断页 | **已完成**：坏库/坏快照/路径穿越/断网/篡改更新包全部演练通过；设置页显示运行内存、数据库大小与操作条数 |
| M5 | 硬化与发布 | 全部门槛进 CI（72h 长跑已按用户决定不做） |

## 用户偏好

- 用简体中文，大白话先给结论；专业词当场解释。
- 反馈要勤：每 1–3 个动作说一句进度；卡住/变向/收尾都要说。
- 复杂问题直接给方案，不抛回去。
- 版本发布后对话改名为 `itm-workben vX.Y.Z`。

## 项目记忆（ZCode 主用）

- 长期记忆主库在 `D:\Backup\Documents\ai-workspace\space-memory`（已由 ZCode 接管，不依赖 DSH 插件）；ZCode 全局规则在 `C:\Users\impc\.zcode\AGENTS.md`。
- 项目记忆目录：`D:\Backup\Documents\ai-workspace\space-memory\03-项目记忆\01-dev-itm-workben\目录.md`（scope 名 `dev-itm-workben`）
- 全局记忆目录：`D:\Backup\Documents\ai-workspace\space-memory\02-全局记忆\目录.md`
- 查记忆优先跑：`python "D:\Backup\Documents\ai-workspace\space-memory\08-工具\02-混合检索\记忆检索.py" "问题" --scope dev-itm-workben --top 5`（查全局去掉 `--scope` 或换 `--scope 全局`），只读命中 1–3 篇正文。
- 写入/检索规则：`D:\Backup\Documents\ai-workspace\space-memory\01-规范\记忆规则.md`、`D:\Backup\Documents\ai-workspace\space-memory\01-规范\写入与检索流程.md`（写完更新目录卡并跑 `记忆索引.py` 与 `记忆体检.py`）。
- 本目录不再存放项目记忆正文；原 `.dsh/memory/` 已迁走。发版后会话改名用 ZCode 内置 `RenameSession`（`sessionId` 传环境变量 `ZCODE_SESSION_ID`）。
