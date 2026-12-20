//! 图片解码（Windows WIC）与照片画廊数据。
//!
//! 解码为 32bpp BGRA，按最大边缩放后交给 GDI 绘制；不缓存全尺寸原图，
//! 大图只按窗口需要缩放，限制单张解码内存。
//!
//! 照片在**录入时**就把方向处理好：导入时读取 EXIF 方向标记，需要旋转/翻转的
//! 照片直接把像素摆正后重新编码落盘（只转方向、不裁剪）；标记有误的照片可在
//! 预览里手动左转/右转。之后界面预览、报告导出、同步、照片包拿到的都是已摆正
//! 的原图，任何环节都不必再关心方向，程序内一律只看像素、不看方向标记。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use windows::core::{GUID, HSTRING, Interface, PCWSTR};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatBmp, GUID_ContainerFormatJpeg,
    GUID_ContainerFormatPng, GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat32bppBGRA,
    IWICBitmapClipper, IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapEncoderNoCache, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICBitmapTransformFlipHorizontal, WICBitmapTransformFlipVertical,
    WICBitmapTransformRotate180, WICBitmapTransformRotate270, WICBitmapTransformRotate90,
    WICBitmapTransformOptions, WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::System::Com::StructuredStorage::{IPropertyBag2, PROPBAG2};
use windows::Win32::Foundation::{HGLOBAL, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeEx, COINIT_APARTMENTTHREADED,
    STGM_CREATE, STGM_SHARE_EXCLUSIVE, STGM_WRITE,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Shell::SHCreateStreamOnFileEx;

#[derive(Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// 32bpp BGRA，行宽 = width * 4
    pub bgra: Vec<u8>,
}

thread_local! {
    static WIC_FACTORY: std::cell::RefCell<Option<IWICImagingFactory>> =
        const { std::cell::RefCell::new(None) };
}

fn wic_factory() -> Result<IWICImagingFactory, String> {
    WIC_FACTORY.with(|slot| {
        if let Some(factory) = slot.borrow().as_ref() {
            return Ok(factory.clone());
        }
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("WIC 初始化失败：{e}"))?;
        *slot.borrow_mut() = Some(factory.clone());
        Ok(factory)
    })
}

/// 初始化 COM（WIC 需要）。可重复调用。
pub fn init_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

/// 把图片解码并缩放到不超过 `max_w × max_h`。
pub fn decode_fit(path: &Path, max_w: u32, max_h: u32) -> Result<Image, String> {
    if max_w == 0 || max_h == 0 {
        return Err("目标尺寸为 0".into());
    }
    unsafe {
        let factory = wic_factory()?;
        let text = HSTRING::from(path.to_string_lossy().as_ref());
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(text.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .map_err(|e| format!("打开图片失败：{e}"))?;
        let frame = decoder
            .GetFrame(0)
            .map_err(|e| format!("读取图片帧失败：{e}"))?;
        let mut w = 0u32;
        let mut h = 0u32;
        frame
            .GetSize(&mut w, &mut h)
            .map_err(|e| format!("读取图片尺寸失败：{e}"))?;
        if w == 0 || h == 0 {
            return Err("图片尺寸为 0".into());
        }
        if w.saturating_mul(h) > 120_000_000 {
            return Err("图片像素超过 1.2 亿，拒绝解码".into());
        }
        let scale = (max_w as f64 / w as f64)
            .min(max_h as f64 / h as f64)
            .min(1.0);
        let tw = ((w as f64 * scale).round() as u32).max(1);
        let th = ((h as f64 * scale).round() as u32).max(1);
        let scaler = factory
            .CreateBitmapScaler()
            .map_err(|e| format!("创建缩放器失败：{e}"))?;
        scaler
            .Initialize(&frame, tw, th, WICBitmapInterpolationModeFant)
            .map_err(|e| format!("缩放图片失败：{e}"))?;
        let converter = factory
            .CreateFormatConverter()
            .map_err(|e| format!("创建格式转换器失败：{e}"))?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| format!("转换像素格式失败：{e}"))?;
        let stride = tw * 4;
        let mut bgra = vec![0u8; (stride as usize) * (th as usize)];
        converter
            .CopyPixels(std::ptr::null(), stride, &mut bgra)
            .map_err(|e| format!("解码图片失败：{e}"))?;
        Ok(Image {
            width: tw,
            height: th,
            bgra,
        })
    }
}

/// 程序统一支持的图片扩展名（图片解码、报告嵌入与照片同步口径一致）。
pub fn is_supported_image_ext(ext: &str) -> bool {
    matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "bmp")
}

/// 列出目录下的图片文件（按文件名排序）。
pub fn list_images(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| is_supported_image_ext(e))
                    .unwrap_or(false)
        })
        .collect();
    out.sort();
    out
}

// ==================== 录入时处理方向 ====================

/// 录入时摆正方向用的 JPEG 质量（方向摆正 + 竖版旋转共用）。
const JPEG_QUALITY: f32 = 0.95;

/// 把横图（宽 > 高）顺时针旋转 90° 变成竖图；竖图原样保留。
/// 旋转不丢任何画面：4:3 的横图转过来正好是 3:4 竖图。
fn portrait_turn(w: u32, h: u32) -> &'static [Transform] {
    if w > h {
        &[Transform::Rotate90]
    } else {
        &[]
    }
}

/// 单次最多录入的照片张数，防止一次拖入上万个文件。
pub const MAX_IMPORT_FILES: usize = 5_000;

/// 只有 JPEG 会带 EXIF 方向标记。
fn is_jpeg_ext(ext: &str) -> bool {
    matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg")
}

/// 从 JPEG 文件读 EXIF 方向标记（1–8）。不是 JPEG、读不到或值非法时返回 1。
/// 只按段读取文件头，不解码像素，也不把整个文件读进内存。
pub fn exif_orientation(path: &Path) -> u16 {
    let Ok(mut file) = std::fs::File::open(path) else {
        return 1;
    };
    let mut byte = [0u8; 1];
    if file.read_exact(&mut byte).is_err() || byte[0] != 0xFF {
        return 1;
    }
    if file.read_exact(&mut byte).is_err() || byte[0] != 0xD8 {
        return 1;
    }
    // 头部最多扫 64 个段；方向标记只可能在 APP1（Exif）里。
    for _ in 0..64 {
        if file.read_exact(&mut byte).is_err() || byte[0] != 0xFF {
            return 1;
        }
        // 段标记：0xFF 后跟标记字节，中间允许任意多个 0xFF 填充字节。
        let mut marker;
        loop {
            if file.read_exact(&mut byte).is_err() {
                return 1;
            }
            marker = byte[0];
            if marker != 0xFF {
                break;
            }
        }
        match marker {
            0xD8 | 0xD9 => return 1,
            // TEM / RSTn：没有长度字段的独立标记。
            0x01 | 0xD0..=0xD7 => continue,
            // 进入扫描数据，后面不会再有 APPn 段。
            0xDA => return 1,
            _ => {}
        }
        let mut len = [0u8; 2];
        if file.read_exact(&mut len).is_err() {
            return 1;
        }
        let len = u16::from_be_bytes(len) as u64;
        let payload = match len.checked_sub(2) {
            Some(n) if n <= 1024 * 1024 => n,
            _ => return 1,
        };
        if marker == 0xE1 {
            let mut buf = vec![0u8; payload as usize];
            if file.read_exact(&mut buf).is_err() {
                return 1;
            }
            if let Some(o) = exif_orientation_in_app1(&buf) {
                return o;
            }
            // 不是 Exif 的 APP1（如 XMP），继续找下一个段。
        } else if file.seek(SeekFrom::Current(payload as i64)).is_err() {
            return 1;
        }
    }
    1
}

/// 解析 APP1 段里的 EXIF 方向；不是 Exif 段或没有方向标记时返回 None。
fn exif_orientation_in_app1(payload: &[u8]) -> Option<u16> {
    let tiff = payload.strip_prefix(b"Exif\0\0")?;
    if tiff.len() < 8 {
        return None;
    }
    let big = match tiff[..2] {
        [b'M', b'M'] => true,
        [b'I', b'I'] => false,
        _ => return None,
    };
    let u16at = |i: usize| -> Option<u16> {
        let b = tiff.get(i..i + 2)?;
        Some(if big {
            u16::from_be_bytes([b[0], b[1]])
        } else {
            u16::from_le_bytes([b[0], b[1]])
        })
    };
    let u32at = |i: usize| -> Option<u32> {
        let b = tiff.get(i..i + 4)?;
        Some(if big {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    if u16at(2)? != 42 {
        return None;
    }
    // 方向只在第一个目录（IFD0）里。
    let ifd0 = u32at(4)? as usize;
    let count = u16at(ifd0)? as usize;
    for i in 0..count {
        let entry = ifd0 + 2 + i * 12;
        let Some(tag) = u16at(entry) else {
            break;
        };
        if tag != 0x0112 {
            continue;
        }
        // 方向是单个 SHORT，值直接写在条目里。
        let (Some(3), Some(1)) = (u16at(entry + 2), u32at(entry + 4)) else {
            return None;
        };
        let value = u16at(entry + 8)?;
        return (1..=8).contains(&value).then_some(value);
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Container {
    Jpeg,
    Png,
    Bmp,
}

impl Container {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension().and_then(|e| e.to_str())?;
        match ext.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            "bmp" => Some(Self::Bmp),
            _ => None,
        }
    }

    fn guid(self) -> GUID {
        match self {
            Self::Jpeg => GUID_ContainerFormatJpeg,
            Self::Png => GUID_ContainerFormatPng,
            Self::Bmp => GUID_ContainerFormatBmp,
        }
    }

    /// JPEG 不支持透明，存 24 位；PNG/BMP 保留 32 位。
    fn pixel_format(self) -> GUID {
        match self {
            Self::Jpeg => GUID_WICPixelFormat24bppBGR,
            _ => GUID_WICPixelFormat32bppBGRA,
        }
    }
}

/// 像素变换。EXIF 方向标记对应的变换 = 先旋转、再翻转。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transform {
    Rotate90,
    Rotate180,
    Rotate270,
    FlipHorizontal,
    FlipVertical,
}

impl Transform {
    fn option(self) -> WICBitmapTransformOptions {
        match self {
            Self::Rotate90 => WICBitmapTransformRotate90,
            Self::Rotate180 => WICBitmapTransformRotate180,
            Self::Rotate270 => WICBitmapTransformRotate270,
            Self::FlipHorizontal => WICBitmapTransformFlipHorizontal,
            Self::FlipVertical => WICBitmapTransformFlipVertical,
        }
    }
}

/// EXIF 方向标记 → 应施加到像素上的变换。
/// 8 种方向已逐一对照 Pillow 的 `exif_transpose`（测试 `import_applies_exif_orientation`）。
fn transforms_for(orientation: u16) -> &'static [Transform] {
    match orientation {
        2 => &[Transform::FlipHorizontal],
        3 => &[Transform::Rotate180],
        4 => &[Transform::FlipVertical],
        5 => &[Transform::Rotate90, Transform::FlipHorizontal],
        6 => &[Transform::Rotate90],
        7 => &[Transform::Rotate90, Transform::FlipVertical],
        8 => &[Transform::Rotate270],
        _ => &[],
    }
}

/// 同目录下的隐藏临时文件名：点开头，统计、同步、相册都不会把它当成照片，
/// 即使中途崩溃留下也不会污染照片目录。
fn hidden_tmp(target: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = target.file_name().and_then(|n| n.to_str()).unwrap_or("photo");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    target.with_file_name(format!(".{name}.{}-{nanos}-{seq}.tmp", std::process::id()))
}

/// 进程内把图片编码排成一队：同一时刻只做一次全尺寸编解码，内存峰值不叠加（红线 7）。
static ENCODE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn set_image_quality(bag: &IPropertyBag2, quality: f32) -> Result<(), String> {
    // 属性名必须带字符串结束符：系统按 C 字符串读取，少了结束符会越界读到垃圾，
    // 表现为间歇性的「未指定的错误」。
    let name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
    let prop = PROPBAG2 {
        pstrName: windows::core::PWSTR(name.as_ptr() as *mut u16),
        ..Default::default()
    };
    let value = windows::core::PROPVARIANT::from(quality);
    unsafe { bag.Write(1, &prop, std::ptr::from_ref(&value).cast()) }
        .map_err(|e| format!("设置图片质量失败：{e}"))
}

/// 把 `source` 编码写到 `path`。调用返回前文件句柄已全部关闭，可直接改名。
fn encode_source(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    container: Container,
    path: &Path,
) -> Result<(), String> {
    encode_source_with(factory, source, container, path, Some(JPEG_QUALITY))
}

fn encode_source_with(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    container: Container,
    path: &Path,
    quality: Option<f32>,
) -> Result<(), String> {
    let _guard = ENCODE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let text = HSTRING::from(path.to_string_lossy().as_ref());
        let mode = STGM_CREATE.0 | STGM_WRITE.0 | STGM_SHARE_EXCLUSIVE.0;
        let stream = SHCreateStreamOnFileEx(
            PCWSTR(text.as_ptr()),
            mode,
            0,
            true,
            None::<&windows::Win32::System::Com::IStream>,
        )
        .map_err(|e| format!("创建输出文件失败：{e}"))?;
        let encoder = factory
            .CreateEncoder(&container.guid(), std::ptr::null())
            .map_err(|e| format!("创建编码器失败：{e}"))?;
        encoder
            .Initialize(&stream, WICBitmapEncoderNoCache)
            .map_err(|e| format!("初始化编码器失败：{e}"))?;
        let mut frame = None;
        let mut options: Option<IPropertyBag2> = None;
        encoder
            .CreateNewFrame(&mut frame, &mut options)
            .map_err(|e| format!("创建编码帧失败：{e}"))?;
        let frame = frame.ok_or("创建编码帧失败")?;
        if let (Container::Jpeg, Some(quality)) = (container, quality) {
            if let Some(bag) = options.as_ref() {
                // 质量设置失败时退回编码器默认质量继续保存，不因画质参数让整张照片失败。
                if set_image_quality(bag, quality).is_err() {
                    options = None;
                }
            }
        }
        frame
            .Initialize(options.as_ref())
            .map_err(|e| format!("初始化编码帧失败：{e}"))?;
        let mut pixel_format = container.pixel_format();
        frame
            .SetPixelFormat(&mut pixel_format)
            .map_err(|e| format!("设置像素格式失败：{e}"))?;
        frame
            .WriteSource(source, std::ptr::null())
            .map_err(|e| format!("写入图像数据失败：{e}"))?;
        frame.Commit().map_err(|e| format!("提交编码帧失败：{e}"))?;
        encoder.Commit().map_err(|e| format!("完成编码失败：{e}"))?;
        drop(encoder);
        drop(frame);
        drop(options);
        drop(stream);
        Ok(())
    }
}

/// 解码 `src`，按 `transforms` 把 EXIF 方向摆正；若摆正后仍是横图，再顺时针旋转 90°
/// 变成竖图，然后用 `container` 格式写出。**全程只旋转、不裁剪，画面一点不丢。**
/// 旋转由 WIC 边读边做，整张原图不会进内存。
fn write_portrait(
    src: &Path,
    transforms: &[Transform],
    container: Container,
    path: &Path,
    auto_portrait: bool,
) -> Result<(), String> {
    unsafe {
        let factory = wic_factory()?;
        let text = HSTRING::from(src.to_string_lossy().as_ref());
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(text.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .map_err(|e| format!("打开图片失败：{e}"))?;
        let frame = decoder
            .GetFrame(0)
            .map_err(|e| format!("读取图片帧失败：{e}"))?;
        let mut current: IWICBitmapSource = frame
            .cast()
            .map_err(|e| format!("读取图片帧失败：{e}"))?;
        let mut chain: Vec<IWICBitmapSource> = Vec::new();
        // 先按 EXIF 方向摆正。
        for t in transforms {
            let rotator = factory
                .CreateBitmapFlipRotator()
                .map_err(|e| format!("创建旋转器失败：{e}"))?;
            rotator
                .Initialize(&current, t.option())
                .map_err(|e| format!("旋转图片失败：{e}"))?;
            chain.push(
                rotator
                    .cast()
                    .map_err(|e| format!("旋转图片失败：{e}"))?,
            );
            current = rotator
                .cast()
                .map_err(|e| format!("旋转图片失败：{e}"))?;
        }
        // 摆正后若还是横图，再转 90° 变竖图（仅录入时自动做；手动旋转时尊重用户选择）。
        // 4:3 横图转过来正好是 3:4 竖图。
        let mut w = 0u32;
        let mut h = 0u32;
        current
            .GetSize(&mut w, &mut h)
            .map_err(|e| format!("读取图片尺寸失败：{e}"))?;
        if auto_portrait && w > h {
            let rotator = factory
                .CreateBitmapFlipRotator()
                .map_err(|e| format!("创建旋转器失败：{e}"))?;
            rotator
                .Initialize(&current, WICBitmapTransformRotate90)
                .map_err(|e| format!("旋转图片失败：{e}"))?;
            chain.push(
                rotator
                    .cast()
                    .map_err(|e| format!("旋转图片失败：{e}"))?,
            );
            current = rotator
                .cast()
                .map_err(|e| format!("旋转图片失败：{e}"))?;
        }
        let result = encode_source(&factory, &current, container, path);
        drop(chain);
        drop(frame);
        drop(decoder);
        result
    }
}

/// 录入一张照片的结果。
#[derive(Clone)]
pub struct ImportedPhoto {
    pub path: PathBuf,
    /// 录入时是否做过处理（方向摆正 / 裁成竖版）。
    pub rotated: bool,
    pub bytes: u64,
    /// 内容哈希（十六进制）；同步时用它撤销同一张照片的删除标记。
    pub hash_hex: String,
}

/// 一批照片的录入结果。
pub struct ImportOutcome {
    pub added: Vec<ImportedPhoto>,
    /// 格式不支持或读取失败而跳过的张数。
    pub skipped: usize,
}

/// 目录里已有同名文件时自动加序号，绝不覆盖已有照片。
fn unique_target(dir: &Path, src: &Path) -> PathBuf {
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "photo.jpg".to_string());
    let mut target = dir.join(&name);
    if !target.exists() {
        return target;
    }
    let stem = src
        .file_stem()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "photo".to_string());
    let ext = src
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| "jpg".to_string());
    let mut n = 1;
    loop {
        target = dir.join(format!("{stem}_{n}.{ext}"));
        if !target.exists() || n >= 1_000_000 {
            return target;
        }
        n += 1;
    }
}

/// 把外部文件原样复制进照片目录：先写隐藏临时文件再改名，中断不会留下半张照片。
fn copy_atomic(src: &Path, target: &Path) -> Result<(), String> {
    let tmp = hidden_tmp(target);
    let result = std::fs::copy(src, &tmp)
        .map_err(|e| format!("复制照片失败：{e}"))
        .and_then(|_| {
            std::fs::rename(&tmp, target).map_err(|e| format!("保存照片失败：{e}"))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 录入一张照片：先按 EXIF 方向摆正像素，再统一裁成 3:4 竖版落盘。
/// 这样工作台预览、照片包、报告导出看到的都是同一张竖版照片。
/// 处理失败回退为原样复制，绝不丢照片。
fn import_one(dir: &Path, src: &Path) -> Option<ImportedPhoto> {
    let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !is_supported_image_ext(ext) || !src.is_file() {
        return None;
    }
    let target = unique_target(dir, src);
    let orientation = if is_jpeg_ext(ext) {
        exif_orientation(src)
    } else {
        1
    };
    let container = Container::from_path(src).unwrap_or(Container::Jpeg);
    let tmp = hidden_tmp(&target);
    let processed = write_portrait(
        src,
        transforms_for(orientation),
        container,
        &tmp,
        true,
    )
    .is_ok()
        && std::fs::rename(&tmp, &target).is_ok();
    if !processed {
        let _ = std::fs::remove_file(&tmp);
        if copy_atomic(src, &target).is_err() {
            return None;
        }
    }
    let bytes = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    let hash_hex = itm_sync::photosync::sha256_file(&target)
        .map(|h| itm_sync::blob::hex(&h))
        .unwrap_or_default();
    Some(ImportedPhoto {
        path: target,
        rotated: processed,
        bytes,
        hash_hex,
    })
}

/// 把一批外部照片录入目录（点选或拖拽进来的文件）。方向处理、复制、哈希都在
/// 这个调用里完成，应放到后台线程执行；`progress(已完成, 总数)` 用于刷新进度。
pub fn import_images_with_progress(
    dir: &Path,
    files: &[std::path::PathBuf],
    progress: &dyn Fn(usize, usize),
) -> ImportOutcome {
    let mut outcome = ImportOutcome {
        added: Vec::new(),
        skipped: 0,
    };
    if std::fs::create_dir_all(dir).is_err() {
        outcome.skipped = files.len().min(MAX_IMPORT_FILES);
        return outcome;
    }
    let files = &files[..files.len().min(MAX_IMPORT_FILES)];
    let total = files.len();
    for (index, src) in files.iter().enumerate() {
        match import_one(dir, src) {
            Some(photo) => outcome.added.push(photo),
            None => outcome.skipped += 1,
        }
        progress(index + 1, total);
    }
    outcome
}

/// 录入一批照片，返回新增文件的路径（方向已在录入时处理妥当）。
pub fn import_images(dir: &Path, files: &[std::path::PathBuf]) -> Vec<PathBuf> {
    import_images_with_progress(dir, files, &|_, _| {})
        .added
        .into_iter()
        .map(|p| p.path)
        .collect()
}

/// 把照片原地旋转 90°：像素真正旋转、裁成 3:4 竖版后原子覆盖写入，方向标记一并清掉。
/// 返回新文件大小。照片被其他程序占用时会失败，原文件保持不变。
pub fn rotate_photo(path: &Path, clockwise: bool) -> Result<u64, String> {
    let container = Container::from_path(path).ok_or("不支持的图片格式")?;
    let turns = if clockwise {
        &[Transform::Rotate90][..]
    } else {
        &[Transform::Rotate270][..]
    };
    let tmp = hidden_tmp(path);
    let result = write_portrait(path, turns, container, &tmp, false).and_then(|_| {
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("保存旋转结果失败（照片可能正被其他程序打开）：{e}"))
    });
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(std::fs::metadata(path).map(|m| m.len()).unwrap_or(0))
}

/// 删除目录下的一张照片（只允许删该目录内的文件）。
pub fn delete_photo(dir: &Path, path: &Path) -> Result<(), String> {
    let canonical_dir = dir.canonicalize().map_err(|e| format!("目录无效：{e}"))?;
    let canonical = path.canonicalize().map_err(|e| format!("文件无效：{e}"))?;
    if !canonical.starts_with(&canonical_dir) {
        return Err("只能删除照片目录内的文件".to_string());
    }
    std::fs::remove_file(&canonical).map_err(|e| format!("删除失败：{e}"))
}

/// 剪贴板位图最多 1000 万像素（32bpp 约 40 MB），守住 70 MB 内存红线。
const MAX_CLIPBOARD_PIXELS: u64 = 10_000_000;

/// 把剪贴板 `CF_DIB`/`CF_DIBV5` 数据（24/32 位无压缩或标准 BGRA 掩码）转成 top-down 32bpp BGRA。
pub fn bmp_to_bgra(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if data.len() < 40 {
        return Err("剪贴板位图数据太小".into());
    }
    let header_size = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
    if header_size < 40 || data.len() < header_size {
        return Err("位图头无效".into());
    }
    let width = i32::from_le_bytes(data[4..8].try_into().unwrap());
    let height = i32::from_le_bytes(data[8..12].try_into().unwrap());
    let bit_count = u16::from_le_bytes(data[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(data[16..20].try_into().unwrap());
    if width <= 0 || height == 0 {
        return Err("位图尺寸无效".into());
    }
    let w = width as u32;
    let h = height.unsigned_abs();
    if w > 100_000
        || h > 100_000
        || (w as u64).checked_mul(h as u64).unwrap_or(u64::MAX) > MAX_CLIPBOARD_PIXELS
    {
        return Err("剪贴板图片过大（超过 1000 万像素）".into());
    }
    let bytes_per_pixel = match bit_count {
        32 => 4usize,
        24 => 3usize,
        _ => return Err(format!("不支持的位图位深：{bit_count} 位")),
    };
    let stride = (w as usize)
        .checked_mul(bit_count as usize)
        .and_then(|v| v.checked_add(31))
        .map(|v| v / 32 * 4)
        .ok_or("位图尺寸溢出")?;
    let mut offset = header_size;
    // 带有效透明通道的位图（如从浏览器复制的透明 PNG）先铺白底，透明处才不会发黑。
    let mut has_alpha = false;
    match compression {
        0 => {}
        3 => {
            // BI_BITFIELDS：V4/V5 头掩码内嵌在 40..52；40 字节头掩码紧跟头后。
            if bit_count != 32 {
                return Err("不支持的位图压缩格式（请用截图或复制图片）".into());
            }
            let (r, g, b, a) = if header_size >= 108 {
                if data.len() < 56 {
                    return Err("位图头不完整".into());
                }
                (
                    u32::from_le_bytes(data[40..44].try_into().unwrap()),
                    u32::from_le_bytes(data[44..48].try_into().unwrap()),
                    u32::from_le_bytes(data[48..52].try_into().unwrap()),
                    u32::from_le_bytes(data[52..56].try_into().unwrap()),
                )
            } else if header_size == 40 {
                if data.len() < 40 + 12 {
                    return Err("不支持的位图压缩格式（请用截图或复制图片）".into());
                }
                // 40 字节头只带 3 个颜色掩码，没有透明掩码。
                (
                    u32::from_le_bytes(data[40..44].try_into().unwrap()),
                    u32::from_le_bytes(data[44..48].try_into().unwrap()),
                    u32::from_le_bytes(data[48..52].try_into().unwrap()),
                    0,
                )
            } else {
                return Err("不支持的位图头格式".into());
            };
            if r != 0x00FF_0000 || g != 0x0000_FF00 || b != 0x0000_00FF {
                return Err("不支持的位图颜色掩码".into());
            }
            has_alpha = a == 0xFF00_0000;
            // V4/V5 数据从 header_size 开始；40 字节头掩码占 12 字节。
            offset = if header_size >= 108 { header_size } else { header_size + 12 };
        }
        _ => return Err("不支持的位图压缩格式（请用截图或复制图片）".into()),
    }
    let pixel_bytes = stride
        .checked_mul(h as usize)
        .ok_or("位图尺寸溢出")?;
    let need = offset.checked_add(pixel_bytes).ok_or("位图尺寸溢出")?;
    if data.len() < need {
        return Err("位图数据不完整".into());
    }
    let top_down = height < 0;
    let out_len = (w as usize)
        .checked_mul(h as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or("位图尺寸溢出")?;
    let mut out = vec![0u8; out_len];
    for y in 0..h as usize {
        let src_y = if top_down { y } else { h as usize - 1 - y };
        let row_start = offset + src_y * stride;
        let row = &data[row_start..row_start + stride];
        let dst_row = y * w as usize * 4;
        for x in 0..w as usize {
            let s = x * bytes_per_pixel;
            let d = dst_row + x * 4;
            if s + bytes_per_pixel > row.len() {
                break;
            }
            if has_alpha {
                // 与白底合成：JPEG 不支持透明。
                let a = row[s + 3] as u32;
                out[d] = ((row[s] as u32 * a + 255 * (255 - a)) / 255) as u8;
                out[d + 1] = ((row[s + 1] as u32 * a + 255 * (255 - a)) / 255) as u8;
                out[d + 2] = ((row[s + 2] as u32 * a + 255 * (255 - a)) / 255) as u8;
                out[d + 3] = 255;
                continue;
            }
            out[d] = row[s];
            out[d + 1] = row[s + 1];
            out[d + 2] = row[s + 2];
            out[d + 3] = 255;
        }
    }
    Ok((w, h, out))
}

/// 把剪贴板位图也转成竖版：横图顺时针旋转 90°，不丢画面。
fn rotate_bgra_to_portrait(w: u32, h: u32, bgra: Vec<u8>) -> (u32, u32, Vec<u8>) {
    if w <= h {
        return (w, h, bgra);
    }
    // 顺时针 90°：新图宽 = 原高，新图高 = 原宽。
    let (nw, nh) = (h, w);
    let mut out = Vec::with_capacity((nw as usize) * (nh as usize) * 4);
    for x in 0..nw as usize {
        for y in 0..nh as usize {
            // 新图 (x, y) 对应原图 (原宽 - 1 - y, x)
            let sx = w as usize - 1 - y;
            let sy = x;
            let src = (sy * w as usize + sx) * 4;
            out.extend_from_slice(&bgra[src..src + 4]);
        }
    }
    (nw, nh, out)
}

/// 用 WIC 把 BGRA 像素编码成 JPEG 文件。
pub fn encode_jpeg(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<(), String> {
    if bgra.len() != (width as usize) * (height as usize) * 4 {
        return Err("像素数据长度与尺寸不符".into());
    }
    unsafe {
        let factory = wic_factory()?;
        let bitmap = factory
            .CreateBitmapFromMemory(width, height, &GUID_WICPixelFormat32bppBGRA, width * 4, bgra)
            .map_err(|e| format!("创建位图失败：{e}"))?;
        let source: IWICBitmapSource = bitmap
            .cast()
            .map_err(|e| format!("创建位图失败：{e}"))?;
        encode_source(&factory, &source, Container::Jpeg, path)
    }
}

/// 读取剪贴板里的位图并保存到 `dir`，返回新文件路径。
pub fn paste_clipboard_jpeg(dir: &Path, hwnd: isize) -> Result<std::path::PathBuf, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    const CF_DIB_FORMAT: u32 = 8;
    const CF_DIBV5_FORMAT: u32 = 17;
    static PASTE_SEQ: AtomicU64 = AtomicU64::new(0);
    // 后台线程解码/编码时需要先初始化 COM（WIC）。
    init_com();
    unsafe {
        let format = if IsClipboardFormatAvailable(CF_DIBV5_FORMAT).is_ok() {
            CF_DIBV5_FORMAT
        } else if IsClipboardFormatAvailable(CF_DIB_FORMAT).is_ok() {
            CF_DIB_FORMAT
        } else {
            return Err("剪贴板里没有位图图片（先截图或复制一张图片）".into());
        };
        OpenClipboard(HWND(hwnd)).map_err(|e| format!("打开剪贴板失败：{e}"))?;
        let result = (|| -> Result<std::path::PathBuf, String> {
            let handle =
                GetClipboardData(format).map_err(|e| format!("读取剪贴板失败：{e}"))?;
            let hglobal = HGLOBAL(handle.0 as *mut _);
            let ptr = GlobalLock(hglobal) as *const u8;
            if ptr.is_null() {
                return Err("无法锁定剪贴板数据".into());
            }
            let size = GlobalSize(hglobal);
            let data = std::slice::from_raw_parts(ptr, size);
            let parsed = bmp_to_bgra(data);
            let _ = GlobalUnlock(hglobal);
            let (w, h, bgra) = parsed?;
            let (w, h, bgra) = rotate_bgra_to_portrait(w, h, bgra);
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let seq = PASTE_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            std::fs::create_dir_all(dir).map_err(|e| format!("创建照片目录失败：{e}"))?;
            let mut path = dir.join(format!("粘贴-{ms}-{pid:x}-{seq:x}.jpg"));
            let mut attempt = 0u32;
            while path.exists() && attempt < 1000 {
                attempt += 1;
                path = dir.join(format!("粘贴-{ms}-{pid:x}-{seq:x}-{attempt}.jpg"));
            }
            let tmp = hidden_tmp(&path);
            if let Err(e) = encode_jpeg(&tmp, w, h, &bgra) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            if let Err(e) = std::fs::rename(&tmp, &path) {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("保存照片失败：{e}"));
            }
            Ok(path)
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_generated_photo_to_bgra() {
        init_com();
        let dir = test_dir("decode");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, w, h) in [("landscape.jpg", 640u32, 480u32), ("portrait.jpg", 480u32, 640u32)] {
            let mut bgra = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    bgra.extend_from_slice(&[
                        (x % 256) as u8,
                        (y % 256) as u8,
                        160,
                        255,
                    ]);
                }
            }
            let path = dir.join(name);
            encode_jpeg(&path, w, h, &bgra).unwrap();
            let img = decode_fit(&path, 200, 160).unwrap();
            assert!(img.width >= 1 && img.width <= 200, "{name} width {}", img.width);
            assert!(img.height >= 1 && img.height <= 160, "{name} height {}", img.height);
            // 等比缩放：长边贴到目标上限。
            assert!(img.width == 200 || img.height == 160, "{name} 应贴边缩放");
            assert_eq!(img.bgra.len(), (img.width * img.height * 4) as usize);
            assert!(img.bgra.iter().any(|b| *b != 0), "解码结果不能全黑或全透明");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_dir(tag: &str) -> std::path::PathBuf {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&base).unwrap();
        base.join(format!("gallery-{tag}-{}", std::process::id()))
    }

    #[test]
    fn list_images_sorts_and_filters() {
        let dir = test_dir("list");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("b.jpg"), b"x").unwrap();
        std::fs::write(dir.join("a.png"), b"x").unwrap();
        std::fs::write(dir.join("c.txt"), b"x").unwrap();
        std::fs::write(dir.join("d.webp"), b"x").unwrap();
        std::fs::write(dir.join("e.gif"), b"x").unwrap();
        let list = list_images(&dir);
        assert_eq!(list.len(), 2);
        assert!(list[0].ends_with("a.png"));
        assert!(list[1].ends_with("b.jpg"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_file_is_rejected() {
        init_com();
        let dir = test_dir("bad");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.jpg");
        std::fs::write(&bad, b"not an image").unwrap();
        assert!(decode_fit(&bad, 100, 100).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dib_24bit_bottom_up_converts_to_bgra() {
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[1, 2, 3, 4, 5, 6, 0, 0]);
        dib.extend_from_slice(&[7, 8, 9, 10, 11, 12, 0, 0]);
        let (w, h, bgra) = bmp_to_bgra(&dib).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(&bgra[0..4], &[7, 8, 9, 255]);
        assert_eq!(&bgra[8..12], &[1, 2, 3, 255]);
    }

    #[test]
    fn dib_32bit_top_down_with_negative_height() {
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[10, 20, 30, 0]);
        let (w, h, bgra) = bmp_to_bgra(&dib).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(bgra, vec![10, 20, 30, 255]);
    }

    #[test]
    fn dib_bitfields_32bit_standard_masks() {
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&3u32.to_le_bytes());
        dib.extend_from_slice(&0x00FF0000u32.to_le_bytes());
        dib.extend_from_slice(&0x0000FF00u32.to_le_bytes());
        dib.extend_from_slice(&0x000000FFu32.to_le_bytes());
        dib.extend_from_slice(&[11, 22, 33, 0]);
        let (w, h, bgra) = bmp_to_bgra(&dib).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(bgra, vec![11, 22, 33, 255]);
    }

    #[test]
    fn dib_unsupported_input_is_rejected() {
        assert!(bmp_to_bgra(b"tiny").is_err());
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[14..16].copy_from_slice(&8u16.to_le_bytes());
        assert!(bmp_to_bgra(&dib).is_err());
    }

    #[test]
    fn encode_jpeg_roundtrips_through_decoder() {
        init_com();
        let dir = test_dir("jpeg");
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h) = (64u32, 48u32);
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                bgra.extend_from_slice(&[20, (x * 3) as u8, (y * 5) as u8, 255]);
            }
        }
        let path = dir.join("test.jpg");
        encode_jpeg(&path, w, h, &bgra).unwrap();
        let img = decode_fit(&path, 128, 128).unwrap();
        assert_eq!((img.width, img.height), (w, h));
        assert!(img.bgra.iter().any(|b| *b > 50));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dib_v5_header_parses_embedded_masks() {
        let mut data = vec![0u8; 124 + 4];
        data[0..4].copy_from_slice(&124u32.to_le_bytes());
        data[4..8].copy_from_slice(&1i32.to_le_bytes());
        data[8..12].copy_from_slice(&1i32.to_le_bytes());
        data[12..14].copy_from_slice(&1u16.to_le_bytes());
        data[14..16].copy_from_slice(&32u16.to_le_bytes());
        data[16..20].copy_from_slice(&3u32.to_le_bytes());
        data[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        data[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        data[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        data[124..128].copy_from_slice(&[10, 20, 30, 255]);
        let (w, h, bgra) = bmp_to_bgra(&data).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(bgra, vec![10, 20, 30, 255]);
    }

    #[test]
    fn dib_huge_dimensions_are_rejected() {
        let mut data = vec![0u8; 64];
        data[0..4].copy_from_slice(&40u32.to_le_bytes());
        data[4..8].copy_from_slice(&0x7FFF_FFFFi32.to_le_bytes());
        data[8..12].copy_from_slice(&1000i32.to_le_bytes());
        data[14..16].copy_from_slice(&32u16.to_le_bytes());
        assert!(bmp_to_bgra(&data).is_err());
    }

    #[test]
    fn dib_over_ten_megapixels_is_rejected() {
        let mut data = vec![0u8; 64];
        data[0..4].copy_from_slice(&40u32.to_le_bytes());
        data[4..8].copy_from_slice(&4000i32.to_le_bytes());
        data[8..12].copy_from_slice(&3000i32.to_le_bytes());
        data[14..16].copy_from_slice(&32u16.to_le_bytes());
        let err = bmp_to_bgra(&data).unwrap_err();
        assert!(err.contains("1000 万像素"), "{err}");
    }

    // ==================== 录入时处理方向 ====================

    /// 六色块测试图：3 列 × 2 行，每块 16×16 像素。
    ///   R G B
    ///   Y C M
    const CELL: u32 = 16;

    fn grid_bgra() -> (u32, u32, Vec<u8>) {
        // 按 BGR 排列。
        let palette: [[u8; 3]; 6] = [
            [0, 0, 255],   // R
            [0, 255, 0],   // G
            [255, 0, 0],   // B
            [0, 255, 255], // Y
            [255, 255, 0], // C
            [255, 0, 255], // M
        ];
        let layout = [[0usize, 1, 2], [3, 4, 5]];
        let (w, h) = (CELL * 3, CELL * 2);
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let c = palette[layout[(y / CELL) as usize][(x / CELL) as usize]];
                bgra.extend_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        (w, h, bgra)
    }

    fn nearest_name(b: u8, g: u8, r: u8) -> &'static str {
        let candidates: [((u8, u8, u8), &str); 6] = [
            ((0, 0, 255), "R"),
            ((0, 255, 0), "G"),
            ((255, 0, 0), "B"),
            ((0, 255, 255), "Y"),
            ((255, 255, 0), "C"),
            ((255, 0, 255), "M"),
        ];
        candidates
            .iter()
            .min_by_key(|((cb, cg, cr), _)| {
                let d = |a: u8, b: u8| (a as i32 - b as i32).pow(2);
                d(*cb, b) + d(*cg, g) + d(*cr, r)
            })
            .map(|(_, name)| *name)
            .unwrap_or("?")
    }

    /// 取每个色块中心像素，还原成色块名矩阵（外层是横向第几列，内层是纵向）。
    fn block_grid(img: &Image) -> Vec<Vec<&'static str>> {
        let cols = img.width / CELL;
        let rows = img.height / CELL;
        (0..cols)
            .map(|cx| {
                (0..rows)
                    .map(|cy| {
                        let x = cx * CELL + CELL / 2;
                        let y = cy * CELL + CELL / 2;
                        let i = ((y * img.width + x) * 4) as usize;
                        nearest_name(img.bgra[i], img.bgra[i + 1], img.bgra[i + 2])
                    })
                    .collect()
            })
            .collect()
    }

    fn grid(rows: &'static [&'static [&'static str]]) -> Vec<Vec<&'static str>> {
        rows.iter().map(|r| r.to_vec()).collect()
    }

    /// 在 JPEG 的 SOI 之后插入带方向标记的 Exif APP1 段。
    fn with_exif_orientation(jpeg: &[u8], orientation: u16, big_endian: bool) -> Vec<u8> {
        let u16v = |v: u16| -> [u8; 2] {
            if big_endian { v.to_be_bytes() } else { v.to_le_bytes() }
        };
        let u32v = |v: u32| -> [u8; 4] {
            if big_endian { v.to_be_bytes() } else { v.to_le_bytes() }
        };
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(if big_endian { b"MM" } else { b"II" });
        payload.extend_from_slice(&u16v(42));
        payload.extend_from_slice(&u32v(8));
        payload.extend_from_slice(&u16v(1));
        payload.extend_from_slice(&u16v(0x0112));
        payload.extend_from_slice(&u16v(3));
        payload.extend_from_slice(&u32v(1));
        payload.extend_from_slice(&u16v(orientation));
        payload.extend_from_slice(&[0, 0]);
        payload.extend_from_slice(&u32v(0));
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
        out.extend_from_slice(&((payload.len() as u16 + 2).to_be_bytes()));
        out.extend_from_slice(&payload);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn exif_orientation_reads_tag_and_ignores_garbage() {
        init_com();
        let dir = test_dir("exif");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h, bgra) = grid_bgra();
        let plain = dir.join("plain.jpg");
        encode_jpeg(&plain, w, h, &bgra).unwrap();
        let jpeg = std::fs::read(&plain).unwrap();
        assert_eq!(exif_orientation(&plain), 1, "没有方向标记时视为 1");
        for big in [false, true] {
            for o in 1u16..=8 {
                let path = dir.join(format!("o{o}-{}.jpg", if big { "mm" } else { "ii" }));
                std::fs::write(&path, with_exif_orientation(&jpeg, o, big)).unwrap();
                assert_eq!(exif_orientation(&path), o, "大端={big} 方向={o}");
            }
        }
        // 方向段排在无关段（JFIF APP0）之后也要能找到：自己拼一个 APP0 段再接方向段。
        let mut later = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        later.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        later.extend_from_slice(&with_exif_orientation(&jpeg, 6, false)[2..]);
        let path = dir.join("after-app0.jpg");
        std::fs::write(&path, &later).unwrap();
        assert_eq!(exif_orientation(&path), 6);
        // 段标记前带多个 0xFF 填充字节（标准允许）也要能解析。
        let mut padded = vec![0xFF, 0xD8, 0xFF, 0xFF, 0xFF];
        padded.extend_from_slice(&with_exif_orientation(&jpeg, 8, true)[2..]);
        std::fs::write(&path, &padded).unwrap();
        assert_eq!(exif_orientation(&path), 8);
        // 非法值、截断文件、非 JPEG 一律按 1 处理。
        std::fs::write(&path, with_exif_orientation(&jpeg, 9, false)).unwrap();
        assert_eq!(exif_orientation(&path), 1);
        std::fs::write(&path, &jpeg[..40]).unwrap();
        assert_eq!(exif_orientation(&path), 1);
        std::fs::write(&path, b"not a jpeg at all").unwrap();
        assert_eq!(exif_orientation(&path), 1);
        std::fs::write(&path, [0xFF, 0xD8, 0xFF, 0xFF, 0xD9]).unwrap();
        assert_eq!(exif_orientation(&path), 1);
        assert_eq!(exif_orientation(&dir.join("nope.jpg")), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 竖版六色块测试图：3 列 × 4 行，每块 16×16（48×64，正好 3:4）。
    fn grid_bgra_portrait() -> (u32, u32, Vec<u8>) {
        let palette: [[u8; 3]; 12] = [
            [0, 0, 255], [0, 255, 0], [255, 0, 0],
            [0, 255, 255], [255, 255, 0], [255, 0, 255],
            [0, 0, 255], [0, 255, 0], [255, 0, 0],
            [0, 255, 255], [255, 255, 0], [255, 0, 255],
        ];
        let (w, h) = (CELL * 3, CELL * 4);
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let c = palette[((y / CELL) * 3 + (x / CELL)) as usize];
                bgra.extend_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        (w, h, bgra)
    }

    #[test]
    fn landscape_rotates_to_portrait_without_cropping() {
        // 横图：旋转 90°；竖图 / 方图：不转。全部不裁剪。
        assert_eq!(portrait_turn(1706, 1280), &[Transform::Rotate90]);
        assert!(portrait_turn(960, 1280).is_empty());
        assert!(portrait_turn(720, 1280).is_empty());
        assert!(portrait_turn(800, 800).is_empty());
        // BGRA 旋转：4×2 横图顺时针转 90° → 2×4 竖图，像素位置正确。
        let wide: Vec<u8> = (0..8)
            .flat_map(|i| [(i * 10) as u8, 0, 0, 255])
            .collect();
        let (w, h, out) = rotate_bgra_to_portrait(4, 2, wide);
        assert_eq!((w, h), (2, 4));
        // 新图(0,0) 来自原图(3,0)=像素 3 → R=30；新图(1,3) 来自原图(0,1)=像素 4 → R=40。
        assert_eq!(out[0], 30);
        assert_eq!(out[((3 * 2 + 1) * 4)], 40);
        // 竖图原样返回。
        let (w2, h2, _) = rotate_bgra_to_portrait(2, 4, vec![0; 2 * 4 * 4]);
        assert_eq!((w2, h2), (2, 4));
    }

    #[test]
    fn import_always_produces_portrait_with_correct_orientation() {
        init_com();
        let src_dir = test_dir("orient-src");
        let dst_dir = test_dir("orient-dst");
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&dst_dir);
        std::fs::create_dir_all(&src_dir).unwrap();
        let (w, h, bgra) = grid_bgra_portrait();
        let plain = src_dir.join("plain.jpg");
        encode_jpeg(&plain, w, h, &bgra).unwrap();
        let jpeg = std::fs::read(&plain).unwrap();
        let mut files = Vec::new();
        for o in 1u16..=8 {
            let path = src_dir.join(format!("photo{o}.jpg"));
            std::fs::write(&path, with_exif_orientation(&jpeg, o, o % 2 == 0)).unwrap();
            files.push(path);
        }
        let last_progress = std::cell::Cell::new((0, 0));
        let outcome = import_images_with_progress(&dst_dir, &files, &|done, total| {
            last_progress.set((done, total))
        });
        assert_eq!(outcome.added.len(), 8);
        assert_eq!(outcome.skipped, 0);
        assert_eq!(last_progress.get(), (8, 8));
        // 方向 1–4 不旋转，色块矩阵应与原图一致 / 水平翻转 / 180° / 垂直翻转。
        let base: Vec<Vec<&str>> = vec![
            vec!["R", "Y", "R", "Y"],
            vec!["G", "C", "G", "C"],
            vec!["B", "M", "B", "M"],
        ];
        for (i, photo) in outcome.added.iter().enumerate() {
            let o = i as u16 + 1;
            let img = decode_fit(&photo.path, 4096, 4096).unwrap();
            // 核心保证：录入后一定是竖版（3:4 左右）。
            assert!(img.height > img.width, "方向 {o} 导入后必须是竖图");
            assert!(
                (img.width as f64 / img.height as f64 - 0.75).abs() < 0.02,
                "方向 {o} 比例应接近 3:4，实际 {}×{}", img.width, img.height
            );
            assert_eq!(exif_orientation(&photo.path), 1, "方向 {o} 应清掉方向标记");
            assert_eq!(photo.rotated, true, "方向 {o} 应做过处理");
            assert_eq!(photo.hash_hex.len(), 64);
            if o <= 4 {
                let expected: Vec<Vec<&str>> = match o {
                    1 => base.clone(),
                    2 => base.iter().rev().cloned().collect(),
                    3 => base.iter().rev().map(|col| col.iter().rev().cloned().collect()).collect(),
                    _ => base.iter().map(|col| col.iter().rev().cloned().collect()).collect(),
                };
                assert_eq!(block_grid(&img), expected, "方向 {o} 摆正结果不对");
            }
        }
        // 同名不覆盖、跳过不支持类型、不留临时文件。
        let again = import_images(&dst_dir, &files[..1]);
        assert_eq!(again.len(), 1);
        assert!(again[0].to_string_lossy().ends_with("photo1_1.jpg"));
        let txt = src_dir.join("note.txt");
        std::fs::write(&txt, b"x").unwrap();
        let skipped = import_images_with_progress(
            &dst_dir,
            &[txt, src_dir.join("missing.jpg")],
            &|_, _| {},
        );
        assert_eq!(skipped.added.len(), 0);
        assert_eq!(skipped.skipped, 2);
        let names: Vec<String> = std::fs::read_dir(&dst_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        assert_eq!(list_images(&dst_dir).len(), 9);
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&dst_dir);
    }

    #[test]
    fn rotate_photo_turns_pixels_in_place() {
        init_com();
        let dir = test_dir("rotate");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h, bgra) = grid_bgra_portrait(); // 48×64 竖版
        let path = dir.join("r.jpg");
        encode_jpeg(&path, w, h, &bgra).unwrap();
        let full = |p: &Path| decode_fit(p, 4096, 4096).unwrap();
        // 手动旋转尊重用户选择：竖版顺时针转 90° 变横版（63.6°→ 横），不自动转回。
        assert!(rotate_photo(&path, true).unwrap() > 0);
        let img = full(&path);
        assert!(img.width > img.height, "手动顺时针转后应变成横版");
        assert_eq!((img.width, img.height), (h, w));
        // 再逆时针转回去，回到原尺寸。
        rotate_photo(&path, false).unwrap();
        let img = full(&path);
        assert_eq!((img.width, img.height), (w, h));
        // PNG 同样能旋转，且仍是 PNG。
        let png = dir.join("p.png");
        write_portrait(&path, &[], Container::Png, &png, false).unwrap();
        rotate_photo(&png, true).unwrap();
        assert_eq!(Container::from_path(&png), Some(Container::Png));
        let img = full(&png);
        assert_eq!((img.width, img.height), (h, w));
        // 不支持的格式、不存在的文件：报错且不留临时文件。
        assert!(rotate_photo(&dir.join("x.gif"), true).is_err());
        assert!(rotate_photo(&dir.join("nope.jpg"), true).is_err());
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        assert_eq!(names.len(), 2, "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg_quality_option_takes_effect() {
        init_com();
        let dir = test_dir("quality");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 噪点图：质量参数越高，文件越大。若画质设置被悄悄忽略，两个文件会一样大。
        let (w, h) = (192u32, 192u32);
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for i in 0..(w * h) as usize {
            bgra.extend_from_slice(&[
                (i * 7 % 256) as u8,
                (i * 13 % 256) as u8,
                (i * 29 % 256) as u8,
                255,
            ]);
        }
        unsafe {
            let factory = wic_factory().unwrap();
            let bitmap = factory
                .CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppBGRA, w * 4, &bgra)
                .unwrap();
            let source: IWICBitmapSource = bitmap.cast().unwrap();
            let size = |name: &str, quality: Option<f32>| {
                let path = dir.join(name);
                encode_source_with(&factory, &source, Container::Jpeg, &path, quality).unwrap();
                std::fs::metadata(&path).unwrap().len()
            };
            let hi = size("hi.jpg", Some(0.95));
            let lo = size("lo.jpg", Some(0.5));
            assert!(hi > lo * 2, "质量参数应生效：高质量 {hi} 字节应明显大于低质量 {lo} 字节");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dib_with_alpha_mask_composites_on_white() {
        let mut data = vec![0u8; 124 + 8];
        data[0..4].copy_from_slice(&124u32.to_le_bytes());
        data[4..8].copy_from_slice(&2i32.to_le_bytes());
        data[8..12].copy_from_slice(&1i32.to_le_bytes());
        data[12..14].copy_from_slice(&1u16.to_le_bytes());
        data[14..16].copy_from_slice(&32u16.to_le_bytes());
        data[16..20].copy_from_slice(&3u32.to_le_bytes());
        data[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        data[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        data[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        data[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
        // 半透明红、全透明黑。
        data[124..128].copy_from_slice(&[0, 0, 255, 128]);
        data[128..132].copy_from_slice(&[0, 0, 0, 0]);
        let (w, h, bgra) = bmp_to_bgra(&data).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&bgra[0..4], &[127, 127, 255, 255]);
        assert_eq!(&bgra[4..8], &[255, 255, 255, 255]);
        // 没有透明掩码时透明度一律视为不透明，保持原有行为。
        data[52..56].copy_from_slice(&[0, 0, 0, 0]);
        let (_, _, bgra) = bmp_to_bgra(&data).unwrap();
        assert_eq!(&bgra[4..8], &[0, 0, 0, 255]);
    }
}
