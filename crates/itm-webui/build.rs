//! 把应用图标嵌入 exe 资源：资源管理器、任务栏、托盘都显示「联齐消防」。
//! windres 由 MinGW 提供（见 AGENTS.md 的本机工具链约定）。

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=itm.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let obj = out_dir.join("itm-icon.o");

    let compile = |program: &str| -> bool {
        Command::new(program)
            .arg(manifest_dir.join("itm.rc"))
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(&obj)
            .current_dir(&manifest_dir)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    };

    let ok = compile("windres") || compile("D:/tools/mingw/mingw64/bin/windres.exe");
    if !ok {
        if std::env::var("PROFILE").unwrap_or_default() == "release" {
            panic!("release 构建找不到 windres：无法把图标嵌入 exe，已中止。");
        }
        println!("cargo:warning=windres 不可用，exe 未嵌入图标");
        return;
    }
    println!("cargo:rustc-link-arg={}", obj.display());
}
