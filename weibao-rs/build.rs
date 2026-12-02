//! 构建脚本：把图标资源嵌进 exe。
//!
//! Windows 的资源管理器、任务栏、Alt-Tab 读的是 PE 里的 RT_GROUP_ICON 资源，
//! 仅靠 exe 旁边的 .ico 文件是不够的。这里在编译期把 ICO 编成 COFF 目标文件，
//! 再作为链接输入交给链接器，产物自动带上图标。
//!
//! 为什么不直接调用 windres/rc.exe：本机是 x86_64-pc-windows-gnu 工具链，
//! 只有 ld 和 gcc，没有 windres，也没有 Windows SDK。生成 COFF 是唯一
//! 不引入额外依赖的做法（脚本见 scripts/make_icon_res.py）。
//!
//! 图标改动后需要重新跑一次脚本：
//!     python scripts/make_icon.py --preview
//!     python scripts/make_icon_res.py
//! 或者直接 `cargo build`（build.rs 会检测 app.ico 的时间戳并自动重建）。

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico = manifest.join("assets").join("app.ico");
    let res_obj = manifest.join("build").join("app_icon.res.o");
    let script = manifest.join("scripts").join("make_icon_res.py");

    // 内嵌窗口（wry）在 Windows 上是动态加载 WebView2Loader.dll 的，
    // 这个 DLL 必须和 exe 放在同一目录，否则双击 exe 直接报“找不到模块”。
    // 编译期从 assets 复制到产物目录，本地构建和 CI 都不用手工拷。
    copy_webview_loader(&manifest);

    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=scripts/make_icon_res.py");
    // 资源对象被删除时也要重跑，否则 cargo 会复用上次的链接参数
    // 指向一个不存在的 .o，导致链接失败。
    println!("cargo:rerun-if-changed={}", res_obj.display());

    // 只在资源对象缺失或比 ico 旧时重建
    let need_build = match (fs_meta(&res_obj), fs_meta(&ico)) {
        (Some(res), Some(src)) => res < src,
        _ => true,
    };

    if need_build {
        let out = Command::new(python())
            .arg("-I")
            .arg(&script)
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                println!(
                    "cargo:warning=图标资源生成失败：{}",
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
            Err(e) => {
                println!(
                    "cargo:warning=无法运行 Python 生成图标资源（{e}）；\
                     exe 将不带图标，但代码生成不受影响"
                );
            }
        }
    }

    if res_obj.exists() {
        // 作为链接输入传给链接器（GNU 链接器接受 .o 输入）
        println!("cargo:rustc-link-arg={}", res_obj.display());
    }
}

/// 把 WebView2Loader.dll 复制到 exe 所在目录。
///
/// OUT_DIR 形如 `target/<profile>/build/<pkg>/<hash>/out`，往上数四层
/// 就是 `<profile>` 目录，也就是最终 exe 的位置。
fn copy_webview_loader(manifest: &PathBuf) {
    let src = manifest.join("assets").join("WebView2Loader.dll");
    if !src.exists() {
        return;
    }
    println!("cargo:rerun-if-changed=assets/WebView2Loader.dll");

    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let Some(profile_dir) = PathBuf::from(out_dir).ancestors().nth(4).map(PathBuf::from) else {
        return;
    };
    if !profile_dir.is_dir() {
        return;
    }
    let dst = profile_dir.join("WebView2Loader.dll");
    // 大小一致就跳过：反复重写会让 cargo 认为产物变了，触发多余的重链接。
    let same = match (std::fs::metadata(&dst), std::fs::metadata(&src)) {
        (Ok(d), Ok(s)) => d.len() == s.len(),
        _ => false,
    };
    if !same {
        let _ = std::fs::copy(&src, &dst);
    }
}

fn fs_meta(p: &PathBuf) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).ok().and_then(|m| m.modified().ok())
}

/// 优先用 python，退回 py（Windows 上常见的启动器）。
fn python() -> &'static str {
    for cand in ["python", "py", "python3"] {
        if Command::new(cand)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            // 返回 'static 需要是字面量，这里用 guessed 值
            return match cand {
                "py" => "py",
                "python3" => "python3",
                _ => "python",
            };
        }
    }
    "python"
}