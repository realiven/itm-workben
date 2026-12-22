//! 桌面快捷方式离屏测试：把「桌面」重定向到 target/test-tmp，不碰用户真实桌面。
//! 验证三条规则：首启创建、版本变化重建、用户删掉后不自动补（按钮可显式重建）。

use std::path::PathBuf;

fn path_in(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join("shortcut_test")
        .join(name)
}

fn utf16_bytes(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

#[test]
fn shortcut_created_once_force_rebuilds_and_deleted_not_auto_restored() {
    let root = path_in(".");
    let desktop = root.join("desktop");
    let data_dir = root.join("data");
    std::fs::create_dir_all(&desktop).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    // 测试钩子：把桌面重定向到临时目录（Rust 2024 的 set_var 是 unsafe）。
    unsafe { std::env::set_var("ITM_SHORTCUT_DESKTOP", &desktop) };

    let lnk = desktop.join("联齐消防工作台.lnk");
    let exe = std::env::current_exe().unwrap();

    // 1) 首次启动：创建 .lnk，标记写入版本与 exe 路径。
    assert!(itm_webui::shortcut::ensure_desktop_shortcut(&data_dir, "1.0.6", false));
    assert!(lnk.exists(), "首次启动应创建快捷方式");
    let stamp = data_dir.join(".shortcut-version");
    let s = std::fs::read_to_string(&stamp).unwrap();
    assert!(s.contains("1.0.6"), "标记应记录版本：{s}");
    // .lnk 里确实写入了目标 exe（UTF-16 路径），不是空壳。
    let bytes = std::fs::read(&lnk).unwrap();
    let needle = utf16_bytes(&exe.to_string_lossy());
    assert!(
        bytes.windows(needle.len()).any(|w| w == needle),
        "快捷方式应指向当前 exe"
    );

    // 2) 版本没变：重复调用不重写（mtime 不变）。
    let before = std::fs::metadata(&lnk).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    assert!(itm_webui::shortcut::ensure_desktop_shortcut(&data_dir, "1.0.6", false));
    let after = std::fs::metadata(&lnk).unwrap().modified().unwrap();
    assert_eq!(before, after, "版本未变不应重写快捷方式");

    // 3) 用户手动删掉：不再自动补建。
    std::fs::remove_file(&lnk).unwrap();
    assert!(itm_webui::shortcut::ensure_desktop_shortcut(&data_dir, "1.0.6", false));
    assert!(!lnk.exists(), "用户删掉后不应自动补建");

    // 4) 点帮助页按钮（force=true）：显式重建。
    assert!(itm_webui::shortcut::ensure_desktop_shortcut(&data_dir, "1.0.6", true));
    assert!(lnk.exists(), "force 应重建快捷方式");

    // 5) 版本变化：自动重建。
    std::fs::remove_file(&lnk).unwrap();
    assert!(itm_webui::shortcut::ensure_desktop_shortcut(&data_dir, "1.0.7", false));
    assert!(lnk.exists(), "版本变化应自动重建");

    unsafe { std::env::remove_var("ITM_SHORTCUT_DESKTOP") };
}
