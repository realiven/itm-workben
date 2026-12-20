//! 真实数据台账导出：Word 含第二页、Excel 含 Sheet2（真实数据冒烟）。
use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;

fn call_q(s: &AppState, m: &str, p: &str, q: &[(&str,&str)], b: Value) -> Value {
    let mut hm = HashMap::new(); for (k,v) in q { hm.insert(k.to_string(), v.to_string()); }
    let r = Request{method:m.into(),path:p.into(),query:hm,body:b,raw_body:Vec::new()};
    let resp: Response = s.dispatch(&r).unwrap();
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
#[ignore = "需复制 600MB 真实照片，手动 cargo test -- --ignored 运行"]
fn real_data_ledger_has_second_part() {
    // 用真实测试数据副本，另存到临时目录避免污染
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-test-data");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp").join(format!("real-led-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["import","photos","blobs","sync"] { std::fs::create_dir_all(root.join(sub)).unwrap(); }
    std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
    for e in std::fs::read_dir(src.join("import")).unwrap() { let e=e.unwrap(); std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap(); }
    // 复制照片（真实台账第二页需要）
    copy_dir(&src.join("photos"), &root.join("photos"));
    let s = AppState::new(root.clone());
    let proj = call_q(&s,"GET","/api/projects",&[],Value::Null)["data"][0].as_str().unwrap().to_string();
    // 找有异常承租记录且有照片的月份：遍历月份尝试导出
    let months = call_q(&s,"GET","/api/tenant/months",&[("project",&proj)],Value::Null);
    let mut ok_month = None;
    for m in months["data"].as_array().unwrap() {
        let m = m.as_str().unwrap();
        let r = call_q(&s,"POST","/api/tenant/export/ledger",&[],json!({"project":proj,"month":m,"sort":"","task":format!("t-{m}")}));
        if r["ok"] == json!(true) { ok_month = Some((m.to_string(), r["data"]["filename"].as_str().unwrap().to_string())); break; }
    }
    let Some((month, docx_name)) = ok_month else { panic!("真实数据没有可导出台账的月份"); };
    println!("MONTH={month} DOCX={docx_name}");
    let docx = root.parent().unwrap().join("outputs").join(&docx_name);
    let xml = { let f=std::fs::File::open(&docx).unwrap(); let mut z=zip::ZipArchive::new(f).unwrap(); let mut s=String::new(); z.by_name("word/document.xml").unwrap().read_to_string(&mut s).unwrap(); s };
    assert!(xml.contains(r#"w:type="page""#), "真实数据 Word 应有第二页分页");
    println!("DOCX_HAS_PAGEBREAK=1");
    // Excel
    let rx = call_q(&s,"POST","/api/tenant/export/ledger-xlsx",&[],json!({"project":proj,"month":month,"sort":"","task":format!("tx-{month}")}));
    assert_eq!(rx["ok"], json!(true), "Excel 导出失败: {rx}");
    let xlsx = root.parent().unwrap().join("outputs").join(rx["data"]["filename"].as_str().unwrap());
    let wb = { let f=std::fs::File::open(&xlsx).unwrap(); let mut z=zip::ZipArchive::new(f).unwrap(); let mut s=String::new(); z.by_name("xl/workbook.xml").unwrap().read_to_string(&mut s).unwrap(); s };
    assert!(wb.contains("隐患内容与现场照片"), "真实数据 Excel 应有 Sheet2");
    println!("XLSX_HAS_SHEET2=1");
}

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
    let _ = std::fs::create_dir_all(dst);
    let Ok(entries) = std::fs::read_dir(src) else { return; };
    for e in entries.flatten() {
        let p = e.path(); let t = dst.join(e.file_name());
        if p.is_dir() { copy_dir(&p, &t); } else { let _ = std::fs::copy(&p, &t); }
    }
}
