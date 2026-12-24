//! 导出确定性回归：带**实际生成的 JPEG 照片**的报告两次导出必须逐字节一致
//! （之前 `photo_dir` 传空路径/不存在路径，测试没真正嵌入照片，覆盖不到 JPEG 编码与缓存路径）。

use itm_docs::legacy_report::{
    write_fire_report, write_tenant_report, ReportBuilding, ReportMeta, ReportSystem,
    ReportTenant,
};
use std::path::{Path, PathBuf};

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!(
        "photostable-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn write_photo(dir: &Path, name: &str, w: u32, h: u32, seed: u8) {
    std::fs::create_dir_all(dir).unwrap();
    image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([
            ((x * 7 + u32::from(seed)) % 251) as u8,
            ((y * 11 + u32::from(seed) * 3) % 253) as u8,
            ((x + y) % 249) as u8,
        ])
    })
    .save(dir.join(name))
    .unwrap();
}

fn zip_entry_names_and_bytes(path: &Path) -> Vec<(String, Vec<u8>)> {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut out = Vec::new();
    for i in 0..z.len() {
        let mut entry = z.by_index(i).unwrap();
        let name = entry.name().to_string();
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut buf).unwrap();
        out.push((name, buf));
    }
    out
}

#[test]
fn fire_report_with_real_photos_is_byte_identical_across_runs_and_caches() {
    let root = tmpdir("fire");
    // 两份内容完全相同的照片目录 A/B：A 连续导出两次（首次生成缓存 + 二次命中缓存），
    // B 全新目录独立生成缓存导出一次（验证冷缓存独立生成结果也逐字节一致）。
    let pa = root.join("pa");
    let pb = root.join("pb");
    for d in [&pa, &pb] {
        write_photo(d, "1_landscape.jpg", 640, 420, 11); // 横图
        write_photo(d, "2_portrait.jpg", 300, 500, 23); // 竖图
        write_photo(d, "3_square.jpg", 360, 360, 47); // 方图
        write_photo(d, "4_tall.jpg", 200, 900, 61); // 瘦长竖图
        write_photo(d, "5_extra.jpg", 512, 384, 79); // 第 5 张跨到第二行
    }

    let meta = ReportMeta {
        title: "消 防 设 施 维 保 实 测 记 录".into(),
        month_label: "2026年12月".into(),
        subtitle: "建筑消防设施月度检查".into(),
        cover_rows: vec![
            ("项目名称".into(), "照片一致性测试校".into()),
            ("维保单位".into(), "联齐消防".into()),
        ],
    };
    let mk_buildings = |dir: &Path| {
        vec![ReportBuilding {
            name: "1#公寓".into(),
            date: "2026-12-15".into(),
            date_note: String::new(),
            systems: vec![
                ReportSystem { name: "消火栓系统".into(), ok: false, findings: vec!["水带破损".into()] },
                ReportSystem { name: "火灾自动报警系统".into(), ok: true, findings: vec![] },
            ],
            handling: "已通知维修".into(),
            photo_dir: dir.to_path_buf(),
        }]
    };

    let a1 = root.join("fire_a1.docx");
    let a2 = root.join("fire_a2.docx");
    let b1 = root.join("fire_b1.docx");
    write_fire_report(&a1, &meta, &mk_buildings(&pa)).unwrap();
    write_fire_report(&a2, &meta, &mk_buildings(&pa)).unwrap();
    write_fire_report(&b1, &meta, &mk_buildings(&pb)).unwrap();

    let r1 = std::fs::read(&a1).unwrap();
    let r2 = std::fs::read(&a2).unwrap();
    let rb = std::fs::read(&b1).unwrap();
    assert_eq!(r1, r2, "带照片消防报告同目录连续两次导出必须逐字节一致");
    assert_eq!(r1, rb, "带照片消防报告独立冷缓存重新生成缩略图后也必须逐字节一致");

    // 确认报告真的嵌入了照片（防止空路径假阳性通过）
    let entries = zip_entry_names_and_bytes(&a1);
    let media: Vec<_> = entries.iter().filter(|(n, _)| n.starts_with("word/media/")).collect();
    assert_eq!(media.len(), 5, "5 张照片应全部嵌入报告，实际 {} 个媒体", media.len());
    assert!(media.iter().all(|(_, b)| b.len() > 200), "嵌入的 JPEG 不应为空或占位图");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tenant_report_with_real_photos_is_byte_identical_across_runs() {
    let root = tmpdir("tenant");
    let pa = root.join("pa");
    let pb = root.join("pb");
    for d in [&pa, &pb] {
        write_photo(d, "1.jpg", 480, 640, 5);
        write_photo(d, "2.jpg", 640, 480, 17);
        write_photo(d, "3.jpg", 380, 380, 31);
    }
    let meta = ReportMeta {
        title: "承租单位消防安全月检查汇总报告".into(),
        month_label: "2026年12月".into(),
        subtitle: String::new(),
        cover_rows: vec![("项目名称".into(), "测试项目".into()), ("检查月份".into(), "2026年12月".into())],
    };
    let mk = |dir: &Path| {
        vec![ReportTenant {
            name: "一号食堂".into(),
            date: "2026-12-18".into(),
            status: "异常".into(),
            problems: vec!["灭火器过期".into()],
            advice: "1. 立即更换灭火器".into(),
            photo_dir: dir.to_path_buf(),
            removed: false,
        }]
    };
    let a1 = root.join("t1.docx");
    let a2 = root.join("t2.docx");
    let b1 = root.join("t3.docx");
    write_tenant_report(&a1, &meta, &mk(&pa)).unwrap();
    write_tenant_report(&a2, &meta, &mk(&pa)).unwrap();
    write_tenant_report(&b1, &meta, &mk(&pb)).unwrap();

    assert_eq!(std::fs::read(&a1).unwrap(), std::fs::read(&a2).unwrap(), "带照片承租报告两次导出必须逐字节一致");
    assert_eq!(std::fs::read(&a1).unwrap(), std::fs::read(&b1).unwrap(), "带照片承租报告冷缓存重建也必须逐字节一致");
    let entries = zip_entry_names_and_bytes(&a1);
    assert!(entries.iter().filter(|(n, _)| n.starts_with("word/media/")).count() >= 3, "承租报告应嵌入 3 张照片");
    let _ = std::fs::remove_dir_all(&root);
}
