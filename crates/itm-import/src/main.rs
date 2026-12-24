//! 旧数据导入器。
//!
//! 只读旧数据目录，产出一份确定性数据集与对账报告：
//! - 每个实体有稳定身份（名字派生），重复导入结果一致；
//! - 台账只保留「来源映射 + 人工字段 + 手工行」，派生行不写；
//! - 照片按内容哈希建索引，统计去重收益与缺失引用。

mod legacy;
mod report;

use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(0) => ExitCode::SUCCESS,
        Ok(n) => {
            println!("⚠ 警告：有 {n} 个源 JSON 文件损坏未能导入（明细见 report.json 的 problems），本次导入不完整。");
            ExitCode::from(2)
        }
        Err(err) => {
            eprintln!("导入失败：{err}");
            ExitCode::FAILURE
        }
    }
}

/// 词法规范化路径：展开 `.` / `..`，统一大小写，用于判断目录包含关系。
/// 不做符号链接解析——这里只是防止误写，不是安全边界。
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str().to_string_lossy().to_lowercase()),
        }
    }
    out
}

/// 统一转基于 current_dir 的普通绝对路径并词法规范化（. / .. 展开，全小写比较）。
/// 不与 canonicalize 的 `\\?\` verbatim 路径混用，避免 starts_with 前缀不一致误判。
fn abs_normalized(path: &Path) -> PathBuf {
    match std::path::absolute(path) {
        Ok(abs) => normalize(&abs),
        Err(_) => normalize(path),
    }
}

fn is_inside(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent)
}

/// 拒绝把产物写回源数据目录或两处只读归档（红线 12）。
fn validate_out(data: &Path, out: &Path) -> Result<(), String> {
    let data_n = abs_normalized(data);
    let out_n = abs_normalized(out);
    if is_inside(&out_n, &data_n) {
        return Err(format!(
            "输出目录不能位于源数据目录内部：{}",
            out.display()
        ));
    }
    // 旧数据归档与在用数据目录只读：既不能当输出，也不能把产物写进去。
    for read_only in [
        PathBuf::from(r"D:\Backup\itm-workben-archive-20261215"),
        PathBuf::from(r"D:\apps-portable\itm-workben\data"),
        PathBuf::from(r"D:\apps-portable\itm-workben-portable\data"),
    ] {
        let ro = normalize(&read_only);
        if is_inside(&out_n, &ro) {
            return Err(format!(
                "输出目录位于只读归档内，拒绝写入：{}",
                out.display()
            ));
        }
    }
    Ok(())
}

fn run() -> Result<usize, String> {
    let mut data: Option<PathBuf> = None;
    let mut out = PathBuf::from("build/import");

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data" => {
                data = Some(PathBuf::from(args.next().ok_or("--data 需要一个目录")?));
            }
            "--out" => {
                out = PathBuf::from(args.next().ok_or("--out 需要一个目录")?);
            }
            "-h" | "--help" => {
                println!("用法: itm-import --data <旧数据目录> [--out <输出目录>]");
                return Ok(0);
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }

    let data = data.ok_or("缺少 --data <旧数据目录>")?;
    if !data.is_dir() {
        return Err(format!("数据目录不存在：{}", data.display()));
    }
    validate_out(&data, &out)?;

    let mut importer = legacy::Importer::new(data);
    importer.scan()?;
    report::write_all(&out, &importer)?;
    println!("{}", report::summary(&importer));
    Ok(importer.corrupt_files.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_cannot_be_inside_data_or_read_only_archive() {
        let data = Path::new(r"D:\Backup\itm-workben-archive-20261215\data");
        assert!(validate_out(data, &data.join("import")).is_err());
        assert!(validate_out(data, &data.join("out")).is_err());
        assert!(validate_out(
            data,
            Path::new(r"D:\Backup\itm-workben-archive-20261215\outputs")
        )
        .is_err());
        assert!(validate_out(
            data,
            Path::new(r"D:\apps-portable\itm-workben\data\import")
        )
        .is_err());
        // 程序目录内的运行时目录是合法输出。
        assert!(validate_out(data, Path::new(r"D:\work\itm-workben\.runtime\import-compare")).is_ok());
        // .. / . 规范化后也能识破。
        assert!(validate_out(
            data,
            &data.join("..").join("data").join("nested")
        )
        .is_err());
    }

    #[test]
    fn relative_out_inside_cwd_source_is_rejected() {
        let cwd = std::path::absolute(Path::new(".")).unwrap();
        // 源数据目录为当前目录时，相对 --out 必须判定为位于源目录内部而拒绝。
        assert!(validate_out(&cwd, Path::new("rel_out_subdir_check")).is_err());
        assert!(validate_out(&cwd, Path::new("./nested/rel_out")).is_err());
        // 当前目录外的绝对输出路径允许。
        let outside = cwd.parent().unwrap().join("itm_import_external_out_test");
        assert!(validate_out(&cwd, &outside).is_ok());
        // 符号链接/点段变体如 data/./out 也能识破。
        assert!(validate_out(&cwd, &cwd.join(".").join("out_a")).is_err());
    }
}
