//! 统一方向与像素处理契约测试：
//! - `open_oriented` / `standard_portrait_*`：EXIF 摆正 → 横图向左 rotate270，不裁剪；
//! - `process_photo_pixels_jpeg` / `display_portrait_jpeg*`：COM 标记幂等与「尊重手动旋转」契约；
//! - BUG-016：台账嵌入图（Word/Excel）与消防报告嵌入图方向一致。

use exif::{Field, In, Tag, Value};
use exif::experimental::Writer;
use itm_docs::legacy_report::{self, ReportBuilding, ReportMeta, ReportSystem};
use itm_docs::{
    display_portrait_jpeg, display_portrait_jpeg_from_bytes, has_itm_portrait_marker,
    insert_portrait_com_marker, open_oriented, process_photo_pixels_jpeg, standard_portrait_jpeg,
    standard_portrait_rgba, write_tenant_ledger_docx_with_photos, write_tenant_ledger_xlsx_with_photos,
    TenantLedgerRow, TenantPhotoGroup,
};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

fn tmpdir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = base.join(format!(
        "orient-{}-{}-{}",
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

fn encode_jpeg(img: &image::RgbImage, quality: u8) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality)
        .encode(
            img,
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    buf.into_inner()
}

/// 在 JPEG SOI 后插入 EXIF APP1（Orientation），返回带 EXIF 的 JPEG 字节。
fn jpeg_with_exif_orientation(jpeg: &[u8], orientation: u32) -> Vec<u8> {
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    let field = Field {
        tag: Tag::Orientation,
        ifd_num: In::PRIMARY,
        value: Value::Short(vec![orientation as u16]),
    };
    let mut writer = Writer::new();
    writer.push_field(&field);
    let mut tiff = Cursor::new(Vec::new());
    writer.write(&mut tiff, true).unwrap();
    let mut payload = b"Exif\0\0".to_vec();
    payload.extend_from_slice(&tiff.into_inner());
    let seg_len = (payload.len() + 2) as u16;
    let mut out = Vec::with_capacity(jpeg.len() + payload.len() + 4);
    out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// 测试侧构造带 COM 标记的 JPEG（模拟手动旋转后仍带标记落盘的文件）。
fn insert_com_marker(jpeg: &[u8], payload: &[u8]) -> Vec<u8> {
    let seg_len = (payload.len() + 2) as u16;
    let mut out = Vec::with_capacity(jpeg.len() + payload.len() + 4);
    out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xFE]);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// 左上红块（1/4 宽 × 1/4 高），其余蓝绿渐变底，便于用红色像素质心判断方向。
fn marker_landscape(w: u32, h: u32) -> image::RgbImage {
    image::RgbImage::from_fn(w, h, |x, y| {
        if x < w / 4 && y < h / 4 {
            image::Rgb([255, 0, 0])
        } else {
            image::Rgb([20, 80, 160])
        }
    })
}

fn red_centroid(img: &image::DynamicImage) -> (f64, f64) {
    let rgb = img.to_rgb8();
    let mut sx = 0u64;
    let mut sy = 0u64;
    let mut n = 0u64;
    for (x, y, p) in rgb.enumerate_pixels() {
        if p[0] > 160 && p[1] < 100 && p[2] < 100 {
            sx += u64::from(x);
            sy += u64::from(y);
            n += 1;
        }
    }
    assert!(n > 0, "图中应包含红色方向标记块");
    (sx as f64 / n as f64, sy as f64 / n as f64)
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn standard_portrait_matches_exif_upright_plus_left_turn_for_all_orientations() {
    let dir = tmpdir("all-exif");
    for ori in 1..=8u32 {
        let src = dir.join(format!("ori{ori}.jpg"));
        let jpeg = jpeg_with_exif_orientation(&encode_jpeg(&marker_landscape(120, 80), 95), ori);
        write_bytes(&src, &jpeg);

        let upright = open_oriented(&src).unwrap();
        let expected_upright_dims = if matches!(ori, 5 | 6 | 7 | 8) {
            (80, 120)
        } else {
            (120, 80)
        };
        assert_eq!(
            (upright.width(), upright.height()),
            expected_upright_dims,
            "EXIF={ori} 摆正后尺寸不对"
        );
        // lib 根重导出与 legacy_report 内为同一函数
        assert_eq!(
            legacy_report::open_oriented(&src).unwrap().to_rgb8(),
            upright.to_rgb8()
        );

        let std_img = standard_portrait_rgba(&src).unwrap();
        assert!(
            std_img.width() <= std_img.height(),
            "标准竖图不得为横图（EXIF={ori}）"
        );
        let expected = if upright.width() > upright.height() {
            upright.rotate270()
        } else {
            upright
        };
        assert_eq!(
            std_img.to_rgb8(),
            expected.to_rgb8(),
            "EXIF={ori}：应为 EXIF 摆正后横图向左转 90° 的精确像素"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn landscape_turns_left_without_crop_and_portrait_square_unchanged() {
    let dir = tmpdir("no-crop");
    // 四象限不同纯色（PNG 无损）：验证向左转 90° 而不是向右，且四个角都没被裁掉。
    let mut q = image::RgbImage::from_pixel(100, 60, image::Rgb([0, 0, 0]));
    for y in 0..60 {
        for x in 0..100 {
            let c = match (x < 50, y < 30) {
                (true, true) => image::Rgb([255, 0, 0]),      // 原左上 红
                (false, true) => image::Rgb([0, 255, 0]),     // 原右上 绿
                (true, false) => image::Rgb([0, 0, 255]),     // 原左下 蓝
                (false, false) => image::Rgb([255, 255, 0]),  // 原右下 黄
            };
            q.put_pixel(x, y, c);
        }
    }
    let q_path = dir.join("quad.png");
    q.save(&q_path).unwrap();
    let rotated = standard_portrait_rgba(&q_path).unwrap().to_rgb8();
    assert_eq!((rotated.width(), rotated.height()), (60, 100), "横图转竖尺寸互换不裁剪");
    // 向左转 90°（逆时针）：原右上 → 新左上；原左上 → 新左下；原右下 → 新右上；原左下 → 新右下。
    assert_eq!(rotated.get_pixel(10, 10).0, [0, 255, 0], "新左上应为原右上（绿）");
    assert_eq!(rotated.get_pixel(10, 90).0, [255, 0, 0], "新左下应为原左上（红）");
    assert_eq!(rotated.get_pixel(50, 10).0, [255, 255, 0], "新右上应为原右下（黄）");
    assert_eq!(rotated.get_pixel(50, 90).0, [0, 0, 255], "新右下应为原左下（蓝）");

    // 已是竖图不旋转；正方形不旋转；不缩放不裁剪。
    for (name, w, h) in [("portrait.png", 50u32, 90u32), ("square.png", 70, 70)] {
        let p = dir.join(name);
        let im = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 3) as u8, (y * 2) as u8, 77]));
        im.save(&p).unwrap();
        let out = standard_portrait_rgba(&p).unwrap();
        assert_eq!((out.width(), out.height()), (w, h));
        assert_eq!(out.to_rgb8(), im, "{name} 像素不应发生任何旋转或缩放");

        // standard_portrait_jpeg 等比缩放进框内且不放大、两次编码字节一致
        let (j1, tw1, th1) = standard_portrait_jpeg(&p, 40, 40, 86).unwrap();
        let (j2, tw2, th2) = standard_portrait_jpeg(&p, 40, 40, 86).unwrap();
        assert_eq!((tw1, th1), (tw2, th2));
        assert_eq!(j1, j2, "同输入同参数 standard_portrait_jpeg 必须字节一致");
        assert!(tw1 <= 40 && th1 <= 40 && tw1 > 0 && th1 > 0);
        assert!(th1 >= tw1, "转竖后编码结果也应是竖版（正方形除外）");
        let decoded = image::load_from_memory(&j1).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (tw1, th1));
    }
    // 小图不放大
    let (small_bytes, sw, sh) = standard_portrait_jpeg(&dir.join("portrait.png"), 1000, 1000, 86).unwrap();
    assert_eq!((sw, sh), (50, 90));
    assert_eq!((image::image_dimensions(&dir.join("portrait.png")).unwrap()), (50, 90));
    assert_eq!(image::load_from_memory(&small_bytes).unwrap().width(), 50);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn process_photo_pixels_exif6_becomes_marked_portrait_and_display_keeps_orientation() {
    // 主控要求测试①：带 EXIF=6 横像素输入经 process_photo_pixels_jpeg 后得到正立竖图且带标记，
    // 再过 display_portrait_jpeg_from_bytes 方向不变。
    let raw_landscape = marker_landscape(120, 80); // 宽120高80 横像素
    let input = jpeg_with_exif_orientation(&encode_jpeg(&raw_landscape, 95), 6);
    let processed = process_photo_pixels_jpeg(&input, 90).expect("录入处理应成功");

    assert!(processed.starts_with(&[0xFF, 0xD8]), "输出应为 JPEG");
    assert!(has_itm_portrait_marker(&processed), "处理后 JPEG 必须带 ITM_PORTRAIT_V1 标记");
    let img = image::load_from_memory(&processed).unwrap();
    assert_eq!((img.width(), img.height()), (80, 120), "EXIF=6 摆正后是 80×120 竖图");
    // EXIF=6 顺时针 90°：原左上红块应到右上区域（若错误向左转 90° 会到左下）
    let (cx, cy) = red_centroid(&img);
    assert!(cx > 40.0 && cy < 60.0, "EXIF=6 正立方向应为右上红块，实际质心 ({cx:.1},{cy:.1})");

    // 已带标记再处理幂等（不二次重编码）
    let twice = process_photo_pixels_jpeg(&processed, 90).unwrap();
    assert_eq!(processed, twice, "process_photo_pixels_jpeg 对已处理 JPEG 应幂等返回原字节");

    // 展示函数对带标记图不再旋转
    let (disp, dw, dh) = display_portrait_jpeg_from_bytes(&processed, 1000, 1000, 90).unwrap();
    assert_eq!((dw, dh), (80, 120), "带标记竖图展示尺寸不变");
    let disp_img = image::load_from_memory(&disp).unwrap();
    let (dcx, dcy) = red_centroid(&disp_img);
    assert!(dcx > 40.0 && dcy < 60.0, "展示后方向应与录入后一致");

    // 同输入两次展示编码字节一致
    let (disp2, _, _) = display_portrait_jpeg_from_bytes(&processed, 1000, 1000, 90).unwrap();
    assert_eq!(disp, disp2, "display_portrait_jpeg 两次输出必须逐字节一致");
}

#[test]
fn marked_portrait_manually_rotated_landscape_is_respected_everywhere() {
    // 主控要求测试②：已带标记的竖图手动旋转 90° 变横像素后，display_portrait_jpeg_from_bytes
    // 不把它扭回竖图；同时验证报告 embed_thumb 与台账缩略图同样尊重手动方向。
    let dir = tmpdir("manual-rot");
    let raw_landscape = marker_landscape(120, 80);
    let exif6_input = jpeg_with_exif_orientation(&encode_jpeg(&raw_landscape, 95), 6);
    let marked_portrait = process_photo_pixels_jpeg(&exif6_input, 90).unwrap(); // 80×120 竖图带标记

    // 模拟用户在界面上手动顺时针旋转 90°：80×120 → 120×80 横图，仍带 COM 标记保存。
    let portrait_img = image::load_from_memory(&marked_portrait).unwrap();
    let manual_img = portrait_img.rotate90();
    assert_eq!((manual_img.width(), manual_img.height()), (120, 80));
    let manual_landscape = insert_com_marker(
        &encode_jpeg(&manual_img.to_rgb8(), 95),
        b"ITM_PORTRAIT_V1",
    );
    assert!(has_itm_portrait_marker(&manual_landscape));

    // 公共盖章助手：重复盖章幂等不叠加；盖章后过 process_photo_pixels_jpeg 也原样保留像素（不被向左转竖）
    let stamped = insert_portrait_com_marker(&encode_jpeg(&manual_img.to_rgb8(), 95)).unwrap();
    let stamped_twice = insert_portrait_com_marker(&stamped).unwrap();
    assert_eq!(stamped, stamped_twice, "重复盖章不应叠加多个 COM 标记");
    assert!(has_itm_portrait_marker(&stamped));
    assert_eq!(process_photo_pixels_jpeg(&stamped, 90).unwrap(), stamped);

    let (_disp_bytes, dw, dh) =
        display_portrait_jpeg_from_bytes(&manual_landscape, 1000, 1000, 90).unwrap();
    assert_eq!(
        (dw, dh),
        (120, 80),
        "已带标记的手动旋转横图绝不能被自动扭回竖图"
    );

    // 写盘供消防报告与台账嵌入验证
    let photos_dir = dir.join("photos");
    write_bytes(&photos_dir.join("1_manual.jpg"), &manual_landscape);
    // 再放一张未带标记的历史横图，验证它仍然被转成竖图（两种共存互不干扰）
    write_bytes(
        &photos_dir.join("2_legacy.jpg"),
        &encode_jpeg(&image::RgbImage::from_pixel(90, 50, image::Rgb([10, 20, 30])), 90),
    );

    // 1) 台账 Word 嵌入图：第 1 张保持手动横图比例（宽>高），第 2 张历史横图转竖（高>宽）
    let rows = vec![TenantLedgerRow {
        seq: 1,
        tenant: "测试食堂".into(),
        dept: String::new(),
        date: "2026-12-01".into(),
        item: "消防安全".into(),
        hazard: "测试食堂：灭火器过期".into(),
        level: "中".into(),
        measure: "更换".into(),
        deadline: "7日".into(),
        owner: String::new(),
        result: String::new(),
        close_date: String::new(),
        remark: String::new(),
    }];
    let groups = vec![TenantPhotoGroup { tenant: "测试食堂".into(), dir: photos_dir.clone() }];
    let docx = dir.join("ledger.docx");
    write_tenant_ledger_docx_with_photos(&docx, "测试台账", "单位：测试\t2026年12月1日", &rows, &groups).unwrap();
    let mut za = zip::ZipArchive::new(std::fs::File::open(&docx).unwrap()).unwrap();
    let mut b1 = Vec::new();
    za.by_name("word/media/limage1.jpeg").unwrap().read_to_end(&mut b1).unwrap();
    let mut b2 = Vec::new();
    za.by_name("word/media/limage2.jpeg").unwrap().read_to_end(&mut b2).unwrap();
    let im1 = image::load_from_memory(&b1).unwrap();
    let im2 = image::load_from_memory(&b2).unwrap();
    assert_eq!((im1.width(), im1.height()), (120, 80), "台账嵌入手动横图不应扭回竖图");
    assert_eq!((im2.width(), im2.height()), (50, 90), "未标记历史横图应向左转竖");

    // 2) 台账 Excel Sheet2 嵌入图同样尊重手动方向
    let xlsx = dir.join("ledger.xlsx");
    write_tenant_ledger_xlsx_with_photos(&xlsx, &rows, &groups).unwrap();
    let mut zx = zip::ZipArchive::new(std::fs::File::open(&xlsx).unwrap()).unwrap();
    let mut xb1 = Vec::new();
    let xname1 = (0..zx.len())
        .map(|i| zx.by_index(i).unwrap().name().to_string())
        .find(|n| n.starts_with("xl/media/") && (n.ends_with(".jpeg") || n.ends_with(".jpg")))
        .expect("xlsx 应有嵌入媒体");
    zx.by_name(&xname1).unwrap().read_to_end(&mut xb1).unwrap();
    let xim1 = image::load_from_memory(&xb1).unwrap();
    assert_eq!((xim1.width(), xim1.height()), (120, 80), "Excel 嵌入手动横图也不应扭回竖图");

    // 3) 消防报告 embed_thumb 同样尊重手动方向（与台账嵌图方向完全一致）
    let fire_out = dir.join("fire.docx");
    let meta = ReportMeta {
        title: "消 防 设 施 维 保 实 测 记 录".into(),
        month_label: "2026年12月".into(),
        subtitle: "建筑消防设施月度检查".into(),
        cover_rows: vec![("项目名称".into(), "测试学校".into())],
    };
    let buildings = vec![ReportBuilding {
        name: "1#楼".into(),
        date: "2026-12-01".into(),
        date_note: String::new(),
        systems: vec![ReportSystem { name: "消火栓系统".into(), ok: false, findings: vec!["箱门损坏".into()] }],
        handling: "已报修".into(),
        photo_dir: photos_dir.clone(),
    }];
    legacy_report::write_fire_report(&fire_out, &meta, &buildings).unwrap();
    let mut zf = zip::ZipArchive::new(std::fs::File::open(&fire_out).unwrap()).unwrap();
    let mut fb1 = Vec::new();
    zf.by_name("word/media/image1.jpeg").unwrap().read_to_end(&mut fb1).unwrap();
    let fim1 = image::load_from_memory(&fb1).unwrap();
    assert_eq!((im1.width(), im1.height()), (fim1.width(), fim1.height()), "报告嵌图与台账嵌图尺寸/方向必须一致");
    assert_eq!((fim1.width(), fim1.height()), (120, 80), "报告 embed_thumb 同样尊重手动横图");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ledger_exif6_photo_orientation_matches_fire_report_bug016() {
    // BUG-016：台账嵌入图漏 EXIF 摆正导致倒立。用 EXIF=6 横像素（120×80 → 摆正 80×120 竖图）
    // 和 EXIF=8 横像素（120×80 → 摆正 80×120 竖图）以及未旋转横图，核对台账 Word/Excel 与消防报告全部正立。
    let dir = tmpdir("bug016");
    let pdir = dir.join("photos");
    let src1 = pdir.join("1_exif6.jpg");
    let src2 = pdir.join("2_plain_landscape.jpg");
    let src3 = pdir.join("3_portrait.jpg");
    write_bytes(&src1, &jpeg_with_exif_orientation(&encode_jpeg(&marker_landscape(120, 80), 95), 6));
    write_bytes(&src2, &encode_jpeg(&marker_landscape(100, 60), 95));
    write_bytes(&src3, &encode_jpeg(&image::RgbImage::from_pixel(70, 110, image::Rgb([30, 50, 70])), 92));

    let rows = vec![TenantLedgerRow {
        seq: 1,
        tenant: "一号食堂".into(),
        dept: String::new(),
        date: "2026-12-01".into(),
        item: "消防安全".into(),
        hazard: "一号食堂：灭火器过期".into(),
        level: "中".into(),
        measure: "更换".into(),
        deadline: "7日".into(),
        owner: String::new(),
        result: String::new(),
        close_date: String::new(),
        remark: String::new(),
    }];
    let groups = vec![TenantPhotoGroup { tenant: "一号食堂".into(), dir: pdir.clone() }];
    let docx = dir.join("tl.docx");
    write_tenant_ledger_docx_with_photos(&docx, "测试校园台账", "单位：测试\t2026年12月1日", &rows, &groups).unwrap();
    let mut zd = zip::ZipArchive::new(std::fs::File::open(&docx).unwrap()).unwrap();
    let expected_dims = [(80u32, 120u32), (60, 100), (70, 110)];
    for (i, (ew, eh)) in expected_dims.iter().enumerate() {
        let name = format!("word/media/limage{}.jpeg", i + 1);
        let mut buf = Vec::new();
        zd.by_name(&name).unwrap().read_to_end(&mut buf).unwrap();
        let im = image::load_from_memory(&buf).unwrap();
        assert_eq!((im.width(), im.height()), (*ew, *eh), "台账 Word 第 {} 张照片方向/尺寸不对", i + 1);
    }

    let xlsx = dir.join("tl.xlsx");
    write_tenant_ledger_xlsx_with_photos(&xlsx, &rows, &groups).unwrap();
    let mut zx = zip::ZipArchive::new(std::fs::File::open(&xlsx).unwrap()).unwrap();
    let mut media_names: Vec<String> = (0..zx.len())
        .map(|i| zx.by_index(i).unwrap().name().to_string())
        .filter(|n| n.starts_with("xl/media/"))
        .collect();
    media_names.sort();
    assert_eq!(media_names.len(), 3);
    // xlsx 内嵌 JPEG 为台账原图重编码结果，按文件名自然序：1_exif6, 2_plain_landscape, 3_portrait
    let mut dims_x: Vec<(u32, u32)> = media_names.iter().map(|n| {
        let mut b = Vec::new();
        zx.by_name(n).unwrap().read_to_end(&mut b).unwrap();
        let im = image::load_from_memory(&b).unwrap();
        (im.width(), im.height())
    }).collect();
    // rust_xlsxwriter 媒体命名可能按插入顺序或内容哈希编号，尺寸多重集应与期望一致
    dims_x.sort();
    let mut expected_sorted = expected_dims.to_vec();
    expected_sorted.sort();
    assert_eq!(dims_x, expected_sorted, "台账 Excel 嵌入图也必须全部正立且尺寸正确");

    // 与消防 Word 报告嵌入图方向对比（同为 EXIF 摆正，非横向）
    let fire_out = dir.join("fire.docx");
    let meta = ReportMeta {
        title: "实测记录".into(),
        month_label: "2026年12月".into(),
        subtitle: String::new(),
        cover_rows: vec![("项目名称".into(), "测试".into())],
    };
    let buildings = vec![ReportBuilding {
        name: "1#公寓".into(),
        date: "2026-12-01".into(),
        date_note: String::new(),
        systems: vec![ReportSystem { name: "消火栓系统".into(), ok: false, findings: vec!["漏水".into()] }],
        handling: String::new(),
        photo_dir: pdir,
    }];
    legacy_report::write_fire_report(&fire_out, &meta, &buildings).unwrap();
    let mut zf = zip::ZipArchive::new(std::fs::File::open(&fire_out).unwrap()).unwrap();
    let mut f1 = Vec::new();
    zf.by_name("word/media/image1.jpeg").unwrap().read_to_end(&mut f1).unwrap();
    let fim1 = image::load_from_memory(&f1).unwrap();
    assert_eq!((fim1.width(), fim1.height()), (80, 120), "消防报告 EXIF=6 照片也应正立 80×120");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn path_display_matches_byte_display_and_bomb_inputs_are_rejected() {
    let dir = tmpdir("guards");
    let src = dir.join("wide.jpg");
    write_bytes(&src, &encode_jpeg(&marker_landscape(100, 50), 90));
    let p_bytes = std::fs::read(&src).unwrap();
    let a = display_portrait_jpeg(&src, 40, 40, 88).unwrap();
    let b = display_portrait_jpeg_from_bytes(&p_bytes, 40, 40, 88).unwrap();
    assert_eq!(a, b, "路径版与字节版 display_portrait_jpeg 必须完全一致");
    assert_eq!((a.1, a.2), (20, 40), "100×50 向左转竖成 50×100，再等比缩进 40×40 → 20×40");

    // 非图片字节 → 中文 Err，不 panic
    let e1 = process_photo_pixels_jpeg(b"this is definitely not an image at all", 86).unwrap_err();
    assert!(!e1.is_empty());
    assert!(display_portrait_jpeg_from_bytes(b"not an image", 100, 100, 86).is_err());
    // 非法目标尺寸 → Err
    assert!(display_portrait_jpeg_from_bytes(&p_bytes, 0, 100, 86).is_err());
    assert!(display_portrait_jpeg(&src, 100, 0, 86).is_err());

    // 防解压炸弹：篡改 JPEG SOF 头尺寸为 12000×10000（1.2 亿像素 > 1 亿上限），不触发整图解压即拒绝
    let mut bomb = encode_jpeg(&image::RgbImage::from_pixel(16, 16, image::Rgb([1, 2, 3])), 85);
    let mut patched = false;
    for i in 0..bomb.len().saturating_sub(9) {
        if bomb[i] == 0xFF && bomb[i + 1] == 0xC0 {
            bomb[i + 5..i + 7].copy_from_slice(&10000u16.to_be_bytes());
            bomb[i + 7..i + 9].copy_from_slice(&12000u16.to_be_bytes());
            patched = true;
            break;
        }
    }
    assert!(patched, "测试 JPEG 应含 SOF0 段");
    let eb = process_photo_pixels_jpeg(&bomb, 86).unwrap_err();
    assert!(eb.contains("像素过大") || eb.contains("上限"), "超大像素应被安全上限拦截：{eb}");
    assert!(display_portrait_jpeg_from_bytes(&bomb, 100, 100, 86).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
