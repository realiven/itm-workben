//! 审计确认 Bug 的导出回归测试（纯 Rust 生成/读取 zip 字节，不调用 Word/Excel COM 或任何外部 Office 程序）：
//! - P1-3：同 stem 不同扩展名（`a.jpg` 与 `a.png`）报告缓存互不删除/串图，缓存被外部并发清理也不失败；
//!         导出失败（如 rename 失败）绝不残留 `.docx.tmp`；同数据多次/冷热缓存导出逐字节一致（红线 10）。
//! - P1-4：`1.jpg`/`01.jpg` 等自然序并列文件名有确定决胜顺序，不受 `read_dir` / 文件创建顺序影响，
//!         Word 与 Excel 含照片导出跨目录创建顺序逐字节完全一致。

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use itm_docs::legacy_report::{
    write_fire_report, write_tenant_report, ReportBuilding, ReportMeta, ReportSystem, ReportTenant,
};
use itm_docs::{
    display_portrait_jpeg, write_tenant_ledger_docx_with_photos, write_tenant_ledger_xlsx_with_photos,
    TenantLedgerRow, TenantPhotoGroup,
};

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!(
        "audit-export-{}-{}-{}",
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

fn jpeg_bytes(w: u32, h: u32, f: impl Fn(u32, u32) -> image::Rgb<u8>, quality: u8) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, y| f(x, y));
    let mut buf = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality)
        .encode(&img, w, h, image::ExtendedColorType::Rgb8)
        .unwrap();
    buf.into_inner()
}

fn png_bytes(w: u32, h: u32, f: impl Fn(u32, u32) -> image::Rgb<u8>) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, y| f(x, y));
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, image::ImageFormat::Png)
        .unwrap();
    buf.into_inner()
}

fn write_same_stem_pair(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    // a.jpg：红色调 1200×900；a.png：蓝色调 900×1200（源尺寸、编码格式、文件长度均不同）。
    let jpg = jpeg_bytes(1200, 900, |x, y| image::Rgb([230, ((x + y) % 40) as u8, 18]), 90);
    let png = png_bytes(900, 1200, |x, y| image::Rgb([12, ((x * 2 + y) % 50) as u8, 235]));
    std::fs::write(dir.join("a.jpg"), jpg).unwrap();
    std::fs::write(dir.join("a.png"), png).unwrap();
}

fn report_meta() -> ReportMeta {
    ReportMeta {
        title: "消 防 设 施 维 保 实 测 记 录".into(),
        month_label: "2026年12月".into(),
        subtitle: "建筑消防设施月度检查".into(),
        cover_rows: vec![("项目名称".into(), "审计回归测试".into())],
    }
}

fn buildings(dir: &Path) -> Vec<ReportBuilding> {
    vec![ReportBuilding {
        name: "1#公寓".into(),
        date: "2026-12-20".into(),
        date_note: String::new(),
        systems: vec![ReportSystem {
            name: "消火栓系统".into(),
            ok: false,
            findings: vec!["箱门损坏".into()],
        }],
        handling: "已报修".into(),
        photo_dir: dir.to_path_buf(),
    }]
}

fn tenants(dir: &Path) -> Vec<ReportTenant> {
    vec![ReportTenant {
        name: "一号食堂".into(),
        date: "2026-12-20".into(),
        status: "异常".into(),
        problems: vec!["灭火器过期".into()],
        advice: "立即更换".into(),
        photo_dir: dir.to_path_buf(),
        removed: false,
    }]
}

fn zip_entry_bytes(path: &Path, name: &str) -> Vec<u8> {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut buf = Vec::new();
    z.by_name(name).unwrap().read_to_end(&mut buf).unwrap();
    buf
}

fn zip_media_names(path: &Path, prefix: &str) -> Vec<String> {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut names: Vec<String> = (0..z.len())
        .map(|i| z.by_index(i).unwrap().name().to_string())
        .filter(|n| n.starts_with(prefix) && !n.ends_with('/'))
        .collect();
    names.sort();
    names
}

fn assert_red_then_blue(first: &[u8], second: &[u8]) {
    assert_ne!(first, second, "两张不同源照片嵌入字节绝不能相同（防串图/互覆盖）");
    let im1 = image::load_from_memory(first).unwrap().to_rgb8();
    let im2 = image::load_from_memory(second).unwrap().to_rgb8();
    let mean = |img: &image::RgbImage| -> (f64, f64, f64) {
        let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
        for p in img.pixels() {
            r += u64::from(p[0]);
            g += u64::from(p[1]);
            b += u64::from(p[2]);
        }
        let n = f64::from(img.width()) * f64::from(img.height());
        (r as f64 / n, g as f64 / n, b as f64 / n)
    };
    let (r1, _, b1) = mean(&im1);
    let (r2, _, b2) = mean(&im2);
    assert!(r1 > 180.0 && b1 < 70.0, "第 1 张应为 a.jpg 红色调，实际均值 R={r1:.1} B={b1:.1}");
    assert!(b2 > 180.0 && r2 < 70.0, "第 2 张应为 a.png 蓝色调，实际均值 R={r2:.1} B={b2:.1}");
}

#[test]
fn fire_and_tenant_report_same_stem_jpg_png_both_embedded_distinct_and_byte_stable() {
    let root = tmpdir("same-stem");
    let pa = root.join("pa");
    let pb = root.join("pb");
    write_same_stem_pair(&pa);
    write_same_stem_pair(&pb);
    assert_ne!(
        std::fs::read(pa.join("a.jpg")).unwrap().len(),
        std::fs::read(pa.join("a.png")).unwrap().len(),
        "前置确认：两张源照片文件长度不同"
    );

    // 1) 消防报告：连续两次（冷/热缓存）+ 全新独立目录（冷缓存）三次导出全部成功且逐字节一致。
    let a1 = root.join("fire_a1.docx");
    let a2 = root.join("fire_a2.docx");
    let b1 = root.join("fire_b1.docx");
    write_fire_report(&a1, &report_meta(), &buildings(&pa)).expect("含 a.jpg+a.png 首次导出必须成功");
    write_fire_report(&a2, &report_meta(), &buildings(&pa)).expect("含 a.jpg+a.png 二次导出必须成功");
    write_fire_report(&b1, &report_meta(), &buildings(&pb)).expect("独立目录冷缓存导出必须成功");
    let ra1 = std::fs::read(&a1).unwrap();
    assert_eq!(ra1, std::fs::read(&a2).unwrap(), "同数据两次消防报告导出必须逐字节一致");
    assert_eq!(ra1, std::fs::read(&b1).unwrap(), "冷缓存独立重生成也必须与热缓存逐字节一致");

    let media = zip_media_names(&a1, "word/media/");
    assert_eq!(media.len(), 2, "a.jpg 与 a.png 都应嵌入报告，实际媒体列表 {media:?}");
    let img1 = zip_entry_bytes(&a1, "word/media/image1.jpeg");
    let img2 = zip_entry_bytes(&a1, "word/media/image2.jpeg");
    assert_red_then_blue(&img1, &img2);
    // 嵌入字节必须与各源照片按报告参数直接压缩的结果完全一致（防嵌错缓存图）。
    let exp1 = display_portrait_jpeg(&pa.join("a.jpg"), 900, 1200, 86).unwrap().0;
    let exp2 = display_portrait_jpeg(&pa.join("a.png"), 900, 1200, 86).unwrap().0;
    assert_eq!(img1, exp1, "image1 应对应 a.jpg");
    assert_eq!(img2, exp2, "image2 应对应 a.png");

    // 2) 承租报告同样覆盖同 stem 场景（承租缓存生成 + 明细嵌入两条路径）。
    let t1 = root.join("tenant_a1.docx");
    let t2 = root.join("tenant_a2.docx");
    write_tenant_report(&t1, &report_meta(), &tenants(&pa)).expect("承租报告同 stem 导出必须成功");
    write_tenant_report(&t2, &report_meta(), &tenants(&pa)).expect("承租报告同 stem 二次导出必须成功");
    assert_eq!(
        std::fs::read(&t1).unwrap(),
        std::fs::read(&t2).unwrap(),
        "同数据两次承租报告导出必须逐字节一致"
    );
    let tmedia = zip_media_names(&t1, "word/media/");
    assert_eq!(tmedia.len(), 2, "承租报告也应嵌入两张照片，实际 {tmedia:?}");
    let timg1 = zip_entry_bytes(&t1, "word/media/timage1.jpeg");
    let timg2 = zip_entry_bytes(&t1, "word/media/timage2.jpeg");
    assert_red_then_blue(&timg1, &timg2);

    let _ = std::fs::remove_dir_all(&root);
}

/// 断言目录树中不存在任何 `.tmp` 后缀残留文件。
fn assert_no_tmp_files(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() {
            assert_no_tmp_files(&p);
        } else {
            assert!(
                !p.file_name().unwrap_or_default().to_string_lossy().ends_with(".tmp"),
                "发现残留 .tmp 文件：{}",
                p.display()
            );
        }
    }
}

#[test]
fn export_failure_never_leaves_tmp_files_behind() {
    let root = tmpdir("tmp-cleanup");
    let pa = root.join("pa");
    write_same_stem_pair(&pa);

    // 预置与目标文件同名、且非空的目录，使 Windows 上 fs::rename(tmp, target) 必定失败。
    for name in ["fire-blocked.docx", "tenant-blocked.docx", "ledger-blocked.docx", "ledger-blocked.xlsx"] {
        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("keep.txt"), b"occupied").unwrap();
    }

    assert!(
        write_fire_report(&root.join("fire-blocked.docx"), &report_meta(), &buildings(&pa)).is_err(),
        "消防报告目标为已占用目录时必须返回 Err"
    );
    assert!(
        write_tenant_report(&root.join("tenant-blocked.docx"), &report_meta(), &tenants(&pa)).is_err(),
        "承租报告目标为已占用目录时必须返回 Err"
    );

    let rows = sample_ledger_rows();
    let groups = vec![TenantPhotoGroup { tenant: "一号食堂".into(), dir: pa.clone() }];
    assert!(
        write_tenant_ledger_docx_with_photos(&root.join("ledger-blocked.docx"), "台账", "单位：测试", &rows, &groups)
            .is_err(),
        "台账 Word 目标为已占用目录时必须返回 Err"
    );
    assert!(
        write_tenant_ledger_xlsx_with_photos(&root.join("ledger-blocked.xlsx"), &rows, &groups).is_err(),
        "台账 Excel 目标为已占用目录时必须返回 Err"
    );

    for name in ["fire-blocked.docx.tmp", "tenant-blocked.docx.tmp", "ledger-blocked.docx.tmp", "ledger-blocked.xlsx.tmp"] {
        assert!(!root.join(name).exists(), "失败导出不得残留 {name}");
    }
    assert_no_tmp_files(&root);

    // 目标目录预置保持完好，未被破坏或误删。
    assert!(root.join("fire-blocked.docx/keep.txt").is_file());
    assert!(root.join("tenant-blocked.docx/keep.txt").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

fn sample_ledger_rows() -> Vec<TenantLedgerRow> {
    vec![
        TenantLedgerRow {
            seq: 1,
            tenant: "一号食堂".into(),
            dept: String::new(),
            date: "2026-12-19".into(),
            item: "消防安全".into(),
            hazard: "一号食堂：灭火器过期".into(),
            level: "中".into(),
            measure: "更换".into(),
            deadline: "7日".into(),
            owner: String::new(),
            result: String::new(),
            close_date: String::new(),
            remark: String::new(),
        },
        TenantLedgerRow {
            seq: 2,
            tenant: "一号食堂".into(),
            dept: String::new(),
            date: "2026-12-19".into(),
            item: "消防安全".into(),
            hazard: "一号食堂：疏散指示不亮".into(),
            level: "低".into(),
            measure: "维修".into(),
            deadline: "7日".into(),
            owner: String::new(),
            result: String::new(),
            close_date: String::new(),
            remark: String::new(),
        },
    ]
}

#[test]
fn natural_tiebreak_word_and_excel_byte_identical_across_creation_orders() {
    let root = tmpdir("natural-order");
    let d1 = root.join("d1");
    let d2 = root.join("d2");
    std::fs::create_dir_all(&d1).unwrap();
    std::fs::create_dir_all(&d2).unwrap();

    // 每个文件名对应固定字节内容（内容 A/B/C/D 固定，与创建顺序无关），`1.jpg` 与 `01.jpg` 自然键相同。
    let contents: Vec<(&str, Vec<u8>)> = vec![
        ("1.jpg", jpeg_bytes(120, 80, |_x, y| image::Rgb([220, (y % 60) as u8, 30]), 88)),
        ("01.jpg", jpeg_bytes(100, 150, |x, _y| image::Rgb([30, (x % 50) as u8, 210]), 92)),
        ("IMG_2.jpg", jpeg_bytes(90, 140, |x, y| image::Rgb([20, 180, ((x + y) % 90) as u8]), 85)),
        ("IMG_02.png", png_bytes(110, 110, |x, y| image::Rgb([170, 30, ((x + y) % 80) as u8]))),
    ];

    // 目录 1 按正序创建；目录 2 按逆序创建。
    for (name, bytes) in &contents {
        std::fs::write(d1.join(name), bytes).unwrap();
    }
    for (name, bytes) in contents.iter().rev() {
        std::fs::write(d2.join(name), bytes).unwrap();
    }
    for (name, bytes) in &contents {
        assert_eq!(&std::fs::read(d1.join(name)).unwrap(), bytes);
        assert_eq!(&std::fs::read(d2.join(name)).unwrap(), bytes, "两目录同名文件内容必须完全一致");
    }
    assert_ne!(contents[0].1.len(), contents[1].1.len(), "1.jpg 与 01.jpg 内容长度不同，顺序若漂移会直接改变 zip");

    let rows = sample_ledger_rows();
    let g1 = vec![TenantPhotoGroup { tenant: "一号食堂".into(), dir: d1.clone() }];
    let g2 = vec![TenantPhotoGroup { tenant: "一号食堂".into(), dir: d2.clone() }];

    // Word：两次导出产物逐字节完全一致。
    let w1 = root.join("order1.docx");
    let w2 = root.join("order2.docx");
    write_tenant_ledger_docx_with_photos(&w1, "测试台账", "单位：测试", &rows, &g1).unwrap();
    write_tenant_ledger_docx_with_photos(&w2, "测试台账", "单位：测试", &rows, &g2).unwrap();
    assert_eq!(
        std::fs::read(&w1).unwrap(),
        std::fs::read(&w2).unwrap(),
        "不同创建顺序下 Word 含照片导出必须逐字节完全一致"
    );

    // 精确核对 Word 内嵌照片顺序：01.jpg、1.jpg（并列由完整文件名决胜，'0'<'1'）→ IMG_2.jpg → IMG_02.png。
    let expected_names = ["01.jpg", "1.jpg", "IMG_2.jpg", "IMG_02.png"];
    for (idx, expected_file) in expected_names.iter().enumerate() {
        let expected_jpeg = display_portrait_jpeg(&d1.join(expected_file), 2380, 2380, 86).unwrap().0;
        let actual = zip_entry_bytes(&w1, &format!("word/media/limage{}.jpeg", idx + 1));
        assert_eq!(
            actual, expected_jpeg,
            "第 {} 张内嵌图应对应 {}（自然序+决胜顺序不能乱）",
            idx + 1,
            expected_file
        );
    }
    assert_eq!(zip_media_names(&w1, "word/media/").len(), 4);

    // Excel：两次导出产物逐字节完全一致。
    let x1 = root.join("order1.xlsx");
    let x2 = root.join("order2.xlsx");
    write_tenant_ledger_xlsx_with_photos(&x1, &rows, &g1).unwrap();
    write_tenant_ledger_xlsx_with_photos(&x2, &rows, &g2).unwrap();
    assert_eq!(
        std::fs::read(&x1).unwrap(),
        std::fs::read(&x2).unwrap(),
        "不同创建顺序下 Excel 含照片导出必须逐字节完全一致"
    );
    assert_eq!(zip_media_names(&x1, "xl/media/").len(), 4);

    let _ = std::fs::remove_dir_all(&root);
}
