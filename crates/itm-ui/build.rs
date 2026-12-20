//! 把应用清单（comctl32 v6 + 支持的系统版本）嵌入可执行文件。
//!
//! MinGW GCC 的 specs 会自动链接一份 `default-manifest.o`；直接追加清单资源会
//! 造成「multiple non-default manifests」。这里把清单编译成同名对象并放在
//! `-B` 搜索目录最前，覆盖工具链自带的默认清单。
//! 没有 v6 清单时，EDIT 的 `EM_SETCUEBANNER` 占位提示会被系统忽略。

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=itm.manifest");
    println!("cargo:rerun-if-changed=itm.rc");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let rc = manifest_dir.join("itm.rc");
    let obj = out_dir.join("default-manifest.o");

    let compile = |program: &str| -> bool {
        Command::new(program)
            .arg(&rc)
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(&obj)
            .current_dir(&manifest_dir)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    };

    let mut ok = compile("windres");
    if !ok {
        // 工具名是 windres，环境变量按惯例为 WINDRES；旧拼写 WINDIRES 保留兼容。
        for key in ["WINDRES", "WINDIRES"] {
            if let Ok(custom) = std::env::var(key) {
                ok = compile(&custom);
                if ok {
                    break;
                }
            }
        }
    }
    if !ok {
        // 尝试本机 MinGW 默认位置（遵循 AGENTS.md 的本机工具链约定）。
        ok = compile("D:/tools/mingw/mingw64/bin/windres.exe");
    }
    if ok {
        println!("cargo:rustc-link-arg=-B{}", out_dir.display());
    } else {
        let profile = std::env::var("PROFILE").unwrap_or_default();
        if profile == "release" {
            // 发布件必须带清单/图标/版本资源；缺 windres 直接中止，不能静默降级发出裸 exe。
            panic!("release 构建找不到 windres：无法嵌入应用清单、图标与版本资源，已中止。请安装 MinGW 或设置 WINDRES 指向 windres.exe。");
        }
        println!("cargo:warning=windres 不可用，未嵌入应用清单（搜索占位与控件主题会降级）");
    }
}
