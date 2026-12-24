# 联齐消防工作台 · 从零设计（天花板 100%）

> 2026-12-15 · 前提：**没有任何历史包袱；开发成本与维护成本都不计**。
> 唯一优化目标：**资源占用最低、运行效率最高**（在「有完整界面」的产品前提下）。
> 产品边界：Windows 桌面、单用户本机免登录、离线优先、多机局域网/虚拟组网 P2P 同步、消防维保巡检 + 承租检查 + 台账 + 报告导出、中文输入与拼音搜索、无云端无中继。
>
> **变更（2026-12-18）**：按要求移除 PDF 导出（Typst 引擎与内嵌字体一并删除）；导出只保留 Word / Excel / CSV。下文涉及 PDF/Typst 的段落为历史设计记录。

---

## 0 设计宪法（十条第一性原理）

后面每一个决定都从这十条推出来；有冲突时按序号优先。

1. **离线不可谈判**：所有读写先落本机；网络只是增强，不是前提。断网时功能 100%。
2. **名字不是身份**：一切实体用不可变 UUID，名字只是可改标签。改名/合并/移动是改一个字段。
3. **操作日志是事实源，表是投影**：一切状态可由 op log 重建；表坏了、索引坏了、缓存坏了，重算即可。
4. **冲突永不静默丢数据**：确定性规则决定当前值，落败的一方进「冲突收件箱」，人看得见、可恢复。
5. **派生数据不参与同步**：台账、统计、缩略图、搜索索引、报表全部本地重算，不进日志。
6. **内容即地址**：照片/附件以 BLAKE3 为身份；重命名、移动、复制、多处引用零拷贝。
7. **资源有预算**：内存有上限、IO 必流式、队列必有界、缓存必可淘汰；常驻不涨是功能需求。
8. **安全默认最强**：不部署 HTTP 服务、传输走 Noise、操作签名、更新验签、密钥进系统凭据库。
9. **空闲接近于零**：纯事件驱动，没有周期扫描；窗口关闭即释放界面资源（窗口、GPU 纹理、布局与字体缓存）；托盘常驻只有后端。
10. **每个交付物可验证**：导出确定性、备份可恢复演练、哈希可校验、指标可自证。

---

## 1 产品边界与不变量（不可破坏）

| 不变量 | 说明 |
|---|---|
| 无账号、无登录 | 打开即用；多设备靠配对码/校验码识别，不做用户体系 |
| 无云、无中继、无服务器 | 数据永远只在用户自己的设备上；异地靠蒲公英/ZeroTier/EasyTier 虚拟网 |
| 便携目录 | 只写程序目录：`data/ outputs/ backups/ downloads/ tmp/ updates/ webview/`；不写 AppData / 系统下载 / 临时目录 |
| 单 exe 交付 | 全部静态编译进 exe；**零运行时依赖**（连 WebView2 都不需要） |
| 中文优先 | 输入法组合态（composition）不打断、拼音首字母搜索、资源管理器式排序（数字按数值） |
| 数据可带走 | 开放 `.itm` 归档格式；任何数据都能完整导出/导入，不锁定 |
| 现场可用 | 弱网、无网、多机同时改同一项目、照片几千张、老办公机 4GB 内存 |

---

## 2 技术选型总表

| 层 | 选择 | 为什么 |
|---|---|---|
| 语言 | Rust 2024 | 内存安全、单 exe、性能可预测 |
| 界面 | **Windows 原生自绘**：Win32 窗口 + Direct2D（GPU）+ DirectWrite（文字）+ TSF/IMM32（输入法）+ UIA（无障碍）+ WIC（图像） | 没有网页内核；内存、CPU、首屏全面低于 WebView2 一个档次 |
| 界面框架 | **自研 Rust 界面框架**（保留式场景图 + 虚拟化 + 焦点/输入法状态机 + 主题令牌） | 只做本产品用得到的控件，不背浏览器的通用负担 |
| 存储 | **SQLite（rusqlite bundled，WAL）** | 事务、索引、FTS5、备份 API、零外部依赖、可嵌入 |
| 进程内通信 | **同进程直接函数调用** | 零 IPC、零序列化、零端口；界面读数据就是一次内存访问 |
| 同步传输 | **Noise Protocol XX**（`snow`，`Noise_XX_25519_ChaChaPoly_BLAKE2s`）over TCP | 不手搓密码学：互相认证 + 前向保密 + 抗重放 |
| 设备身份 | Ed25519 长期签名密钥 | 每条操作签名；对端可验证来源；审计不可抵赖 |
| 内容寻址 | **BLAKE3**（`blake3`） | 比 SHA-256 快数倍；分块 Merkle 树天然支持续传/校验定位 |
| 搜索 | SQLite FTS5（`trigram`）+ 预计算拼音列 | 中文子串 + 首字母，毫秒级；无前端全量过滤 |
| Word | 手写流式 OOXML（`quick-xml` + `zip`） | 内存与照片数解耦；确定性字节输出可做 golden 测试 |
| Excel | `rust_xlsxwriter` 流式写 | 纯 Rust、无 Office 依赖 |
| PDF | **内嵌 Typst 编译引擎** | 不依赖本机 Word/WPS；同数据同模板字节一致；字体子集内嵌，中文排版好 |
| 图片 | **WIC（系统解码，支持按比例降采样）** + `fast_image_resize` + EXIF；Direct2D 位图纹理预算 | 解码峰值可控；过期纹理按 LRU 释放 |
| 异步 | tokio | 网络/定时/取消语义统一；与界面消息循环解耦 |
| 日志 | `tracing` + 自研脱敏/限流/轮转 | 结构化 + 空闲零写入 |
| 测试 | proptest、insta、cargo-fuzz、自定义同步仿真器、Playwright | 证明收敛，不只测 happy path |

**明确不用**：任何网页内核（WebView2/Electron/CEF）、Qt、WinUI、.NET、通用 CRDT 库（Automerge/Yjs）、ORM、本地 HTTP 服务器、任何云服务/遥测。

> **名词澄清：Win32 不是 32 位。** Win32 是 Windows 桌面 API 的历史名称（32 位和 64 位程序都用它）。本项目只出 **x64**（可选 ARM64），**不出 32 位版本**：32 位进程地址空间只有 4 GB，照片缓存和大文件映射很容易撞墙，且 Win11 已不支持 32 位。用 64 位换来的是稳定性，不是多占内存——同功能下 64 位的额外开销只有几 MB 级指针膨胀。

---

## 3 系统架构

### 3.1 编译期分层（Cargo workspace，模块边界由编译器保证）

```
itm-core        纯领域：实体、Op、HLC/因果、reducer、投影、冲突规则（无 IO，全部可属性测试）
itm-store       SQLite：schema/迁移、单写线程、读池、查询、FTS、快照/备份
itm-blobs       内容寻址对象库：分块 Merkle、缩略图、GC
itm-sync        Noise 会话、发现、配对、协议、反熵、blob 传输
itm-docs        DOCX / XLSX / Typst-PDF 流式生成、模板
itm-jobs        持久化任务队列：导出/导入/备份/恢复/合并
itm-platform    单实例、托盘、窗口/界面资源生命周期、更新、凭据库、日志
itm-webui       现行界面框架（WebView2 + 原生窗口；原 itm-ui 自绘界面已于 2026-12-24 移除）
itm-app         应用服务门面：命令、校验、事件分发、诊断（同进程调用）
```

依赖方向只能自上而下（`itm-app → itm-store/itm-sync/itm-jobs/... → itm-core`），`itm-core` 不依赖任何 IO crate。

### 3.2 运行时模型

```
UI 线程（Win32 消息循环；窗口按需创建/销毁）
   │  同进程直接调用（无 IPC、无序列化）
   ▼
itm-app（命令路由、校验、事件分发）
   ├─► 事件总线（broadcast）──► UI Channel
   ├─► DB 写线程（独占连接，串行事务）
   ├─► 读连接池（WAL 下并发读，≤4）
   ├─► 同步：每个对端一个 tokio task（Noise 长连接）
   ├─► 任务池：重任务并发 1、轻任务 2（导出/备份/合并）
   └─► 缩略图池：并发 2，单张解码内存上限硬约束
```

- **没有任何轮询循环**：UI 变化由事件推送；同步由「本地操作/收到对端事件」触发；心跳 20s 只维持连接。
- **写路径唯一**：命令 → 领域校验 → 生成 Op → 签名 → 写 op log + 更新投影（同一 SQLite 事务）→ 发布事件 → 异步通知同步层。
- **崩溃安全**：进程任何时刻被杀，重启后 SQLite WAL 恢复；未完成任务从 `job` 表恢复/清理；坏掉的对象按内容哈希重新校验。

---

## 4 数据模型

### 4.1 实体（全部 UUIDv7，时间有序）

| 实体 | 关键字段 | 说明 |
|---|---|---|
| `project` | id, name, tech_lead, maint_unit, staff, ignored | 维保项目 |
| `building` | id, project_id, name, sort_key, ignored | 楼栋；归属项目 |
| `system` | id, name, sort_key | 全局系统字典（消火栓、防烟排烟、应急照明…） |
| `inspection` | id, project_id, building_id, month, date, handling | 月度楼栋巡检 |
| `inspection_system` | id, inspection_id, system_id, status | 巡检系统项；状态可由异常派生 + 人工覆盖 |
| `finding`（异常） | id, inspection_system_id, desc, type, floor, location, sort_key | 隐患项 |
| `tenant` | id, project_id, name | 承租单位 |
| `tenant_visit` | id, tenant_id, month, date, status, advice, advice_src | 承租单位月检查 |
| `tenant_issue` | id, tenant_visit_id, desc, sort_key | 承租问题项 |
| `person` | id, name | 人员；角色多对多 |
| `ledger_override` | source_key, remark, repairer, close_date | 台账人工字段 |
| `ledger_manual` | id, project_id, building_id, month, system, desc, found_date, … | 无来源的手工/Excel 台账行 |
| `blob` | hash, bytes, mime, w, h, taken_at | 照片/附件内容（哈希=身份） |
| `blob_ref` | owner_type, owner_id, hash, kind, sort_key | 引用；多处引用零拷贝 |
| `template` | id, kind, version, body | 报告模板（版本化） |

**所有名字都是普通列，不参与任何主键/路径**：改名就是 `UPDATE name`。

### 4.2 因果与字段级合并（核心）

```text
Op {
  device_id, seq,            // 每台设备单调递增，日志链 (device_id, seq)
  hlc,                       // 混合逻辑时钟，仅用于展示排序/人类可读时间
  deps,                      // 创建时该设备看到的「各设备最大 seq」向量，即因果依赖
  kind, entity, entity_id,
  patch: { field → value | tombstone | list_op | set_op },
  prev_hash,                 // 本设备上一条 op 的哈希（链式防篡改）
  sig                        // Ed25519
}
```

每个实体字段在投影里带一个**戳**：`(origin_device, origin_seq, hlc)`。

应用规则（对每个字段独立判断）：

1. **因果更晚**：`incoming.deps[stamp.device] >= stamp.seq` → 覆盖，旧值不存档。
2. **并发**（彼此都没看见对方）→ 用 `(hlc, device_id)` 字典序定一个确定赢家；**输家的值写入 `conflict` 收件箱**（含字段、旧值、旧戳、两边设备）。界面出现黄色「冲突」角标，用户可查看、选择或合并；解决本身也是一条 Op。
3. **更早** → 忽略（幂等）。

四种数据形态各自规则：

| 形态 | 规则 |
|---|---|
| 单值字段（文本/数字/日期/状态） | 上述字段级 LWW + 冲突收件箱 |
| 有序列表（照片顺序、问题项、楼栋顺序） | 分数索引 `sort_key`（base62，可无限插值）+ 墓碑；同位置按 `(sort_key, device_id)` 定序 |
| 无序集合（人员库、忽略名单） | OR-Set：add/remove 带戳；remove 只作用于它见过的 add |
| 派生值（状态、统计、台账行、缩略图、搜索索引） | 不存日志、不参与同步，本地重算 |

**为什么不用完整 CRDT 库**：本领域是强关系型查询（按项目/月份/楼栋/系统聚合、导出、台账），文档型 CRDT 的查询/演化/调试成本高于收益；这套「Op + 字段戳 + 向量依赖」是窄而可控的 CRDT 子集，收敛性可用属性测试证明（§13）。

### 4.3 撤销、历史与时间旅行

- **撤销**：UI 撤销栈的每一项是对应 Op 的逆操作，作为**新 Op** 写入并同步；不是本地幽灵状态。并发下遵循同一套 LWW 规则，被覆盖方进冲突收件箱。
- **审计**：op log 永久保留（文本 Op 极小，一次编辑几十字节）。每个字段可回答「谁、什么时候、改了什么」；消防台账的责任追溯是刚需。
- **时间旅行**：按 `hlc` 截断回放 op log 可看任意时刻状态（默认提供「按天快照」加速）；也可以「把某条记录恢复到某时刻」——生成一条新 Op，不破坏因果。
- **崩溃/误删恢复**：删除是墓碑；回收站可恢复；永久删除是独立 Op，同样可审计。

---

## 5 存储层

### 5.1 SQLite 约定

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous  = NORMAL;         -- 数据写 + 提交语义够用；快照/更新等关键点单独 FULL
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA wal_autocheckpoint = 1000;
PRAGMA journal_size_limit = 67108864; -- 64 MB
PRAGMA cache_size = -32768;           -- 32 MB 页缓存上限
PRAGMA trusted_schema = OFF;
PRAGMA application_id = 0x49544D32;   -- "ITM2"，防误开别的库
PRAGMA user_version = <schema 版本>;
```

- **单写线程**：所有写经有界 mpsc channel 送到独占连接，批量事务提交（每批 ≤ 200 Op / 2 MB）；无 `SQLITE_BUSY`，锁序固定。
- **读池**：4 条只读连接；长查询/导出用独立只读连接在一致快照上跑（`BEGIN` 读事务）。
- **迁移**：`migrations/000N.sql` 编译进 exe，`user_version` 严格递增；每步在事务里执行；迁移前自动 `VACUUM INTO backups/pre-migrate.db`；失败回滚并保留旧库，绝不带病启动。
- **WAL 只允许本机磁盘**：检测到数据目录在网络盘/映射盘时明确警告并退化为 `journal_mode=DELETE`（保证正确性优先）。
- **查询**：全部显式 SQL + 预编译；大列表服务端分页（cursor 分页，不用 OFFSET）；FTS5 trigram + 拼音列。

### 5.2 启动与自检

1. 打开库前检查上次是否干净退出（`dirty.flag`）；不干净先 `PRAGMA quick_check`，发现坏页进入恢复流程（§12）。
2. 启动不扫全库；按需查询。
3. 后台空闲时做 `PRAGMA quick_check` + 重建缺失的业务索引/投影；只做一次，记录结果。

### 5.3 备份、恢复与 `.itm` 归档

```text
ITM 归档（.itm，就是 zip）:
  manifest.json     格式版本、app 版本、生成时间、各文件 BLAKE3、行数、设备信息
  itm.db            SQLite 快照（VACUUM INTO，一致状态，非拷贝活库）
  blobs/<hash>      被引用对象（可选：全量/仅新增）
  signature         设备 Ed25519 签名（整包清单）
```

- **导出备份** = `VACUUM INTO tmp/` → 生成 manifest → 流式 zip 写入 `.tmp` → fsync → rename；全程不整包进内存。
- **增量备份**：记录上次备份各设备 op seq 水位，只打包新增 Op 与新增对象。
- **恢复** = 校验签名与每个文件哈希 → 还原 db 与 blobs → 逐条校验引用完整性 → 重建派生层；缺对象可按哈希向对端要。
- **恢复演练**：每周/每次升级后自动在 `tmp/` 里做一次「恢复 → 抽样校验 → 删除」，结果写诊断页。
- 备份目录保留最近 N 份（默认 10），其余按时间清理；**用户数据永不自动删**。

---

## 6 照片与附件（内容寻址对象库）

```
data/
  itm.db
  blobs/ab/cd/<blake3>.bin          # 按哈希分桶；无扩展名，mime 存在库里
  blobs/.thumbs/<blake3>_<参数>.jpg  # 缩略图，参数进名字，可并存/可淘汰
  blobs/.tmp/                       # 写入临时区：写 → fsync → rename
  blobs/.trash/                     # 零引用回收缓冲
```

- **写入**：流式读 → BLAKE3 → 已存在则跳过写盘 → 写 `.tmp` → fsync → rename → 插入 `blob`/`blob_ref`（同一事务）。
- **分块 Merkle**：对象按 1 MB 分块，块哈希构成 Merkle 树；根 = 内容哈希。同步时可请求缺失块、断点续传位图持久化、坏块精确定位重传。
- **缩略图**：参数化 `thumb(hash, w, h, fit|crop, q)`；全局并发 2；单张解码前先读尺寸，超大图用按比例缩放解码（限制解码内存 ≤ 50 MB）；缓存上限 2 GB LRU。
- **引用与 GC**：删除 = 删引用；对象在「零引用 + 宽限 7 天」后由 GC 移入 `.trash` 再延迟删除；回收站里的引用、未完成任务里的引用都算引用。
- **导出/打包**：直接流式读对象；zip 对 JPEG 用 STORE（不二次压缩）；支持按哈希校验导出结果。
- **任意附件**：`blob_ref` 是通用的（`owner_type` + `owner_id` + `kind`），将来加 PDF/录音不用改 schema。

---

## 7 同步（无服务器、P2P、可证明收敛）

### 7.1 身份、配对与传输

- 每台设备首次启动生成 **Ed25519 身份密钥** + **X25519 Noise 静态密钥**；`device_id = BLAKE3(Ed25519 公钥)` 前 16 字节。
- 传输：**Noise XX** 握手（双向认证 + 前向保密），静态公钥用 Ed25519 签名绑定；握手后派生两个方向密钥；帧级 AEAD，nonce 单调，滑动窗口防重放；每 1 GB 或 1 小时 rekey。
- 配对：一端显示 6 位（或 8 位）校验串，另一端确认一致 → 记入 `peer` 表并固定其公钥；之后任何密钥变化都要求重新配对并告警。**没有「同网段自动信任」**。
- 发现：UDP 广播（10 秒一次，仅在做发现时）+ 手动填虚拟 IP（蒲公英/ZeroTier/EasyTier）多地址；不会自动与未知设备配对。
- 服务端只监听同步端口，且必须先完成 Noise 握手才解析任何业务消息；未认证连接只回最小 banner（版本/协议号），不泄露电脑名/IP/文件列表。

### 7.2 复制模型：操作日志推送

```text
连接建立 → 交换 Heads{ device_id → (seq, log_hash) }
         → 对每个 (设备, 缺失区间) 拉取 Op 批（≤500 条/≤1MB）
         → 校验链哈希 + Ed25519 签名 + deps 连续 → 事务应用 → 回 Ack(seq)
         → 对端缺的对象：按块请求 / 推送（流控窗口 8 MB）
```

- **双向全双工**：一条长连接上双方各自推/拉；本地新 Op 生成后 150ms 去抖推送；**没有变更不发送任何数据**（只有 20s 心跳，约几十字节）。
- **任意设备可做中继（数据层面）**：设备保存所有来源的 Op，可以向第三台设备提供缺失 Op——不需要服务器。
- **快照 bootstrap**：新设备请求快照 → 对端 `VACUUM INTO` + 当前 Heads（签名）→ 传库（文本库通常几 MB 内）→ 从快照水位继续拉 Op；照片按需拉取，不预下载。
- **反熵**：每 5 分钟（仅在连接存在且空闲时）交换一次 keyspace 摘要（256 桶哈希）；发现不一致才拉具体区间。平时不扫全盘。
- **背压**：每对端一个有界发送队列（8 MB），满则暂停读/暂停推送，不丢 Op。
- **限制**：单 Op ≤ 256 KB（大文本走分块/附件）；单 blob 默认 ≤ 512 MB；每连接 stream 窗口防止内存爆炸。

### 7.3 收敛保证

- 应用顺序无关（依赖向量 + 确定性 tie-break）、幂等（重复 Op 直接跳过）。
- **本地优先**：所有写入立刻生效，不需要等对端确认；对端离线数月，上线后按 seq 补齐。
- **属性测试是硬门槛**：N=3~5 副本、随机操作/分区/崩溃/恢复/时钟回拨 → 最终完全一致；详见 §13。
- **不可逆操作**：永久删除/清空是独立 Op，同步后在各端生效；误删可从对端回收站或备份恢复（恢复也是 Op）。

### 7.4 协议消息

| 消息 | 方向 | 作用 |
|---|---|---|
| `NoiseHandshake` | 双向 | 认证 + 密钥交换 |
| `Heads` | 双向 | 交换各设备日志水位与链哈希 |
| `OpsBatch` / `OpsAck` | 双向 | 操作批传输与提交回执 |
| `SnapshotReq` / `SnapshotMeta` / `SnapshotChunk` | 双向 | 冷启动快照（复用 blob 分块传输） |
| `BlobWant` / `BlobChunk` / `BlobDone` | 双向 | 内容寻址对象分块传输 + 校验 |
| `DigestReq` / `DigestResp` | 双向 | 反熵：分桶摘要对比 |
| `Ping` / `Pong` | 双向 | 20s 心跳，90s 超时断线 |
| `Bye` | 双向 | 正常关闭 |

---

## 8 台账、报告与导出

### 8.1 台账 = 投影 + 覆盖 + 手工行

- 派生行：`ledger_row` 视图由 `finding` / `tenant_issue` 实时投影；`source_key = 'finding:<uuid>'`，**不存独立 id、不参与同步**。
- 人工字段（备注/维修人员/销号日期）进 `ledger_override`（同步）。
- 无来源的手工/Excel 行进 `ledger_manual`（同步，本身是事实）。
- 源删除由源行墓碑派生显示「源已删除」，不再存标记位。
- 投影重建幂等：任意时刻 `重建` 两次结果逐字节相同（测试保证）。

### 8.2 报告引擎

- 模板 = 版本化实体（`template`），导出时锁定版本；数据 + 模板 + 引擎版本决定输出。
- **DOCX**：流式 OOXML writer 直接写进 zip 条目，不整篇字符串；图片流式从 blob 取缩略图；输出确定性（固定 zip 条目时间戳/元数据），可做 golden 测试。
- **XLSX**：`rust_xlsxwriter` 流式；大表分 sheet 或分页由策略决定。
- **PDF**：内嵌 Typst 编译（纯 Rust、无 Office/WPS 依赖）；字体子集内嵌（思源/Noto CJK OFL）；同样输入字节一致。
- 所有导出：写 `.tmp` → fsync → rename；永不直接写目标路径。

### 8.3 任务引擎（持久化）

```sql
job(id, kind, state, params_json, progress_phase, progress_done, progress_total,
    created_at, started_at, finished_at, error)
```

- 提交立即返回 `job_id`；进度通过同进程事件队列流推（无序列化）；页面关闭不丢任务。
- 取消：阶段边界 + 每 N 条检查；取消后删 `.tmp` 并记 `cancelled`。
- 并发：重任务（导出/备份/恢复/合并）1 个，轻任务（缩略图预热/校验）2 个；队列 FIFO，不互相阻塞读。
- 崩溃后：未完成任务标记 `interrupted` 并在诊断页提示重跑；已完成产物不受影响。

---

## 9 界面与窗口

### 9.1 窗口与界面资源生命周期（对资源影响最大的一刀）

- 启动 = 托盘常驻，**不创建任何窗口、不创建渲染设备**（`ID2D1Factory` 也延迟到首次开窗）。
- 点托盘/快捷方式才创建窗口、Direct2D 设备、字体/布局缓存；关闭窗口 = **销毁**：释放窗口句柄、设备上下文、位图纹理、布局缓存，只保留后端的数据库连接与同步。
- 关闭后内存必须回到托盘水平（≤25 MB）；自动化断言：窗口对象、GPU 设备、纹理数全部归零。
- 单实例：第二实例只做一件事——通知已有实例前置窗口（不请求退出、不抢锁）。

### 9.2 原生界面设计

- **保留式场景图**：控件树常驻，数据变化只标记脏区域；Direct2D 只重绘脏区域，滚动是平移而不是重建。
- **表格**：行/列双向虚拟化；固定行高 + 图片行测量缓存；列宽拖拽持久化；排序/筛选/搜索走 FTS5（输入防抖 120ms）；0 条给「清除筛选」；全键盘导航（方向键/Home/End/PageUp/PageDown）。
- **文字**：DirectWrite 负责排版与字形；中英文混排、数字按数值排序、拼音首字母搜索；字体回退链内置。
- **输入法**：TSF 全文输入通道（微软拼音/搜狗/QQ），IMM32 作老输入法回退；组合态（composition）期间不触发搜索/校验，光标与候选窗位置严格跟随。
- **表单**：schema 驱动的控件生成 + 校验；必填红字；下拉可搜索必须匹配；编辑弹窗居中、焦点陷阱、Esc/遮罩在编辑态不关闭。
- **照片**：粘贴/拖拽落点明确；虚拟化照片墙；缩略图纹理按需上传 GPU、离开视口即释放；大图查看器支持缩放/旋转/原图（WIC 按需解码）。
- **撤销/重做**：会话级命令栈；跨页面统一 Ctrl+Z。
- **设计系统**：墨黑导航 + 冷灰工作区 + 单一消防信号橙（见 ADR-0005），所有颜色/间距/字号走 token；无硬编码色值。
- **无障碍**：每个自绘控件实现 UIA Provider（名称/角色/值/焦点），屏幕阅读器可读；键盘可达。
- **打印**：报告先用 Typst 生成 PDF，再交给系统打印对话框；不依赖 Office。

> 这里唯一的代价不是钱：输入法兼容、无障碍、高 DPI、打印是四个必须逐项验证的深水区（§13 有专项矩阵）。做对了，用户看到的是「原生软件」；做错了，就是「自绘的怪东西」。所以它们不是"以后再说"，是 M1 的准入门槛。

---

## 10 资源预算（写进 CI，超了失败）

| 指标 | 目标 |
|---|---|
| 纯托盘整组内存（无窗口、无渲染设备） | **≤ 25 MB** |
| 窗口打开整组内存（常规页面） | **≤ 70 MB** |
| 窗口打开 + 500 张缩略图浏览 | ≤ 100 MB（纹理有预算、LRU 淘汰） |
| GPU 显存（界面纹理） | ≤ 96 MB，超限即释放远处视口 |
| 关闭窗口后 | 回到 ≤25 MB；窗口/设备/纹理/布局缓存 = 0 |
| 空闲 CPU | **≤ 0.02% 单核** |
| 空闲 60 秒唤醒次数 | 0（除 socket 可读/用户操作） |
| 空闲网络 | 每对端 20s 心跳（约几十字节），无周期拉取 |
| 冷启动到托盘可用 | **≤ 300 ms**；打开窗口首屏 ≤ 200 ms |
| 同步吞吐（千兆局域网） | ≥ 50 MB/s；624 MB 照片首传 < 30s |
| 导出内存 | 与照片数无关，峰值 ≤ 100 MB |
| 缩略图并发 / 单张解码峰值 | 2 / ≤ 40 MB（WIC 降采样解码） |
| 滚动 | 1 万行表格 120Hz，无整表重建、无掉帧 |
| 长时常驻（可选自测，非门槛） | 如需自测跑 `scripts/soak.ps1`：RSS 斜率 < 1%/24h；线程/句柄恒定（用户 2026-12-18 决定不做 72 小时固定长跑） |
| 数据库体积（5 年文本数据） | < 50 MB；WAL ≤ 64 MB 自动截断 |

---

## 11 安全模型

**威胁**：同局域网攻击者、伪造/恶意对端、篡改更新包、本机其他用户读数据、日志泄漏。

| 面 | 设计 |
|---|---|
| 本地服务面 | **没有任何网络服务面**；界面与后端同进程，局域网只开放同步端口 |
| 同步端口 | 仅 Noise XX 握手；认证前不解析业务、不泄露信息 |
| 配对 | 6~8 位 SAS 双端确认 + 公钥固定；换钥必须重新配对 |
| 操作来源 | 每条 Op 带 Ed25519 签名 + 链哈希；中继只能转发不能伪造；可审计 |
| 重放 | Noise nonce 单调 + 每设备 seq 幂等 |
| 静态数据（可选） | SQLCipher + DPAPI 包裹密钥（存 Windows 凭据管理器）；默认关，开启需明确提示「忘记口令无法找回」 |
| 更新 | Ed25519 签名的 manifest（minisign 兼容）+ SHA-256 + Authenticode；分阶段替换 + 健康检查 + 自动回滚 |
| 日志 | 令牌/密钥/配对码绝不入日志；诊断包导出前脱敏 |
| 遥测 | 无；不联网也能完整使用；更新检查是唯一外联且可关 |

---

## 12 故障模型与恢复

| 故障 | 处理 |
|---|---|
| 写入中崩溃/断电 | WAL 恢复；事务要么全有要么全无；半写临时文件启动清理 |
| 数据库损坏 | 启动 `quick_check` 失败 → 备份坏库 → 从最近验证过的 `.itm` 备份或对端快照恢复 → 按 op log 补齐可恢复部分 |
| 磁盘满 | 写入前检查余量；任务失败回滚临时文件；明确提示，不丢已提交数据 |
| 照片文件损坏/缺失 | 打开时按 BLAKE3 校验失败 → 标记损坏 → 向对端按哈希重取；取不到时界面标红而不是崩溃 |
| 时钟错乱/回拨 | HLC 保证逻辑单调；因果关系由 deps 判定，不依赖物理时钟 |
| 对端身份变化/被冒充 | 公钥固定不匹配 → 拒绝并告警，要求重新配对 |
| 更新中断/新版本起不来 | 保留 `.old`，脚本健康检查超时自动回滚；备份升级前数据快照 |
| GPU 设备丢失/驱动重置 | Direct2D 设备重建、纹理重新上传；界面状态不丢 |
| 字体缺失/字体损坏 | 内置字体回退链（思源黑体/宋体 → 系统字体）；排版宽度变化有 golden 测试 |
| 输入法异常（微软拼音/搜狗/QQ） | TSF 全文通道 + IMM32 回退；组合态不丢字、光标不跳；兼容矩阵进 CI |
| 高 DPI 切换/多屏不同缩放 | Per-Monitor V2；切换时重算布局与字号，不糊、不越界 |
| 设备丢失/重装 | `.itm` 备份 + 重新配对从其他设备冷启动（快照 + 增量） |
| 两个设备 ID 冲突（克隆硬盘） | 检测到相同 device_id 同网出现 → 提示「生成新设备身份」，Op 保留但归入新 ID 重新签名链 |
| 同步协议版本不一致 | 握手协商；低版本对端只读/明确提示升级，绝不半兼容 |

---

## 13 测试与验收（证明，不只测试）

| 层 | 方法 | 通过标准 |
|---|---|---|
| 领域逻辑 | proptest：随机操作序列 + 三/五副本 | 收敛、幂等、顺序无关；冲突收件箱无丢失 |
| 同步仿真 | 确定性离散事件仿真器：分区/丢包/延迟/崩溃/时钟漂移 | 所有副本最终一致；无重复/丢失/乱序错误 |
| 存储 | 故障注入：随机点 kill -9 / 坏页 / 磁盘满 | 重启可恢复；`integrity_check` 通过 |
| 协议 | frame fuzz；Noise 会话随机损坏/截断/重放 | 不 panic、不越界、拒绝重放 |
| 安全 | 未配对拉数据、MITM 换钥、伪造 Op 签名、篡改更新包 | 全部被拒；有告警日志 |
| 导出 | golden 测试（DOCX/XLSX/Typst-PDF 字节稳定）；与照片数无关的内存曲线 | 字节一致；内存平 |
| 性能 | criterion 基准 + CI 门槛：查询/渲染/同步/导出 | 退化 >10% 失败 |
| 长跑（可选） | `scripts/soak.ps1` 手动按需跑（默认 72h 参数可改短）；用户 2026-12-18 决定不作为发布门槛 | 如跑：预算表全部达标 |
| 界面 | 原生 UI 自动化（UIA/WinAppDriver）+ 截图像素金标 + 键盘/IME 兼容矩阵 + 120Hz 掉帧检测 | 关键路径全绿；三种输入法不丢字；滚动不掉帧 |
| 渲染 | Direct2D 截图对比（不同 DPI/主题/字体回退） | 像素差异有阈值；设备丢失后重建一致 |
| 可访问性 | UIA 树、焦点陷阱、对比度、屏幕阅读器（NVDA） | 关键页面可读可达 |

---

## 14 从零实施里程碑

| 阶段 | 内容 | 出口标准 |
|---|---|---|
| M1 基座 | workspace、Op/HLC/reducer、SQLite schema、原生窗口与 Direct2D 渲染管线、托盘/窗口开关、输入法/焦点基座 | 属性测试过；托盘 ≤25MB；三种输入法与 UIA 专项通过 |
| M2 主链路 | 项目/楼栋/巡检/照片/承租/台账投影、虚拟表格与表单、导入导出 DOCX/XLSX/PDF(Typst) | 全页面可打开；golden 测试过；内存预算达标 |
| M3 同步 | Noise、配对 SAS、Op 复制、blob 分块、快照 bootstrap、反熵 | 仿真器全绿；真实两台机器收敛；624MB 首传 <30s |
| M4 运维 | 任务引擎、备份/恢复/演练、`.itm` 归档、签名更新 + 回滚、诊断页 | 断网/毁库/更新失败演练通过 |
| M5 硬化 | fuzz、故障注入、性能门禁、安全审计、签名发版（72h soak 已按用户决定不做） | 所有门槛进 CI；可交付 1.0 |

---

## 15 天花板自评（诚实版）

### 15.1 已经是上限的部分

- **界面资源**：原生自绘 + 关窗全释放，托盘 25 MB / 开窗 70 MB 是这套功能集在 Windows 上的实际下限区间；再低只能砍界面或砍功能。
- **进程模型**：同进程直接调用，已经没有可再去掉的 IPC、序列化、端口、令牌。
- **数据层**：SQLite 是「正确性 / 工具链 / 资源」三者的最优点。自研存储能再省几 MB，但会把备份、恢复、查询的可靠性押上去，不划算。
- **同步**：Noise + 事件推送 + 内容寻址，空闲只剩心跳，没有可再省的周期流量。
- **导出**：流式 + 确定性 + Typst，内存与照片数解耦，且不依赖 Office——这台机器上的上限。
- **测试**：收敛性用属性测试和确定性仿真器证明，而不是靠人点。

### 15.2 物理下限（任何设计都绕不过）

- Windows 进程基线、GPU 驱动开销、字体映射（CJK 字体本身 10–20 MB，可在构建期子集化到常用字，再省一截）、照片解码的瞬时内存。
- 心跳：P2P 要知道「对方还活着」，至少几十字节 / 20 秒；零流量等于无法实时发现断线。
- 空闲 CPU 不会精确为 0：系统定时器、网络栈唤醒仍在；0.02% 已是测量噪声级别。

### 15.3 还不是「保证」，是「必须验证」的四件事

1. **输入法**（微软拼音 / 搜狗 / QQ）：组合态、候选窗位置、光标、长文本。做不好，用户第一天就骂。
2. **无障碍（UIA）与全键盘通路**：自绘控件的默认分是 0，必须逐个实现。
3. **高 DPI / 多屏**：Per-Monitor V2，切换缩放不糊、不越界。
4. **打印**：报告 → PDF → 系统打印，边距、分页、字体嵌入要和 Word 交付物对得上。

这四件不是架构问题，是执行问题。文档已把它们放进 M1 准入门槛和测试矩阵：过不了，不许进 M2。

### 15.4 什么情况下这套就不算天花板

- **要跨平台**（macOS / Linux / 手机现场录入）→ 每个平台都要一套原生界面，等于三套。
- **要多用户、角色、权限、审批流** → 现在没有账号体系，需要另加身份与授权模型。
- **数据规模再上一个数量级**（百万级异常、十万张照片在线）→ 索引、分片、同步策略都要重估。
- **要云端协同 / 远程实时** → 违反「无云」边界，那是另一个产品。

**结论：在既定边界内，架构已经是天花板；能不能真的站上去，取决于 15.3 那四件事的执行质量。** 这也是为什么把它们写成准入门槛，而不是「后续优化项」。

---

## 16 明确不做

- 任何网页内核（WebView2/Electron/CEF）、Qt、WinUI、.NET
- 云服务、账号系统、遥测、relay 中继服务器
- 本地 HTTP 服务器（界面同进程直连）
- 通用 CRDT 文档库、ORM
- 把照片塞进数据库
- 依赖本机 Office/WPS 生成 PDF
- 网络盘上跑 WAL
- 「先上线再补测试」：收敛和恢复测试先于功能

---

## 附录 A 关键表（节选）

```sql
-- 日志（事实源，永久保留）
CREATE TABLE op_log(
  device_id TEXT NOT NULL, seq INTEGER NOT NULL,
  hlc INTEGER NOT NULL, deps BLOB NOT NULL,          -- CBOR 向量
  kind TEXT NOT NULL, entity TEXT NOT NULL, entity_id TEXT NOT NULL,
  patch BLOB NOT NULL,                                 -- CBOR
  prev_hash BLOB NOT NULL, sig BLOB NOT NULL,
  PRIMARY KEY(device_id, seq)
) WITHOUT ROWID;
CREATE INDEX ix_op_hlc ON op_log(hlc);

CREATE TABLE device(id TEXT PRIMARY KEY, name TEXT, sign_pub BLOB, noise_pub BLOB, created_hlc INTEGER);
CREATE TABLE peer(device_id TEXT PRIMARY KEY, name TEXT, addrs TEXT, sign_pub BLOB,
                  trusted_at INTEGER, last_seen_hlc INTEGER);
CREATE TABLE peer_head(peer_id TEXT, device_id TEXT, seq INTEGER, log_hash BLOB,
                       PRIMARY KEY(peer_id, device_id));

-- 实体示例（每行带字段戳：稀疏 JSON，仅记与行戳不同的字段）
CREATE TABLE finding(
  id TEXT PRIMARY KEY, inspection_system_id TEXT NOT NULL REFERENCES inspection_system(id),
  desc TEXT NOT NULL DEFAULT '', type TEXT DEFAULT '', floor TEXT DEFAULT '', location TEXT DEFAULT '',
  sort_key TEXT NOT NULL, deleted_hlc INTEGER DEFAULT 0,
  hlc INTEGER NOT NULL, clocks TEXT DEFAULT '{}'
);
CREATE INDEX ix_finding_parent ON finding(inspection_system_id) WHERE deleted_hlc = 0;

-- 冲突收件箱
CREATE TABLE conflict(
  id INTEGER PRIMARY KEY AUTOINCREMENT, entity TEXT, entity_id TEXT, field TEXT,
  winner_value TEXT, loser_value TEXT, loser_stamp TEXT, winner_stamp TEXT,
  created_at INTEGER, resolved_at INTEGER, resolution TEXT
);

-- 对象与引用
CREATE TABLE blob(hash TEXT PRIMARY KEY, bytes INTEGER, mime TEXT, w INTEGER, h INTEGER, taken_at TEXT);
CREATE TABLE blob_ref(owner_type TEXT, owner_id TEXT, hash TEXT REFERENCES blob(hash),
  kind TEXT, sort_key TEXT, deleted_hlc INTEGER DEFAULT 0,
  PRIMARY KEY(owner_type, owner_id, hash, kind));
CREATE INDEX ix_blob_ref_hash ON blob_ref(hash);

-- 台账人工覆盖 / 手工行
CREATE TABLE ledger_override(source_key TEXT PRIMARY KEY, remark TEXT, repairer TEXT, close_date TEXT,
  hlc INTEGER NOT NULL, clocks TEXT DEFAULT '{}', deleted_hlc INTEGER DEFAULT 0);
CREATE TABLE ledger_manual(id TEXT PRIMARY KEY, project_id TEXT, building_id TEXT, month TEXT,
  system TEXT, desc TEXT, found_date TEXT, remark TEXT, repairer TEXT, close_date TEXT,
  sort_key TEXT, hlc INTEGER NOT NULL, clocks TEXT DEFAULT '{}', deleted_hlc INTEGER DEFAULT 0);

CREATE TABLE job(id TEXT PRIMARY KEY, kind TEXT, state TEXT, params TEXT,
  phase TEXT, done INTEGER DEFAULT 0, total INTEGER DEFAULT 0,
  created_at INTEGER, started_at INTEGER, finished_at INTEGER, error TEXT);
```

## 附录 B 关键 ADR

| 问题 | 决定 | 理由 |
|---|---|---|
| 界面用什么？ | **原生自绘（Win32 + Direct2D）** | 不计开发/维护成本时，资源与效率的唯一上限；同时去掉浏览器依赖与整套 WebView2 生命周期 |
| 本地 HTTP / IPC？ | 都不要：同进程直接调用 | 没有端口、没有序列化、没有令牌；攻击面只剩同步端口 |
| 用 egui/Qt/WinUI？ | 不用 | 通用框架仍带大量本产品用不到的抽象、内存与渲染开销；自研只做需要的控件 |
| Direct2D 还是 GDI？ | Direct2D（GPU），GDI 仅作极老机器回退 | 文字质量、高 DPI、滚动性能；显存有预算、可按 LRU 释放 |
| 手写 X25519+AEAD？ | 用 Noise XX | 不自己造密码学；模式经过审计 |
| 用 Automerge/Yjs？ | 不用 | 本领域需要 SQL 查询/聚合/导出；文档 CRDT 的演化与调试成本高；自研窄子集可证明可测 |
| 操作签名？ | 每条 Op 签 Ed25519 | 中继可验证来源；审计不可抵赖；配合链哈希防篡改 |
| 冲突只 LWW？ | LWW + 冲突收件箱 | 永不静默丢数据是这个领域的底线 |
| 字段级还是实体级？ | 字段级 + 因果依赖向量 | 两台设备各改同一条记录的不同字段是高频场景 |
| PDF 引擎？ | 内嵌 Typst | 去掉 Word/WPS 依赖；确定性输出；离线可复现 |
| 事件源还是可变表？ | Op log 事实源 + SQL 投影 | 崩溃恢复、时间旅行、审计、同步一套模型全解决 |
| 删除 op log 吗？ | 不删 | 文本量极小；审计价值远大于存储成本 |
| 异步运行时？ | tokio | 统一 IO/超时/取消；界面消息循环与后端任务解耦 |

## 附录 C 若以后要接现有 v1.x 数据

不属于核心架构：做一个独立的 **离线导入器**（读现有 JSON + 照片目录 → 生成确定性 UUIDv5 → 写 Op + blob），跑完逐字段对账；导入是一次性迁移工具，2.0 核心不为它做任何设计妥协。

---

## 附：这份设计与「2.0 渐进方案」的差别

| 2.0 渐进方案（受现有约束） | 从零设计（无约束） |
|---|---|
| 保留 HTTP JSON API 形状以复用旧测试 | **取消本地 HTTP**，同进程直接调用 |
| 自定 X25519 + HKDF + AEAD | **Noise XX**，Ed25519 身份 + 操作签名 |
| 兼容旧 JSON 导入导出、双写、四里程碑 | 无迁移包袱：Op log + 投影一步到位 |
| HLC 字段级 LWW | HLC + **因果依赖向量** + **冲突收件箱** |
| PDF 仍靠本机 Word/WPS | **内嵌 Typst**，确定性 PDF |
| 沿用 wry/WebView2 自管窗口 | 原生 Win32 + Direct2D 自绘，无网页内核 |
| 台账覆盖表 + 投影 | 同思路，但 schema 从第一天就是 ID 模型 |
| 前端 vanilla 拆模块 | 自研 Rust 原生界面框架，同进程零 IPC，虚拟表格/照片墙 |
