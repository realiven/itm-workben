# 联齐消防工作台

> 版本 **1.0.21**（界面回归旧版 v1.5.10 模样；内核从零重写，完整承接在用数据）
> Windows 桌面 · 本机免登录 · 离线优先 · 多机局域网/虚拟组网 P2P 同步

## 这是什么

消防维保现场工作台：按项目 / 楼栋 / 月份记录巡检与隐患，管理承租单位检查，自动生成隐患台账，导出 Word / Excel 报告与照片包。

数据永远在用户自己的机器上：没有账号、没有云、没有中继服务器；已配对设备之间可对等转发对方的已签名操作。

## 界面与内核

- **界面（现行）**：`itm-webui` —— 用 wry + WebView2 承载旧版 v1.5.10 的前端（米黄中国风、深浅双主题、缩放、同步弹窗、场所码），通过 WebView2 自定义协议做窄命令桥接内核，**不监听任何 TCP 端口**（唯一监听是同步端口且先完成加密握手）。关窗释放 WebView2、后台同步常驻，托盘退出才全关。
- **内核**：`itm-core`（UUID 身份 / 签名 Op 日志 / 字段级因果合并 / 冲突收件箱）、`itm-store`（SQLite WAL 单写事务 / 投影重建）、`itm-sync`（Noise XX 加密握手 + 内容寻址照片 + UDP 发现）、`itm-docs`（确定性 Word/Excel 导出）。

## 设计目标（按优先级）

1. **数据不丢**：每条修改是带签名的操作，字段级因果合并，冲突进收件箱而不是静默覆盖。
2. **身份不是名字**：实体主键一律 UUID；名字只是可改字段。
3. **离线优先**：无云、无账号、无中继服务器；数据全在程序目录。
4. **资源克制**：托盘常驻；关窗销毁 WebView2 释放界面内存（约 150–200MB），后台同步继续；事件驱动，无周期全盘扫描。
5. **开箱即用**：便携目录，双击即用。

## 当前进度（v1.0.21）

- 全工作区 **408 个测试通过（0 失败）**，`ci-gates.ps1` 发布门槛全通过。
- 核心功能：消防实测、承租月检、每日消防巡检（按天汇集照片去重与日常隐患登记）、隐患台账、基础信息管理、规则库、备份恢复、回收站、Word/Excel 报告与照片包导出、运行日志、多机自动同步、自动更新（合并楼栋与台账 Excel 导入已按拍板移除）。
- 报告内容与旧版逐项对齐（隐患等级/整改时限 30+ 规则、整改建议词库重算、连排第二页 / Sheet2、仿宋、照片竖版逆时针 90°）；校园隐患台账 Excel 两个工作表均可直接按 A4 横向一页宽打印（Sheet2 与 Word 第二页同版式）。
- 自动同步：打开软件自动发现附近电脑、自动配对并双向同步；侧边栏常驻开关任意页面可点；无数据更新的后台同步全程不弹提示，有数据传输时只在屏幕最下方居中浮出鼠标穿透的轻量进度条（不重复弹、传完即收），手动同步失败在底部给出紧凑重试提示，同步收到新数据后自动刷新页面。
- 轻量模式：关窗释放 WebView2、后台同步默认常驻、托盘重建。
- 单实例：同一份数据同时只运行一个 exe，重复双击会唤起已有页面；程序无控制台窗口，运行日志在 `data/logs/`。
- 托盘：左键显示唯一页面；右键「打开 / 关闭 / 重启」。

### 自动更新

- 侧边栏「检查更新」→ 发现新版本后点「立即更新」→ 下载验签 → 替换程序文件 → 自动重启到新版本。
- 默认更新源为 GitHub Release（`https://github.com/realiven/itm-workben/releases/latest/download/`），可用环境变量 `ITM_UPDATE_URL` 覆盖。
- 下载提速与通道选择：查版本多线路并行竞速验签（剔除端口不可达代理）；下载前对各线路 64KB 实测测速选最快源，系统 curl 后台静默下载（直连/镜像绕过环境代理、8 秒低速自动熔断换源、多文件并发下载）；已校验文件与完整包跨重启复用，下载中可随时取消并保留进度。换通道不降低安全性：清单用内置 Ed25519 公钥验签，每个文件按清单 SHA-256 校验。
- 安装后先写「待确认」标记并保留回滚备份；新版本启动并确认后才清理。新版本起不来、启动后异常退出或超时未确认，看门狗自动回滚旧文件。
- 更新前自动暂停同步，失败/已是最新时恢复；已是最新版本不重启。

### 导出与备份约定

- 导出：Word（消防实测 / 承租月检 / 校园隐患台账）、Excel（隐患台账 6 列 / 校园隐患台账 12 列），`.tmp → fsync → rename` 原子写，同数据同模板逐字节一致。
- 报告照片统一竖版：按 EXIF 摆正后横图向左旋转 90°（不裁剪）。
- 备份：打包 `itm.db` + `import/` + `photos/` + `sync/config.json`（设备身份不打包）；恢复前校验库版本与完整性，失败回滚。

## 目录

```
Cargo.toml            工作区（版本 1.0.21）
crates/itm-core       纯逻辑：ID / HLC / Op / 合并 / 台账投影
crates/itm-store      SQLite：写路径 / 投影重建 / 备份快照 / 冲突
crates/itm-sync       Noise XX 握手 / 操作复制 / 内容寻址 blob / UDP 发现
crates/itm-docs       确定性 Word/Excel 导出（含旧版报告版式复刻）
crates/itm-import     一次性数据导入（旧 JSON → 新库）
crates/itm-view       界面无关视图模型（原生界面与网页界面共用）
crates/itm-webui      WebView2 宿主 + 窄命令桥 + 托盘（现行界面）
docs/design           架构设计
docs/adr              决策记录（0008 记录界面回归旧版的方向）
assets/               内置词表、图标
scripts/              构建、发布、校验
```

运行时只写程序目录：`data/`（导入基线、照片、blobs、日志、sync、itm.db、ui-state.json）、`outputs/`、`backups/`、`downloads/`、`tmp/`、`updates/`、`webview/`。

## 构建

```bash
export PATH="/d/tools/mingw/mingw64/bin:$HOME/.rustup/toolchains/stable-x86_64-pc-windows-gnu/lib/rustlib/x86_64-pc-windows-gnu/bin:$PATH"
cargo test --offline --workspace
cargo build --offline --release -p itm-webui
```

`itm-webui` 发布时需与 `WebView2Loader.dll` 同目录（脚本自动复制）。

发布门槛：`powershell -ExecutionPolicy Bypass -File scripts\release-web.ps1`（构建 + 生成便携 zip + 已签名更新包）。
更新包目录 `build/release/updates/itm-update-<版本>/` 里的**全部文件**（exe、WebView2Loader.dll、ico、manifest.txt、manifest.sig）都要上传到对应 Release 资产，缺一个都会让在线更新下载失败。

## 数据迁移

从旧版迁移：`cargo run -p itm-import --offline -- --data "<旧数据目录>\data" --out "<程序目录>\data\import"`。导入是一次性迁移，程序只认新架构数据（不为旧格式做运行时兼容层）。

## 明确不做

- 不引入登录、遥测、云同步或中继服务器。
- 不开本地明文 HTTP 端口（界面同进程直连，窄命令桥）。
- 不接转 PDF（旧版依赖本机 Word/WPS，现版未接）。