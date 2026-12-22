//! 真实二进制级自动更新流程验证（离屏、后台、不弹窗）：
//! 1. `--update-watch` 看门狗：新版本进程退出却没确认更新 → 自动回滚旧文件；
//! 2. 启动确认：待确认版本 == 当前版本 → 界面起来后确认并清掉回滚备份；
//! 3. 启动回滚：待确认版本 != 当前版本（新版本没起来）→ 自动还原旧文件。

use itm_sync::update::{UpdateFile, UpdateManifest, MANIFEST_FILE};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    fs::create_dir_all(&base).unwrap();
    let root = base.join(format!("update-bin-{}-{}", tag, std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_itm-workbench-web")
}

fn hidden(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 准备一份「已安装新版本、待确认」的现场：pending + 回滚备份 + 新文件。
fn setup_pending(root: &Path, pending_version: &str, rollback_id: &str, old: &[u8], new: &[u8]) {
    let updates = root.join("updates");
    let rb = updates.join("rollback").join(rollback_id);
    fs::create_dir_all(rb.join("old")).unwrap();
    let manifest = UpdateManifest::new(
        pending_version,
        "stable",
        vec![UpdateFile {
            path: "dummy.txt".into(),
            size: new.len() as u64,
            sha256: Sha256::digest(new).into(),
        }],
    );
    fs::write(rb.join(MANIFEST_FILE), manifest.encode()).unwrap();
    fs::write(rb.join("old/dummy.txt"), old).unwrap();
    fs::write(root.join("dummy.txt"), new).unwrap();
    fs::write(
        updates.join("pending.txt"),
        format!("version={pending_version}\nrollback_id={rollback_id}\ninstalled_at=1\n"),
    )
    .unwrap();
}

fn wait_child(child: &mut Child, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        match child.try_wait().unwrap() {
            Some(_) => return true,
            None => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// 看门狗：等目标进程退出后，若 pending 仍在就回滚旧文件。
#[test]
fn update_watch_rolls_back_unconfirmed_update() {
    let root = tmpdir("watch");
    let updates = root.join("updates");
    let rb = updates.join("rollback").join("watch-1");
    fs::create_dir_all(rb.join("old")).unwrap();
    let old = b"old-exe";
    let new = b"new-exe";
    let manifest = UpdateManifest::new(
        "9.9.9",
        "stable",
        vec![UpdateFile {
            path: "itm-workbench-web.exe".into(),
            size: new.len() as u64,
            sha256: Sha256::digest(new).into(),
        }],
    );
    fs::write(rb.join(MANIFEST_FILE), manifest.encode()).unwrap();
    fs::write(rb.join("old/itm-workbench-web.exe"), old).unwrap();
    fs::write(root.join("itm-workbench-web.exe"), new).unwrap();
    fs::write(
        updates.join("pending.txt"),
        "version=9.9.9\nrollback_id=watch-1\ninstalled_at=1\n",
    )
    .unwrap();

    // 目标进程（模拟“新版本进程”）约 1 秒后退出。
    let mut target = hidden(&mut Command::new("cmd.exe"))
        .args(["/C", "ping -n 2 127.0.0.1 >NUL"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = target.id().to_string();

    let mut watcher = hidden(&mut Command::new(bin()))
        .args(["--update-watch", &pid, &root.to_string_lossy()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_child(&mut watcher, Duration::from_secs(20)), "看门狗应在目标退出后结束");
    let _ = wait_child(&mut target, Duration::from_secs(5));

    assert_eq!(
        fs::read(root.join("itm-workbench-web.exe")).unwrap(),
        old,
        "未确认的更新应回滚到旧文件"
    );
    assert!(!updates.join("pending.txt").exists(), "回滚后应清掉待确认标记");
    assert!(!rb.exists(), "回滚后应清掉回滚备份");
}

fn run_selftest(root: &Path) -> String {
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let trace = root.join("trace.txt");
    let selftest = root.join("selftest.json");
    let mut child = hidden(&mut Command::new(bin()))
        .env("ITM_OFFSCREEN", "1")
        .env("ITM_DATA_DIR", &data)
        .env("ITM_SELFTEST_MS", "1200")
        .env("ITM_SELFTEST_OUT", &selftest)
        .env("ITM_TRACE_OUT", &trace)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_child(&mut child, Duration::from_secs(30)), "自检进程应自行退出");
    fs::read_to_string(&trace).unwrap_or_default()
}

/// `--wait-pid <旧 PID>`：自动更新重启时，新进程要等旧进程退出后才开始初始化
/// （否则会抢同步端口 / 数据库锁）。
#[test]
fn wait_pid_delays_startup_until_old_process_exits() {
    let root = tmpdir("waitpid");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let trace = root.join("trace.txt");
    let mut old = hidden(&mut Command::new("cmd.exe"))
        .args(["/C", "ping -n 4 127.0.0.1 >NUL"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let old_pid = old.id().to_string();

    let mut child = hidden(&mut Command::new(bin()))
        .args(["--wait-pid", &old_pid])
        .env("ITM_OFFSCREEN", "1")
        .env("ITM_DATA_DIR", &data)
        .env("ITM_SELFTEST_MS", "100")
        .env("ITM_SELFTEST_OUT", root.join("selftest.json"))
        .env("ITM_TRACE_OUT", &trace)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // 旧进程还活着时，新进程不应开始初始化（trace 里没有“启动：计算数据目录”）。
    std::thread::sleep(Duration::from_millis(700));
    let early = fs::read_to_string(&trace).unwrap_or_default();
    assert!(
        !early.contains("启动：计算数据目录"),
        "旧进程未退出前不应开始初始化：{early}"
    );
    assert!(wait_child(&mut child, Duration::from_secs(30)), "等待后应正常完成自检并退出");
    let _ = wait_child(&mut old, Duration::from_secs(5));
    let late = fs::read_to_string(&trace).unwrap_or_default();
    assert!(
        late.contains("启动：计算数据目录"),
        "旧进程退出后应继续启动：{late}"
    );
}

/// 待确认版本 == 当前版本：界面起来后确认更新，保留新文件并清掉回滚备份。
#[test]
fn startup_confirms_matching_pending_update() {
    let root = tmpdir("confirm");
    let old = b"old";
    let new = b"new";
    setup_pending(&root, env!("CARGO_PKG_VERSION"), "confirm-1", old, new);
    let trace = run_selftest(&root);
    assert!(
        trace.contains("待确认") || trace.contains("更新确认"),
        "启动日志应记录更新确认：{trace}"
    );
    assert_eq!(fs::read(root.join("dummy.txt")).unwrap(), new, "确认后保留新文件");
    assert!(!root.join("updates/pending.txt").exists(), "确认后清掉待确认标记");
    assert!(!root.join("updates/rollback/confirm-1").exists(), "确认后清掉回滚备份");
}

/// 待确认版本 != 当前版本：说明新版本没起来，启动时自动回滚旧文件。
#[test]
fn startup_rolls_back_mismatched_pending_update() {
    let root = tmpdir("rollback");
    let old = b"old";
    let new = b"new";
    setup_pending(&root, "9.9.9", "rollback-1", old, new);
    let trace = run_selftest(&root);
    assert!(trace.contains("回滚"), "启动日志应记录自动回滚：{trace}");
    assert_eq!(fs::read(root.join("dummy.txt")).unwrap(), old, "应还原旧文件");
    assert!(!root.join("updates/pending.txt").exists(), "回滚后清掉待确认标记");
}
