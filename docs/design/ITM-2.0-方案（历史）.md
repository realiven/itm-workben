# 联齐消防工作台 2.0 架构方案（天花板版）

> 2026-12-15 · 基于 v1.5.10 源码（后端 Rust 30043 行）与真实数据快照实测
> 前提：**不考虑改造成本**，只追求「十年不用再动地基」。
> 边界：仍然单 exe、免安装、离线优先、国产办公机（Win10 21H2+）。

---

## 0 一句话结论

**不重写业务，重写内核。**

- 存储：`JSON 文件树` → **SQLite(WAL) + 内容寻址照片库**
- 键：`楼栋名/单位名/项目名` → **稳定 UUID，名字只是可变标签**
- 同步：`文件 diff + 三方基线合并` → **事件日志 + 字段级 LWW（HLC）收敛**
- 冲突：散落在 5952 行里的按功能合并 → **一张声明的字段规则表 + 通用折叠器**
- 台账：独立存储、靠来源键对齐 → **确定性投影 + 人工覆盖表**
- 界面：1.1 万行单文件 → **模块化 + 虚拟列表 + 窗口按需创建/关闭即销毁**
- 传输：明文 TCP + 定时拉取 → **X25519 + ChaCha20-Poly1305 长连接 + 变更推送**
- 资源：靠自律 → **全局内存预算 + 进程树断言 + 72 小时长跑回归**

保留不动：Rust、单 exe、WebView2、现有业务语义、现有 API 形状、现有测试脚本。

---

## 1 实测基线（2026-12-15，本机）

### 1.1 资源（在用版 v1.5.10，窗口打开，刚启动 0.3 小时）

| 项目 | 实测 | 说明 |
|---|---|---|
| 进程组工作集 | **524 MB** | 后端 + 6 个 WebView2 进程 |
| 后端 `itm-workben.exe` | 43.6 MB / 41 线程 | |
| WebView2 进程组 | **480 MB（92%）** | 最大 153 MB 单进程 |
| 空闲 CPU | 0.16%（单核折算，10 秒采样） | 页面停留在一张列表上 |

**结论：这个产品的内存大头是 WebView2，不是 Rust。**
任何「优化后端内存」的方案都只能动到 8%。真正要治的是「窗口生命周期 + 前端渲染预算」。（这也是一份外部评估把 WebView2 判为「不是主要矛盾」时踩的坑——它是按通用经验判断的，没量过这个产品。）

> 口径说明：程序自报的 `memory_snapshot` 只统计后端自身进程（`runtime.rs:228-244`），不含 `msedgewebview2` 子进程；CHANGELOG 里「空闲 11 MB / 页面打开 13 MB」是后端口径，不能代表整组。上表是按父进程链汇总的真实进程树口径。

### 1.2 数据（`.runtime/cache/data` 真实快照）

| 类别 | 体量 | 形态 |
|---|---|---|
| 照片 `photos/` | **539.8 MB / 964 个** | `项目/月份/楼栋/文件名.jpg` + `.thumbs/` |
| 承租照片 `tenant_photos/` | 80.2 MB / 80 个 | 同上 |
| 业务文本 | **约 400 KB** | `projects/*.json`、`records/项目/月份.json`、`ledger/项目.json`、`tenant_*` |
| 重复照片（按大小粗估） | 36 个 / 22.6 MB（4%） | 去重不是主要收益，**完整性和改名安全才是** |

两个致命形状：

1. **月记录以楼栋名为键**：`{"1#公寓": {...}, "新风雨操场": {...}}`。改名楼栋 = 全库数据迁移；资料库、照片目录、台账 `来源键`、报告模板全都要跟着改。现在靠 `rename_tenant_entries` 这类函数逐个补，漏一处就断链。
2. **照片用文件名做引用**：记录里是 `"照片": ["26-10-23 (14).jpg"]`，真实路径靠「项目 + 月份 + 楼栋」拼出来。同名文件放在不同楼栋就是两份互不相干的实体；楼栋一改名，引用和磁盘目录同时失效。

---

## 2 现状判断：哪些是资产，哪些是债

### 2.1 必须保留的资产（重写时不要动）

| 资产 | 价值 |
|---|---|
| 业务语义与数据结构 | 25 个楼栋 × 系统 × 异常 × 照片的台账模型，是行业知识，不是代码 |
| 前端交互规范 | toast / askConfirm / wt* 表格 / 草稿 / 未保存标记 / 粘贴落点，用户已经练熟 |
| 现有测试脚本 | e2e / write / feature / consistency / ledger_sync / docx / ui_static，**2.0 直接当验收套件** |
| 导出与文档生成 | docx 模板、xlsx、pdf、照片包，临时文件 + 原子替换（`docgen.rs:2043`、`docgen.rs:2177`）已经是好做法 |
| 原子写统一入口 | 所有业务 JSON 都走 `write_json_atomic` → 临时文件 + `sync_all` + `rename`（`store.rs:802-839`），且写完已触发 `signal_local_change()`（`:828-830`）——**M0 影子事件就挂在这一个点上** |
| 目录约定 | `data/ outputs/ backups/ downloads/ tmp/ updates/`，不要引入新根目录 |
| 变更门铃 | 本地保存/上传/删除后立刻 `notify` 对端触发同步，1s 轮询 + 400ms 防抖（`sync2.rs:3587-3592`、`sync2.rs:3656-3685`）|
| 前端资源内嵌 | `include_str!`/`include_bytes!` 编进 exe，`Cache-Control: no-cache`（`assets.rs:3-13`、`web.rs:359-368`）|
| 轮询降噪 | 隐藏窗口跳过、JSON 签名去重、polling 路径不进访问日志（`web.rs:43-52`、`app.js:8187-8213`）|
| 冲突留档 | 字段级冲突写 `.sync/conflicts/`，整文件冲突先备份旧副本（`sync2.rs:2576-2591`）|
| 照片包打包 | 逐张 `io::copy` 流式写 zip、`.zip.tmp` + rename、坏图跳过不中断（`photos.rs:181-194`、`photos.rs:342-378`）|
| 启动历史修复带备份 | 修台账重复时先把旧台账备份到 `backups/ledger_repair_<stamp>/`（`main.rs:197-205`）|
| 缩略图原子替换 | 先写 `.thumb-<pid>-<nanos>.jpg` 再 rename（`store.rs:2417-2424`）|
| 工作集整理 | 空闲 15 分钟且无重任务时 `SetProcessWorkingSetSize`（`main.rs:353-378`）|
| 单实例 / 免登录 | `/api/auth/auto`、本机免登录、隔离测试实例，工作流已跑顺 |

### 2.2 结构性债（不是 bug，是地基问题）

| # | 债 | 证据 | 后果 |
|---|---|---|---|
| D1 | 用名字做主键 | 实测 `records/*.json` 键为 `1#公寓`；`projects/亳州学院南湖校区.json` 文件名即项目名 | 改名/合并楼栋要全库连带修；台账 `来源键` 撞车、重复行（已发生过） |
| D2 | 文件 diff 式同步（有三方基线，但不严格收敛） | `sync2.rs:44`、`:78` 三方基线、`:1138` 按字段合并；但文本冲突按「本地在前」拼接（`sync2.rs:1423-1437`）、数组并集保留本地顺序、仍有 mtime 兜底（`sync2.rs:3929`） | 合并逻辑按功能散写；**同一份输入换一边当本地可能得到不同结果**；协议无法演进 |
| D3 | 同步元数据混进业务数据 | 记录/台账里直接有 `_同步时间`、`_字段时间` | 导出、模板、统计都要避开这些字段；迁移时互相污染 |
| D4 | 明文 HTTP + 短连接 | `sync2.rs:4489`/`:4502` tiny_http 明文，客户端裸 `TcpStream`（`:2835`）；每请求新建连接、`Connection: close`（`:3039-3042`）；循环 5s/15s（`:4819`，另有门铃 kick `:3587-3592`） | 局域网可嗅探；空闲轮询；传输每个文件都要重新建连 |
| D5 | 台账独立存储 + 靠字符串键对齐 | `ledger/*.json` 里 `来源键: "fire\|3#公寓\|2026-10\|防烟排烟系统\|an_fire_..."` | 键一错就重复/丢失；历史迁移已踩过 |
| D6 | 照片路径由业务名拼出 | `photos/项目/月份/楼栋/文件.jpg` | 改名即断链；无法去重、无法校验完整性 |
| D7 | 前端单文件 + 全量渲染 | `app.js` 8627 行、`style.css` 2615 行；实测 480 MB WebView2 | 页面越大越慢；内存随页面停留时间涨 |
| D8 | 无长跑断言 | 没有 24h/72h RSS、线程、句柄回归 | 「越跑越涨」只能靠用户报 |
| D9 | 台账每次保存整份读写 | `ledger.rs:47-53` 整份 load、`ledger.rs:185-294` 整读+整写；每次源保存都触发（`ledger.rs:1276-1305`） | 台账随年份线性变慢，且每次都要克隆整个 Value |
| D10 | 导出是全局大锁，不是任务队列 | `store.rs:48`/`:325-328` 一把 `export_lock` 串行化所有导出，还锁住改名/合并/恢复/备份（`api.rs:1113`、`api.rs:2269`）；`xlsx.rs:56`、`ledger_xlsx.rs:54` 直接写最终路径、无 tmp/rename；取消只在部分循环检查（`docgen.rs:1892`、`ledger_docgen.rs:807`），xlsx/pdf 完全没有 | 导出失败留半个文件；点了取消不生效；一个导出卡住整个工作台 |
| D11 | 缩略图两套并发标准 | 内嵌缩略图并发 2（`docgen.rs:96-99`），承租台账缩略图并发 **8**（`store.rs:2352-2376`）；单张解码 40–50 MB（`docgen.rs:1845-1850` 注释） | 与红线「缩略图并发 ≤2」直接矛盾；峰值内存不可控 |
| D12 | 上传整块进内存 + 整张解码 | 请求体 `read_body` 整块进内存（上限 256 MB，`web.rs:370-379`），照片 base64 解码后整张 `load_from_memory` 校验（`api.rs:773-789`、`store.rs:2286-2291`） | 批量粘贴大图时峰值内存=并发数 × 图片大小 |
| D13 | 导出正文整篇拼在内存 | `DocBuilder.body` 整篇 `document.xml` 用 String 拼（`docgen.rs:395-407`），图片 `fs::read` 整张进内存（`docgen.rs:2161-2164`） | 照片越多导出越吃内存，500 张报告是硬上限 |
| D14 | **配对与密钥安全形同虚设** | `/sync2/pair` 无鉴权、不校验双方 key 是否一致、直接把本机 key 返回给调用方（`sync2.rs:4546-4652`）；`/sync2/hello` 未鉴权泄露电脑名/机器 id/版本/IP（`sync2.rs:4527-4545`）；key 由 `SipHash(纳秒+pid)` 生成，非 CSPRNG（`sync2.rs:147-163`）；key 出现在 URL 查询串（`sync2.rs:4363-4369`） | **同一局域网任意实例都能配对成功并拿到本机同步密钥**；弱随机可猜；密钥可能进日志/代理 |
| D15 | 同步传输不流式、不校验 | 下载整块累积进 `Vec<u8>`（`sync2.rs:2934-2987`）；落地后不重算哈希，直接信远端清单（`:4136-4150`）；照片指纹只看 `s{size}`（`:946-959`） | 大文件峰值内存；同尺寸内容替换发现不了；传输损坏发现不了 |
| D16 | 同步调度是单线程串行 | 服务端 `serve_on` 单线程串行处理请求（`sync2.rs:4512-4513`，一个下载阻塞同端口其他请求）；多 peer 串行且一台超时拖住后面（`:4319-4324`）；每次被拉清单都全量扫描 `data/` 并写索引（`:4690-4692`） | 慢 peer 拖全局；每轮双方各扫一次全盘；并发请求互相挡 |
| D17 | 墓碑与清单的长期边界 | 文件墓碑超过 180 天只是不进清单，**不从 `tombstones.json` 物理删除**（`sync2.rs:1098-1101`）；`build_manifest` 改墓碑未持 `tomb_lock`（`:1068-1096`）；清单上限 12 万条、超出按路径截断只报状态（`:1015-1030`） | 墓碑表长期单调涨；并发有丢墓碑窗口；超大目录会静默漏同步 |
| D18 | WebView2 常驻不释放 | 启动即建窗口与 WebView2（`main.rs:316-321`）；关窗只是 `ShowWindow(SW_HIDE)`（`window.rs:337-345`）；托盘模式同样建（`tray.rs:88-96`） | 实测 480 MB 常驻；隐藏后页面定时器、轮询仍在跑 |
| D19 | 第二实例会「杀掉并接管」旧实例 | 取互斥量失败后请求旧实例 `/api/admin/quit`，旧实例等写锁/导出锁（`instance.rs:167-195`、`web.rs:239-240`、`instance.rs:152-153` 超时 180 秒） | 旧实例正在导出时双击图标，会干等几分钟或把导出掐掉；正常行为应是「前置窗口」 |
| D20 | 前端轮询多 + 整页重绘 | 2s/10s/15s/2h 定时器 + 导出 400ms 轮询（`app.js:1269-1271`、`:8187-8204`、`:7845-7854`、`:7132-7141`）；整表重建（`:1318`、`:4804-4828`）；无虚拟列表/分页（`:4721-4723`）；`api()` 180 秒超时（`:1112-1118`） | 大台账 DOM/CPU 峰值；导出超 3 分钟界面先报错而服务端还在跑 |
| D21 | 更新无签名、无回滚 | 只有 SHA256 digest + zip 头/大小（`updater.rs:492-569`）；无 Authenticode；覆盖成功后新 exe 起不来没有恢复路径（`:967-1013`）；脚本按进程名 `itm-workben` 等退出（`:957-961`） | 镜像/发布链被篡改无法识别；更新失败只能手工救 |
| D22 | 空闲仍有唤醒 | 1 秒通知线程（`sync2.rs:3654-3685`）；同步循环 5s/15s 且每轮 `create_dir_all`+读配置（`sync2.rs:355-377`、`:4793-4819`）；UDP 广播 10 秒（`netdirect.rs:519-542`）；每 5–10 分钟 `ipconfig`/PowerShell（`netdirect.rs:70-90`、`:228-263`）；5 分钟内存守护（`main.rs:359-395`） | 空闲 CPU 0.16%、磁盘周期性扫描、磁盘/电池不友好 |
| D23 | 损坏文件处理不一致 | `save_project`/`save_tenant_base` 拒绝覆盖损坏文件（`store.rs:1048-1057`、`:1517-1526`），但 `save_record`/`save_tenant_record` 把解析失败当作无旧值直接覆盖（`:2057-2059`、`:1602-1604`） | 记录文件一旦损坏，下一次保存静默吞掉原内容；与项目文件策略相反 |
| D24 | 写钩子有漏点 | 原子写统一触发 `signal_local_change`（`store.rs:828-830`），但 `delete_project`（`:1181`）、`restore_trash_entry`（`:1481`）、`cleanup_test_residue`（`:1271-1273`）不触发；`/api/tenant/photo/upload` 未取 `lock_writes`（`api.rs:1498-1602`） | 删除/恢复不能立刻同步给对端；并发写有窗口 |
| D25 | 迁移失败不阻断、判定偏松 | 单文件失败只记 skipped 照样前进（`schema.rs:166-188`）；`has_business_data` 只看 4 个目录，只有照片的旧数据会被当「全新安装」盖版本（`schema.rs:63-72`） | 迁移可能半成功且无人察觉；版本号可能被误写 |
| D26 | 服务端无分页、全量读取 | `/api/records/overview` 遍历所有月份（`api.rs:397-456`）；`/api/merge` 先把所有月份读进内存（`:3306-3311`）；台账一次返回全部行（`:1749-1755`）；请求体上限 64MiB 但报错写 256MB（`web.rs:37-41`、`:377`） | 数据量涨后接口延迟/内存线性涨；且没有任何页面/记录的内存缓存，每次请求重新读盘 |

> 判断原则：**D1、D2、D5、D6 是同一件事的四个面——「用名字和文件当身份」。** 只换存储（JSON→SQLite）而不换身份，等于把债带进新库。

---

## 3 目标架构

```
┌─────────────────────────────────────────────────────────────┐
│ 界面层  WebView2（按需创建 / 关闭即销毁）                      │
│   ES 模块 + 虚拟列表 + 增量渲染；SSE 事件驱动；设计令牌不变     │
├─────────────────────────────────────────────────────────────┤
│ 接口层  HTTP JSON API（形状与 1.5 兼容） + SSE /api/events    │
│   单实例 / 端口 / 认证 / 导出进度 / 诊断 /api/diag            │
├─────────────────────────────────────────────────────────────┤
│ 领域层  纯函数：命令 → 变更集(events)；投影 → 视图             │
│   无 IO、无全局状态、可单测、可属性测试                        │
├─────────────────────────────────────────────────────────────┤
│ 折叠层  reducer(events) → 实体状态（幂等、可交换、确定性）      │
│   字段级 LWW(HLC) + 有序集合 + OR-Set + 墓碑                  │
├─────────────────────────────────────────────────────────────┤
│ 存储层  SQLite WAL（单写线程 + 读连接池）+ 内容寻址照片库       │
│   派生层：搜索索引 / 台账投影 / 缩略图 / 统计，全部可重建        │
├─────────────────────────────────────────────────────────────┤
│ 同步层  长连接 + 帧协议 + X25519/SAS + AEAD + 增量/快照/续传    │
│   每对端一线程；心跳 20s；无变更不发包                        │
├─────────────────────────────────────────────────────────────┤
│ 运维层  备份(VACUUM INTO) / 恢复 / 回收站 / 更新签名 / 日志降噪 │
└─────────────────────────────────────────────────────────────┘
```

三条硬规则，后面所有设计都从它推出来：

1. **身份与名字分离。** 每个实体有 UUID，名字可改任意次，改名只改一个字段。
2. **状态可从事件重建，派生可从状态重建。** SQLite 是事实源；搜索、台账、缩略图、统计都是投影，坏了就重建，不参与同步。
3. **同步只传「意图」，不传「文件」。** 传输的是带逻辑时钟的字段变更和内容哈希，不是 JSON 字节。

---

## 4 数据模型

### 4.1 实体与 ID

| 实体 | 主键 | 名字字段 | 备注 |
|---|---|---|---|
| 项目 | `project.id` (UUIDv7) | `name` | 唯一约束在 name（同机不可重名），但改名不换 id |
| 楼栋 | `building.id` | `name` + `sort_key` | 归属 project；`ignored` 是标记不是删除 |
| 系统 | `system.id` | `name` | 全局字典（消火栓 / 防烟排烟 / 应急照明…），不是每项目一份 |
| 巡检记录 | `inspection.id` | — | `(project_id, building_id, month)` 唯一 |
| 巡检系统 | `inspection_system.id` | — | `(inspection_id, system_id)` 唯一；`status` 是派生+可覆盖 |
| 异常项 | `anomaly.id` | `desc` | 归属 inspection_system；照片通过 `photo_ref` |
| 承租单位 | `tenant.id` | `name` | 归属 project |
| 承租走访 | `tenant_visit.id` | — | `(tenant_id, month)` 唯一 |
| 承租问题 | `tenant_issue.id` | `desc` | 归属 tenant_visit |
| 人员 | `person.id` | `name` | 角色多对多 |
| 照片对象 | `photo_object.sha256` | — | 内容即身份 |
| 台账行 | `ledger_override.source_key` | — | 投影 + 覆盖 |

**迁移期 ID 必须确定**：`uuid5(NAMESPACE, "building:<project>:<name>")`，这样重复导入幂等，改名只更新 `name`。

### 4.2 逻辑时钟（HLC）

每条变更带 `hlc = (物理毫秒 48bit, 计数 16bit, device_id)`：

- 本地写：`hlc = max(now_ms, last_ms)`；同毫秒 `counter+1`
- 收到远端：`hlc = max(local, remote)+1`，保证「看到之后又改」一定更大
- **不用文件 mtime**：拷贝、恢复、时区、系统时间被改都会让 mtime 失真（现有代码里 `sync2.rs:956` 已经遇到过「从对方下载后本机 mtime 变成现在」的坑）
- 偏差 > 5 分钟在诊断页告警，但不阻断（HLC 逻辑单调，天然抗漂移）

### 4.3 冲突规则（声明式，全库只有这四种）

| 数据形态 | 类型 | 收敛规则 |
|---|---|---|
| 单值字段（日期、结论、备注、数量） | LWW-Register | HLC 大的赢；HLC 完全相同则 `device_id` 字典序大的赢 |
| 有序列表（照片顺序、问题项、楼栋顺序） | 有序集合 + 墓碑 | 分数索引 `sort_key`（base62，可在任意两值间插入）；同位置按 `(sort_key, device_id)` 定序 |
| 无序集合（人员库、忽略楼栋） | OR-Set | add/remove 各带 HLC；remove 只作用于它「看见过」的 add |
| 派生值（状态、统计、台账、缩略图、搜索索引） | 不参与同步 | 本地重算，永远不作为事实写入 |

**字段级而不是行级**，但存储上不搞 EAV：

- 行上放 `hlc`（整行最后一次写入）
- 行上放 `clocks TEXT`（稀疏 JSON：只记录「和行 hlc 不一致」的字段）——绝大多数行是空的
- 只改备注这类单字段操作，只更新该字段和 `clocks` 里的一项

这样既保住「按字段合并」的现有正确行为（`sync2.rs:1138` 已经在做，但写法是每个功能一套），又让查询走正常索引。

### 4.4 墓碑与回收站

- 删除 = 写 `deleted_hlc`，不物理删；列表默认过滤
- 回收站 = 查 `deleted_hlc != 0`；恢复 = 清空并按 HLC 记一次「复活」
- GC 条件：**所有已知对端**的 `last_sync_hlc` 都晚于「删除时间 + 400 天」才清理（现在 180 天，多设备可能几个月不开机，400 天更稳）
- 多设备中继自动成立：墓碑是状态，不是消息。第三台设备从任意一台同步到的是完整状态，不存在「旧墓碑还在路上」的问题——这正是文件模型下最容易出错、需要 `revived` 窗口补丁的地方

### 4.5 几个高风险操作，在 2.0 里变成什么样

| 操作 | 现在（连带修改，靠函数逐个补） | 2.0 |
|---|---|---|
| 改名楼栋 | 改记录 key、移照片目录、改台账 `楼宇名称/来源键`、报告模板里的楼栋名（`ledger.rs:1423-1478`） | 改 `building.name` 一个字段；照片引用、台账投影、统计自动跟随 |
| 合并楼栋 | 搬记录/照片 + 调 `merge_building_entries` 重绑台账来源行，全程持写锁+导出锁（`api.rs:2266-2278`） | 一次事务：源楼栋下 `inspection.building_id` 指向目标 + 源楼栋写 `deleted_hlc`；台账按源实体 id 派生，不丢行 |
| 项目改名 | 移 `projects/`、`records/`、`ledger/` 目录并写旧路径墓碑（`store.rs:1933-1975`） | 改 `project.name` 一行；路径不再承载身份 |
| 承租单位改名 | `rename_tenant_entries` + 逐月重新 `sync_tenant_saved` 绑定（`api.rs:1116-1135`） | 改 `tenant.name` 一行 |
| 删除源记录 | 台账标 `源已删除=true`（`ledger.rs:2366-2414`） | 源记 `deleted_hlc`，投影自动显示「源已删除」 |
| 回收站恢复 | 清墓碑 + 记一次复活（`sync2.rs:687-704`） | 清 `deleted_hlc` 并记新 HLC |

同一套机制也解释了为什么必须「先立 ID、再换存储」：如果先把 JSON 原样搬进 SQLite、键还是名字，上表左列的所有连带修改逻辑一个都省不掉。

---

## 5 存储层

### 5.1 选型与参数

- `rusqlite` + **bundled SQLite**（编译进 exe，不依赖 `winsqlite3.dll`，版本可控）
- 单库 `data/itm.db`，照片不进库（543 MB 放进 SQLite 只会让 WAL 膨胀、备份变慢）

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous  = NORMAL;   -- 数据安全够用；关键操作单独开 FULL
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA wal_autocheckpoint = 1000;
PRAGMA journal_size_limit = 67108864;  -- WAL 上限 64MB
PRAGMA cache_size = -32768;            -- 32MB 页缓存，写死上限
PRAGMA temp_store = MEMORY;            -- 只在导出临时排序用，且有小库上限
```

- **单写线程**：所有写走一个 channel 到独占连接，一个事务里批量提交（人类操作节奏，吞吐不是瓶颈；换来零 `SQLITE_BUSY` 和可预测的锁序）
- **读连接池**：WAL 下并发读不阻塞写；池大小 = `min(4, CPU)`，长导出用独立只读连接读快照
- 不用 ORM，全部显式 SQL + 预编译语句；SQL 与表结构放 `src/store/schema/*.sql`，随二进制编译

### 5.2 表结构（节选，完整见附录 A）

```sql
CREATE TABLE project(
  id TEXT PRIMARY KEY, name TEXT NOT NULL,
  tech_lead TEXT DEFAULT '', maint_unit TEXT DEFAULT '', maint_people TEXT DEFAULT '',
  hlc INTEGER NOT NULL, clocks TEXT DEFAULT '{}',
  deleted_hlc INTEGER DEFAULT 0
);
CREATE UNIQUE INDEX ux_project_name ON project(name) WHERE deleted_hlc = 0;

CREATE TABLE building(
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES project(id),
  name TEXT NOT NULL, sort_key TEXT NOT NULL, ignored INTEGER DEFAULT 0,
  hlc INTEGER NOT NULL, clocks TEXT DEFAULT '{}', deleted_hlc INTEGER DEFAULT 0
);
CREATE UNIQUE INDEX ux_building_name ON building(project_id, name) WHERE deleted_hlc = 0;

-- 异常项：照片不存文件名，存引用
CREATE TABLE photo_ref(
  owner_type TEXT NOT NULL,      -- 'anomaly' | 'tenant_visit' | 'inspection'
  owner_id TEXT NOT NULL,
  object_sha TEXT NOT NULL REFERENCES photo_object(sha),
  sort_key TEXT NOT NULL,
  hlc INTEGER NOT NULL, deleted_hlc INTEGER DEFAULT 0,
  PRIMARY KEY(owner_type, owner_id, object_sha)
);
```

索引策略：`(project_id, month)`、`(building_id, month)`、`(deleted_hlc)` 部分索引、搜索用 FTS5。

### 5.3 备份与恢复

- 备份 = `VACUUM INTO 'backups/xxx.db'` + 照片对象清单（被引用 sha 列表）+ manifest.json（版本、sha256、行数）
- 恢复 = 校验 manifest → 还原 db → 缺的对象按 sha 从备份包补齐 → 重建投影 → 全量哈希对账
- 增量备份 = 记录 `event.seq` 水位，只打包新增事件与新增对象（可选，P2）
- **不拷贝活库文件**（WAL 下拷 `.db` 会得到不一致快照，这是最容易埋的雷）

---

## 6 照片对象库

```
data/
  itm.db
  objects/<sha[0:2]>/<sha>.jpg        # 原图，内容寻址，文件名与业务无关
  objects/.thumbs/<sha>_w450c34v4.jpg  # 缩略图（参数进文件名，升级可共存）
  objects/.tmp/                        # 写入临时区，fsync 后 rename
```

流程：

1. 粘贴/导入 → **流式**算 sha256（不整图进内存）→ 已存在则不写盘，只加引用
2. 写入 `.tmp` → `fsync` → `rename` 到目标（原子）
3. 插入 `photo_object`（若新） + `photo_ref`
4. 删除 = 删引用；对象在「零引用满 7 天」后被夜间 GC，回收站里的引用保留对象
5. 缩略图**只保留一条管线**：现在有三套各自为政的实现——浏览器 3:4（`store.rs:2318-2350`）、内嵌 450 3:4（`docgen.rs:1913-1934`）、承租 fit2400 不裁剪（`store.rs:2352-2376`），缓存命名、裁剪规则、并发（2 vs 8）全不一样。2.0 统一成 `thumb(sha, 目标尺寸, 裁剪|适配, 质量)` 一个函数 + 一张表：
   - 全局并发 **2**（把 `store.rs:2352` 的 8 降到红线值，红线不是建议）
   - 解码一次出多尺寸；EXIF 只读一次；单张解码上限 50 MB，超大图走分块/降采样
   - 缓存键 = `sha + 参数`，参数升级自动换名，旧缓存淘汰
   - 磁盘 LRU 上限 2 GB
6. 导出/打包：直接流式读对象，zip 用 **STORE（不压缩）**——JPEG 再压缩只是烧 CPU 不省空间
7. 备份包里的照片 = 被引用对象集合；恢复时逐个校验 sha，坏一个只重传一个

**收益**：改名/合并楼栋/移动月份 = 改一行 `photo_ref`；同一张图多处引用只存一份；传输天然可断点、可校验；导出前后哈希可验证。

---

## 7 同步协议

### 7.1 传输与握手

- TCP，`[u32 长度][u8 帧类型][AEAD 密文]`，帧上限 1 MB；控制帧与数据帧同连接
- 握手：`ClientHello{ver, device_id, eph_pub}` → `ServerHello{ver, device_id, eph_pub, salt}`
- 共享密钥 `X25519(eph)` → `HKDF` 出 `c2s` / `s2c` 两把会话密钥
- **配对码只用于 SAS 校验，绝不参与派生密钥**：两端从握手随机数算出 6 位校验串，首次配对时用户确认一致；之后按 `device_id` 固定公钥（TOFU）。公钥变了必须重新配对并告警
- 每帧独立 nonce（方向内单调计数）+ 滑动重放窗口；每传 1 GB 或 1 小时重新握手（前向保密）
- 旧版本对端：握手协商降级到 v1 文件同步，界面明确提示「对方版本旧，建议一起升级」

> 这一条是外部评估里唯一会出安全事故的地方：短连接码直接派生密钥 = 静态密钥，抓一次握手包就能离线爆破。必须用临时密钥交换 + 短码校验。

### 7.2 数据同步

```text
Hello{last_seq_in}  →  对端从 seq+1 开始按批推事件（≤500 条 / ≤1MB）
PushAck{seq}        →  落库并提交后才回执；回执是唯一的进度事实
Need{sha[]}         →  对端缺的对象，按 256KB 分块回 BlobChunk
Bye / Ping(20s)     →  超时 90s 断线，指数退避 + 抖动重连
```

- 双向对称：一条连接上两个方向各推各的，不需要「谁拉谁」
- 上线先交换 `last_seq`，没有新事件就一个字节都不发（替换现在的 5s/15s 轮询；现有门铃 kick 的语义保留为「本地变更立即触发推送」）
- 首次配对/新设备：请求 `Snapshot`，对端 `VACUUM INTO` 出一个几十 KB~几 MB 的库文件按 blob 传（文本数据极小），之后从快照的 `seq` 增量续上；照片按需拉取，不预下载
- 大文件：分块 + 每连接续传位图 + `.part` 落盘；结束校验 sha256，不符丢弃重传（不做「差一点也算成功」）
- 每对端一个线程 + 一个有界发送队列（8 MB）；队列满则反压（暂停读事件），不丢事件

### 7.3 收敛保证

- `apply(event)` 幂等（重复应用结果不变）且可交换（顺序无关），由 HLC 全序保证
- **属性测试**：3~5 个副本 × 随机操作序列（含改名、合并楼栋、并发删/恢复、时钟回拨）→ 所有副本最终字节级一致
- 这是 2.0 最重要的不变量。测试挂了就是地基裂了，不允许「先合并上再说」

---

### 7.4 一并关闭的现有安全缺口

| 现状 | 2.0 |
|---|---|
| `/sync2/pair` 不鉴权、不验 key、返回本机 key（D14） | 配对必须在加密通道内完成；**双端显示同一 6 位 SAS，用户点确认**才登记；单方无法完成配对 |
| `/sync2/hello` 未鉴权泄露信息 | 未认证只回 `{app, ver}` 最小信息；其余字段握手后给 |
| key 用 SipHash 生成 | `getrandom` 生成 256-bit；连接码只是 SAS 的短校验串，不派生密钥 |
| key 出现在 URL | 只放在加密会话内，日志一律脱敏 |
| 下载不校哈希、照片指纹只看 size | 一律 sha256 校验；不符丢弃重传 |
| 未设置上限的 HTTP 请求体（`/sync2/pair` POST 等） | 所有请求体先验长度上限，超限直接拒绝 |
| 单线程服务 + 无超时上限 | 每连接独立会话线程/任务 + 总时长上限；慢 peer 不拖其他 peer |

---

## 8 台账与报表：改成投影

现在台账是独立文件 + `来源键` 字符串对齐（`ledger/*.json`）：既有从源记录单向派生的行，也有只在台账里存在的手工/Excel 行（`ledger.rs:7-11`、`ledger.rs:2209-2225`）。历史迁移因为旧 `来源ID` 是内容哈希（`legacy_<16hex>`，`ledger.rs:1044-1066`）出过重复/缺失，新数据已改成时间序号 ID。2.0 把「派生」和「事实」拆开：

```sql
CREATE TABLE ledger_override(          -- 有来源行的 3 个人工字段（同步）
  source_key TEXT PRIMARY KEY,         -- 'anomaly:<uuid>' / 'tenant_issue:<uuid>'
  remark TEXT, repairer TEXT, close_date TEXT,
  hlc INTEGER NOT NULL, clocks TEXT DEFAULT '{}', deleted_hlc INTEGER DEFAULT 0
);
CREATE TABLE ledger_manual(            -- 无来源的手工/Excel 行（本身是事实，同步）
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
  building_id TEXT, month TEXT, system TEXT, desc TEXT, found_date TEXT,
  remark TEXT, repairer TEXT, close_date TEXT,
  sort_key TEXT NOT NULL, hlc INTEGER NOT NULL, clocks TEXT DEFAULT '{}', deleted_hlc INTEGER DEFAULT 0
);
CREATE VIEW ledger_row AS
  SELECT 'anomaly:'||a.id AS source_key, 'fire' AS kind, ... FROM anomaly a ...
  UNION ALL
  SELECT 'tenant_issue:'||t.id, 'tenant' AS kind, ... FROM tenant_issue t ...
  UNION ALL
  SELECT 'manual:'||m.id, 'manual' AS kind, ... FROM ledger_manual m;
```

- 派生行 **不存、不传**，每次查询现算（400 KB 文本量级，毫秒级；量大了再物化）；`源已删除` 由源行的 `deleted_hlc` 派生，不再单独存标记位
- 需要同步的只有「`ledger_override` 的 3 个字段」和「`ledger_manual` 行」；手工行也可以由 Excel 批量导入，导入是增量事实，不是覆盖台账
- **派生行 id 即来源实体 id**，不再存在一套独立的 `lg_...` 台账 id；旧 `lg_` 只留在迁移映射表里
- 一次性迁移：旧台账按 `来源ID`（含 `legacy_<hash>`）匹配回实体；匹配不上的进「待人工确认」清单，**不自动合并**（宁可让人看，不悄悄改数据）

### 8.1 为什么台账能这样改

- 现在每次保存源记录，都会「整份 `ledger/<项目>.json` 读进来 → 克隆整个 Value → 整份写回去」（`ledger.rs:47-53`、`ledger.rs:185-294`）。台账一年就是几千行，这个成本随年份线性涨，还和同步层抢锁
- 改成投影后，保存源记录只写源表；台账查询是 `VIEW`；唯一写的是 `ledger_override` 的 3 个字段与 `ledger_manual` 行
- 历史修复逻辑（`main.rs:187-205` 的 `repair_records_from_ledger` 和来源 ID 修复）在 2.0 里**不再是启动补丁**：投影每次现算，不存在「需要修的历史」

### 8.2 导出与重任务：统一任务引擎

现在所有导出共用一把全局大锁（`store.rs:48`），HTTP 请求同步等结果；`xlsx.rs:56` 和 `ledger_xlsx.rs:54` 直接往最终路径写。2.0 改成：

| 现状 | 2.0 |
|---|---|
| 全局 `export_lock` 串行一切 | `jobs` 队列 + 工作线程池：**重任务并发 1，轻任务 2**；提交立即返回 `job_id` |
| 锁同时挡住改名/合并/恢复/备份 | 只有「写路径的短临界区」加锁；长任务靠「文件独占声明」排队，不阻塞读 |
| 部分任务写最终路径 | **一律** `.tmp` → `fsync` → `rename`（xlsx 两个实现必须补，`xlsx.rs:56`、`ledger_xlsx.rs:54`）|
| 取消只在缩略图循环里查 | 每个阶段边界 + 每 N 条检查一次；取消 → 删 tmp → 状态 `cancelled` |
| 进度 5/20/28/32/66… 硬编码 | 统一 `{phase, done, total, detail}`，SSE 推；页面不可见就停推 |
| docx 整篇 XML 在内存拼 | XML writer 直接流式写进 zip 条目，图片 `io::copy` 流式；内存与照片数解耦 |
| 导入 Excel 整块进内存、256 MB 上限 | 上传落 `tmp/` 再流式解析 zip 成员，单成员设上限，超限报错而不是 OOM |

PDF 现在靠写 PowerShell 脚本调本机 Word/WPS 转换（`pdf.rs:52-76`），这条链在 2.0 保留但改成异步任务：超时、失败、被安全软件拦截都要有明确状态，不能只报「文件不存在」。

---

## 9 前端与窗口生命周期

### 9.1 窗口（对 524 MB 这个数字最直接的药）

- 启动默认**托盘常驻，不创建 WebView2**（把现在 `--no-browser` 的语义变成默认；`--no-window`/`--no-browser`/`--no-tray` 的测试语义保持不变）
- 点托盘/快捷方式才创建窗口；关闭窗口 = **销毁**（`CloseWebView` + 等进程退出），不是隐藏。现在是启动即建（`main.rs:316-321`）、关窗只是 `ShowWindow(SW_HIDE)`（`window.rs:337-345`）
- 记住窗口位置/大小/最后页面，下次恢复
- 自动化断言：关闭窗口后，**属于本进程树的 `msedgewebview2` 数量必须为 0**；纯托盘启动后也必须是 0

### 9.2 前端重构（规范不变，实现换）

- `app.js` 拆成 ES 模块：`api/` `store/` `pages/` `components/wt-table` `components/modal` `components/photo-wall`，构建期用 esbuild 打成单个内嵌资源（仍无运行时依赖）
- 单一状态容器 + 订阅渲染；列表用 **keyed 增量更新**，不再整段 `innerHTML`（现在是整表重建，`app.js:1318`、`app.js:4804-4828`）
- 长任务提交即返回 `job_id`，不再让 `fetch` 等 180 秒超时（`app.js:1112-1118`，现在导出超 3 分钟界面先报错而服务端还在跑）
- 表格虚拟滚动（固定行高 + 视口缓冲）；台账列多再做列虚拟化
- 照片墙用 `IntersectionObserver` + `loading=lazy` + `decoding=async`，离开视口即释放
- 前后端：`/api/events`（SSE）+ 前端 16ms 合并渲染；页面隐藏断开；轮询只做 1 次兜底
- 现有交互规范原样保留：`toast`、`askConfirm`、`wt*` 表格、草稿、未保存标记、粘贴落点、弹窗居中

### 9.3 资源预算（写进 CI，超了算失败）

| 指标 | 目标 | 当前 |
|---|---|---|
| 后端 RSS（空闲） | ≤ 60 MB | 43.6 MB（还行，但不能涨） |
| 后端 RSS（打开最大项目） | ≤ 120 MB | 未测 |
| WebView2 组（窗口打开） | ≤ 250 MB | 480 MB |
| 整组（窗口打开） | ≤ 320 MB | 524 MB |
| 整组（托盘常驻） | ≤ 70 MB | 未实现（现在是隐藏窗口，仍占 480 MB） |
| 空闲 CPU | ≤ 0.05% 单核 | 0.16% |
| 空闲网络 | ≤ 1 KB/分钟/对端 | 定时轮询 |
| 72 小时 RSS 斜率 | < 1%/24h，线程/句柄恒定 | 无此测试 |

---

## 10 安全与运维

- **单实例**：沿用现有命名互斥量（键 = 程序目录哈希，`instance.rs:56-83`，测试隔离已验证），并额外校验 data 目录一致。**第二实例的行为改成「把已有窗口前置」**，不再请求旧实例退出（现在会等写锁/导出锁最多 180 秒，`instance.rs:152-153`）；只有用户点「重启」才走退出路径。`.instance.json` 里的 token 改用 CSPRNG（现在是 FNV，`store.rs:66-81`）
- **端口**：保留 8501–8600 探测逻辑，记录实际端口到 `instance.json`（现状已可用，只补「被占时不要弹框吓人」）
- **更新**：manifest 用 Ed25519 签名（现在只有 SHA256 digest + zip 头，`updater.rs:492-569`）；替换走「写入 `updates/` → 校验 → 备份 `.old` → 原子换名 → 新进程 15 秒内写健康标记 → 否则脚本回滚 `.old`」（现在没有回滚，`updater.rs:967-1013`）；脚本按 PID 等旧进程，不按进程名 `itm-workben`（`:957-961`）；发布件加 Authenticode（消除 SmartScreen 提示）
- **日志**：结构化；默认不写空闲 INFO；相同错误 10 分钟内去重；令牌/配对码一律脱敏；按天轮转保留 90 天 + 单日上限 10 MB（现在只有按天，无大小上限，`api.rs:3658-3679`）；备份包排除 `data/logs`（现在会打进去，`web.rs:679-685`）
- **诊断页** `/api/diag`：RSS、线程、句柄、队列深度、同步水位差、库/WAL 大小、投影重建耗时——**让「越跑越涨」可自证，不必等用户报**
- **本地数据**：默认不加密（办公机，加了要密码反而伤体验）；如选配 SQLCipher，作为独立开关，不改变默认路径

---

## 11 迁移：四个里程碑，每步可回滚

> 3 万行业务代码不允许「一次性切完」。但也不是四份代码并存——每一步只增加一层，前一层随时可退。

### M0 影子事件（v1.6）
- 所有写路径已经收敛到 `write_json_atomic`（`store.rs:802-839`），emit 就挂在这一个点 + 照片字节写入处；同时补齐 D24 三处漏掉的 `signal_local_change`
- 旁路写 `events.jsonl`（旧行 → 新行 + HLC + device_id），**行为和存储都不变**
- 每晚离线折叠一遍事件，和真实 JSON 做逐字段对账；不一致就修 emit，不碰业务
- 先把 D23 的「记录文件损坏被覆盖」改成与项目文件一致（拒绝覆盖 + 备份坏文件），否则对账永远追不上
- 产出：事件覆盖率 100%、对账差异 0

### M1 双写（v1.7）
- SQLite 影子库 + 导入器（JSON → 表），读仍然走 JSON
- 每次保存同时写库；每日对账：行数、字段哈希、台账投影结果
- 回滚 = 删掉 `itm.db`，无副作用

### M2 切换读（v2.0-beta）
- 读走 SQLite；启动迁移带 `VACUUM INTO` 备份；迁移前后**规范化 dump 的 sha256 必须一致**
- 保留「导出为 1.x 格式」一键导出，旧 exe 可直接打开（这是唯一的回滚路径，必须真跑通）
- 台账投影重建两次结果必须完全相同（幂等）

### M3 同步 v2（v2.0）
- 协议版本协商；v1 对端走「文件桥」（按需导出 JSON 快照），全端升级后关闭桥
- 完成后才能删掉 `sync2.rs` 里的旧合并代码（**这是唯一允许删除旧代码的时点**）

### M4 前端与窗口（v2.1）
- 窗口生命周期先行（收益最大、风险最低），再拆模块、上虚拟列表

每步的验收都复用现有脚本：`e2e_test.js`、`write_test.js`、`feature_test.js`、`consistency_test.js`、`ledger_sync_e2e_test.js`、`docx_consistency_test.js`、`ui_static_test.js`。**API 形状保持兼容，这些脚本就是 2.0 的回归网。**

---

## 12 测试与验收

| 层 | 方法 | 通过标准 |
|---|---|---|
| 收敛 | 属性测试（proptest）：N 副本 × 随机操作 × 时钟回拨 | 所有副本最终一致；重放幂等 |
| 折叠 | 模型测试：内存折叠 vs SQLite 实际 | 全字段相等 |
| 崩溃 | 故障注入：在 10 个写入点 `kill` | 重启后库可打开、无半条记录、投影自动重建 |
| 迁移 | 随机/残缺/超大/旧版本 JSON 输入 | 不丢字段、不静默改数据、可回滚 |
| 协议 | 帧解析 fuzz + 新旧互操作 | 不 panic、不卡死、降级正确 |
| 安全 | 未配对设备拉清单/文件/配对；重放握手包；key 是否出现在日志/URL；密钥强度 | 全部被拒；日志/URL 无明文 key；配对必须双端确认 |
| 同步 | 断网/半包/换 IP/时钟漂移/两机同时改名 | 自动恢复，最终一致 |
| 性能 | 50 楼栋 × 24 月 × 3000 照片；同步 1 GB；导出 500 张 | 有基线，退化 >10% 失败 |
| 长跑 | 72 小时常驻 + 反复开关窗口 200 次 | RSS 斜率 <1%/24h；关闭后 WebView2 = 0；线程/句柄恒定 |
| 业务 | 现有 7 套脚本 | 全 0 FAIL |

**新增的必测项（现有套件没有）**：并发改名收敛、删除/恢复/再删除、跨设备中继传播墓碑、断电后 WAL 恢复、窗口销毁断言、**导出中再次启动不掐断旧实例且不阻塞**（D19）、**更新覆盖失败/新 exe 起不来时自动回滚**（D21）、**空闲 60 秒内唤醒次数 = 0**（D22，除 socket 可读与用户操作）。

---

## 13 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| 业务语义在 reducer 里漏掉 | 静默丢数据 | M0 影子对账挡在一切之前；对账不过不许进 M1 |
| 仍有很多地方按「文件名/路径」拼业务逻辑（报告模板、导出、照片路径） | 切 ID 后漏改 | 先搜全仓路径拼装点（`photos/`、`records/`、`ledger/`），列成迁移清单；M0 阶段把读取统一走 ID 解析层 |
| SQLite 单写串行 | 批量导入慢 | 导入用单事务 + 关闭 `synchronous`；日常写入人类节奏，不是瓶颈 |
| 首同步 624 MB 照片 | 局域网 40~60 秒；WiFi 差则更久 | 快照只传库；照片按需 + 续传 + 后台限速 |
| 用户中途升级失败 | 打不开软件 | 迁移前 `VACUUM INTO`、二进制 `.old` 回滚、JSON 导出兜底 |
| 台账历史重复行 | 迁移后数字对不上 | 一次性「待确认」清单，人工确认，不自动合并 |
| 范围失控 | 永远发不出去 | 里程碑独立可发；每个里程碑都能停在原地正常用 |
| WebView2 版本差异 | 老机器白屏 | 保留现有运行时检查与降级提示；新增启动自检 |

---

## 14 明确不做

- 不做 Win32 原生界面（重表单/表格/预览，成本高、迭代慢）
- 不换语言，不引入 Electron / Qt / WinUI / .NET
- **不引入 async 运行时**：SQLite 与文件 IO 本来就是阻塞的，连接数是个位数；`tokio` 只会换来更多内存与更难排查的阻塞
- 不引入 Automerge/Yjs 之类通用 CRDT 库：文档模型与 SQL 查询、导出、台账投影冲突，调试成本远高于收益
- 不做 relay 中继/自建服务器/连接码服务（现有红线）
- 不把照片塞进数据库
- 不做「大爆炸」一次性替换：四个里程碑，每步可停可退

---

## 附录 A 主要表

```sql
meta(key TEXT PRIMARY KEY, value TEXT);                       -- schema_ver / device_id / app_ver
device(id TEXT PRIMARY KEY, name TEXT, last_seen_hlc INTEGER);
peer(device_id TEXT PRIMARY KEY, name TEXT, addr TEXT, pubkey TEXT,
     last_seq_out INTEGER, last_seq_in INTEGER, last_sync_hlc INTEGER);

project(id, name, tech_lead, maint_unit, maint_people, hlc, clocks, deleted_hlc);
building(id, project_id, name, sort_key, ignored, hlc, clocks, deleted_hlc);
system(id, name, sort_key);
inspection(id, project_id, building_id, month, date, handling, sort_key, hlc, clocks, deleted_hlc);
inspection_system(id, inspection_id, system_id, status, hlc, clocks, deleted_hlc);
anomaly(id, inspection_system_id, desc, sort_key, hlc, clocks, deleted_hlc);
tenant(id, project_id, name, hlc, clocks, deleted_hlc);
tenant_visit(id, tenant_id, month, date, status, advice, advice_src, hlc, clocks, deleted_hlc);
tenant_issue(id, tenant_visit_id, desc, sort_key, hlc, clocks, deleted_hlc);
person(id, name, hlc, clocks, deleted_hlc);
person_role(person_id, role);
photo_object(sha TEXT PRIMARY KEY, bytes INTEGER, w INTEGER, h INTEGER, taken_at TEXT, mime TEXT);
photo_ref(owner_type, owner_id, sha, sort_key, hlc, deleted_hlc);
ledger_override(source_key, remark, repairer, close_date, hlc, clocks, deleted_hlc);
event(seq INTEGER PRIMARY KEY AUTOINCREMENT, hlc INTEGER, device_id TEXT,
      kind TEXT, entity TEXT, entity_id TEXT, payload TEXT);
tombstone(entity, entity_id, deleted_hlc, purged INTEGER DEFAULT 0);
```

## 附录 B 帧类型

| 帧 | 方向 | 内容 |
|---|---|---|
| `Hello` / `HelloAck` | 双向 | 协议版本、device_id、临时公钥、`last_seq` |
| `Auth` | 双向 | SAS 确认结果 |
| `Push` / `PushAck` | 双向 | 事件批 / 水位 |
| `SnapshotReq` / `Snapshot` | 双向 | 库快照（blob 传输） |
| `Need` / `BlobChunk` / `BlobEnd` | 双向 | 内容寻址的按块传输 |
| `Ping` / `Pong` | 双向 | 20s 心跳 |
| `Bye` | 双向 | 正常关闭 |

## 附录 C 关键决策记录

| 决策 | 选择 | 理由 |
|---|---|---|
| 存储 | SQLite bundled WAL | 事务、索引、单文件、随 exe 编译，零运行时依赖 |
| 身份 | UUIDv7 + 可变名字 | 改名/合并/移动变成单行更新，从根上消灭连带修改 |
| 冲突 | 字段级 LWW(HLC) | 人类编辑场景足够；可证明收敛；比通用 CRDT 好调试 |
| 同步 | 事件 + 快照 | 离线数月仍能收敛；新设备靠快照冷启动 |
| 照片 | 内容寻址 | 去重 4% 是小头，**改名不断链、传输可校验可续传**是大头 |
| 台账 | 投影 + 覆盖表 | 重建幂等，历史撞车类 bug 结构性消失 |
| 并发 | std 线程 + 阻塞 IO | 个位数连接，内存与可维护性优先 |
| 界面 | 保留 WebView2，改生命周期与渲染 | 实测 92% 内存在这里，但重写 UI 收益远低于销毁窗口 |

## 附录 D 代码结构与依赖

```
src/
  domain/        实体、HLC、合并规则、投影、命令（纯函数，无 IO，可属性测试）
  store/         SQLite 连接/写队列/读池、schema.sql、迁移、查询、对象库、GC
  sync/          帧编解码、握手与加密、会话、事件推送、blob 续传
  jobs/          任务队列 + 导出/备份/恢复/合并/改名 的 job 实现
  api/           HTTP 路由（保持 /api/* 形状兼容）、SSE /api/events
  runtime/       单实例、托盘、窗口/WebView2 生命周期、更新、日志
  diag/          /api/diag 指标与自检
assets/          前端 ES 模块源码 + esbuild 产物（include_str! 内嵌）
tests/           单元 / 属性 / 集成 / 故障注入 / 长跑
```

依赖原则：**全部静态编译进 exe，零运行时依赖（WebView2 Runtime 除外）**

- `rusqlite` + bundled SQLite（不依赖系统 DLL）
- `chacha20poly1305`、`x25519-dalek`、`hkdf`、`sha2`、`getrandom`
- `serde` / `serde_json`（1.x 兼容导出/导入仍要用）
- 现有 `image`、`zip`、`rust_xlsxwriter`、快速 XML 继续用
- 仅测试：`proptest`、`insta`
- **不引入** `tokio` / 通用 CRDT 库 / ORM（理由见 §14 与附录 C）

---

## 附：这份方案和「外部评估」的差别

| 外部评估 | 本方案 |
|---|---|
| 只看了文件头，把已有的三方合并/墓碑/原子写当成缺失 | 逐条核对源码行号，资产保留、只动地基 |
| 认为 WebView2「不是主要矛盾」 | 实测 480 MB / 92%，窗口生命周期是性价比最高的一刀 |
| 建议连接码派生密钥 | X25519 + SAS，短码绝不参与密钥派生 |
| 没提 SQLite 化对同步模型的连锁后果 | 明确「换存储 = 换同步 = 换身份」三件事必须一起设计，并给出四步迁移 |
| 通用最佳实践 | 与本项目真实数据形状（名字做键、照片拼路径、台账来源键）一一对应 |
