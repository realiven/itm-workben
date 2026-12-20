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
        Ok(()) => ExitCode::SUCCESS,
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

fn is_inside(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent)
}

/// 拒绝把产物写回源数据目录或两处只读归档（红线 12）。
fn validate_out(data: &Path, out: &Path) -> Result<(), String> {
    let data_n = normalize(data);
    let out_n = normalize(out);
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

fn run() -> Result<(), String> {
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
                return Ok(());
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
    Ok(())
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
}
