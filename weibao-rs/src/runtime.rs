//! 运行目录与内存守护。
//!
//! 设计原则：**程序运行产生的一切都放在程序目录内**，不写系统「下载」、
//! 不写 Windows 临时目录、不写 AppData。这样整个文件夹可以随时拷走、
//! 删掉即卸载，长期运行也不会在系统盘留下看不见的垃圾。
//!
//! 程序目录内的固定布局（业务数据沿用旧位置，不动）：
//!   data/       项目、记录、照片、日志（旧版就有）
//!   outputs/    导出的 Word / Excel / PDF
//!   backups/    回收站、恢复前旧数据、手动备份
//!   downloads/  下载副本、备份另存的默认位置
//!   tmp/        导出过程中的临时图片（用完即删，启动再兜底清一次）
//!   updates/    更新包、解压暂存、更新日志
//!   webview/    WebView2 窗口缓存（草稿 localStorage 也在里面）
//!
//! 桌面快捷方式是唯一的例外：只有用户在「使用帮助」里主动点按钮才创建，
//! 不再随启动自动写桌面。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const DOWNLOADS_DIR: &str = "downloads";
pub const TMP_DIR: &str = "tmp";
pub const UPDATES_DIR: &str = "updates";
pub const WEBVIEW_DIR: &str = "webview";

pub fn downloads_dir(root: &Path) -> PathBuf {
    root.join(DOWNLOADS_DIR)
}

pub fn tmp_dir(root: &Path) -> PathBuf {
    root.join(TMP_DIR)
}

pub fn updates_dir(root: &Path) -> PathBuf {
    root.join(UPDATES_DIR)
}

pub fn webview_dir(root: &Path) -> PathBuf {
    root.join(WEBVIEW_DIR)
}

/// 建好运行目录。启动时调用一次；后面各功能再按需 create。
pub fn ensure_layout(root: &Path) {
    for dir in [
        downloads_dir(root),
        tmp_dir(root),
        updates_dir(root),
        webview_dir(root),
    ] {
        let _ = fs::create_dir_all(dir);
    }
}

/// 启动清理：只清「上次崩溃 / 更新中断」留下的临时物，绝不动业务数据。
///
/// 都带时间门槛，避免误删另一个仍在收尾的实例正在用的文件
/// （正常单实例下不会发生，但测试实例可能并行启动）。
pub fn cleanup_startup(root: &Path) {
    let hour = Duration::from_secs(60 * 60);
    let day = Duration::from_secs(24 * 60 * 60);

    // 导出过程中的临时图片：超过 1 小时没人用就清。
    prune_older_than(&tmp_dir(root), hour, true);

    // 备份/恢复的临时包：正常结束会自己删；崩溃留下的超过 1 小时清掉。
    if let Ok(rd) = fs::read_dir(root) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let is_backup_tmp = name.starts_with(".backup_") && name.ends_with(".zip");
            let is_restore_tmp = name.starts_with(".restore_upload_") && name.ends_with(".zip");
            let is_restore_staging = name.starts_with(".restore_staging_");
            if (is_backup_tmp || is_restore_tmp || is_restore_staging)
                && older_than(&p, hour)
            {
                let _ = if p.is_dir() {
                    fs::remove_dir_all(&p)
                } else {
                    fs::remove_file(&p)
                };
            }
        }
    }

    // 更新失败/中断留下的解压目录：启动时直接清。更新脚本只会在旧进程退出后
    // 才写这里，新进程能启动说明替换已经完成，不存在“正在解压”的并发窗口。
    let _ = fs::remove_dir_all(updates_dir(root).join("staging"));

    // 旧版本把更新包/脚本/日志放在 data\ 里，会被备份和同步带上。
    // 超过 1 天的（肯定不是正在进行的更新）挪到 updates\，不再混在业务数据里。
    migrate_legacy_update_files(root);

    // 更新包下载后没来得及装：留 7 天，方便用户手动重试或排查；更早的清掉。
    if let Ok(rd) = fs::read_dir(updates_dir(root)) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("update-") && name.ends_with(".zip") && older_than(&p, day * 7) {
                let _ = fs::remove_file(&p);
            }
        }
    }

    // 导出写到一半崩溃会留下 .docx.tmp / .xlsx.tmp；只清 1 天前的。
    if let Ok(rd) = fs::read_dir(root.join("outputs")) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(".tmp") && older_than(&p, day) {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

/// 重名避让：优先原名，占用时用「名字 (2).ext」，最后按进程号兜底。
/// 同时用于「下载副本」和 WebView2 下载回调。
pub fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let p = Path::new(filename);
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = p
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    // 原名没被占用就先用原名；占用了再从「名字 (2)」开始。
    let original = dir.join(filename);
    if !original.exists() {
        return original;
    }
    for n in 2..1000 {
        let name = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let candidate = dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    if ext.is_empty() {
        dir.join(format!("{stem}-{}", std::process::id()))
    } else {
        dir.join(format!("{stem}-{}.{}", std::process::id(), ext))
    }
}

/// 旧版本把更新包/脚本/日志放在 data\ 里，会被备份 zip 打包、也会同步到
/// 另一台电脑。启动时把超过 1 天的这些文件挪到 updates\：
/// 用 1 天门槛是为了避开“用户正在点立即更新”的那几分钟。
fn migrate_legacy_update_files(root: &Path) {
    let day = Duration::from_secs(24 * 60 * 60);
    let data = root.join("data");
    let updates = updates_dir(root);
    let _ = fs::create_dir_all(&updates);

    if let Ok(rd) = fs::read_dir(&data) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("update-") && name.ends_with(".zip") && older_than(&p, day) {
                let target = updates.join(name);
                if !target.exists() {
                    let _ = fs::rename(&p, &target);
                }
            }
        }
    }

    for (name, new_name) in [
        ("apply_update.ps1", "legacy_apply_update.ps1"),
        ("update.log", "legacy_update.log"),
    ] {
        let src = data.join(name);
        if src.is_file() && older_than(&src, day) {
            let target = updates.join(new_name);
            if !target.exists() {
                let _ = fs::rename(&src, &target);
            }
        }
    }
}

/// 拿不到修改时间时不删：宁可留着，也不碰不确定的文件。
fn older_than(path: &Path, age: Duration) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|elapsed| elapsed >= age)
        .unwrap_or(false)
}

/// 清理目录下超龄的文件/子目录。`recursive` 为 true 时连子目录内容一起清；
/// 目录本身保留，避免把正在用的落点删掉。
fn prune_older_than(dir: &Path, age: Duration, recursive: bool) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if !older_than(&p, age) {
            continue;
        }
        if p.is_dir() {
            if recursive {
                let _ = fs::remove_dir_all(&p);
            }
        } else {
            let _ = fs::remove_file(&p);
        }
    }
}

/// 当前进程内存：(工作集, 私有提交)。Windows 以外返回 None。
#[cfg(windows)]
pub fn memory_snapshot() -> Option<(usize, usize)> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    if ok == 0 {
        None
    } else {
        // PagefileUsage 是提交的私有内存；比工作集更能反映“有没有真涨”。
        Some((c.WorkingSetSize, c.PagefileUsage))
    }
}

#[cfg(not(windows))]
pub fn memory_snapshot() -> Option<(usize, usize)> {
    None
}

/// 把空闲进程的工作集还给系统。只影响“任务管理器里看到的内存”，
/// 不释放仍在使用的数据；因此只在没人操作时调用，避免回来时卡顿。
#[cfg(windows)]
pub fn trim_working_set() -> Option<(usize, usize)> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};

    let before = memory_snapshot()?.0;
    // -1 / -1 是 Windows 约定的“尽量回收工作集”。
    unsafe {
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
    let after = memory_snapshot().map(|x| x.0).unwrap_or(before);
    Some((before, after))
}

#[cfg(not(windows))]
pub fn trim_working_set() -> Option<(usize, usize)> {
    None
}

pub fn mb(bytes: usize) -> usize {
    bytes / (1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_path_avoids_overwrite() {
        let dir = crate::testutil::temp_dir("runtime-unique");
        let first = unique_path(&dir, "报告.docx");
        assert_eq!(first.file_name().unwrap(), "报告.docx");
        fs::write(&first, b"x").unwrap();
        let second = unique_path(&dir, "报告.docx");
        assert_eq!(second.file_name().unwrap(), "报告 (2).docx");
        fs::write(&second, b"x").unwrap();
        let third = unique_path(&dir, "报告.docx");
        assert_eq!(third.file_name().unwrap(), "报告 (3).docx");
    }

    #[test]
    fn layout_dirs_are_inside_root() {
        let dir = crate::testutil::temp_dir("runtime-layout");
        ensure_layout(&dir);
        for p in [
            downloads_dir(&dir),
            tmp_dir(&dir),
            updates_dir(&dir),
            webview_dir(&dir),
        ] {
            assert!(p.is_dir(), "{}", p.display());
            assert!(p.starts_with(&dir), "{}", p.display());
        }
    }
}