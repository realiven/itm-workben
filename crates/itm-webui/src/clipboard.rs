//! 系统剪贴板照片读取与暂存：
//! - 支持资源管理器复制的多个图片文件（CF_HDROP，原生路径读取，不弹浏览器权限框）；
//! - 支持截图工具 / 网页复制图片写入的 PNG 格式（注册格式 "PNG"）；
//! - 支持微信 / QQ / GDI 复制的位图（CF_DIB / CF_DIBV5，手动解析为不透明 RGB 再编码 PNG）。
//!
//! 为避免一次把几十张大图 base64 塞进单个 JSON，先把剪贴板内容落到程序数据目录下的
//! `data/tmp/clipboard/<batch_id>/` 暂存目录，前端逐张请求上传（带进度条、可取消），
//! 每张上传成功后立即删除对应暂存文件；取消或异常残留由定期清理兜底。

use serde::Serialize;
use std::path::{Path, PathBuf};

/// 单张图片原始字节上限（与同步单 blob 上限一致，防止误复制超大非照片文件撑爆内存）。
const MAX_CLIP_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
/// DIB 解码总像素硬上限（2400 万像素）：RGB 缓冲最多 72 MB。
/// 边长上限（30000）单独无法拦住 1bpp 低色深大图——像素数据很小但展开成 RGB 会暴涨到 2.7 GB。
const MAX_DIB_PIXELS: u64 = 24_000_000;
/// 暂存目录超过该时长视为残留，下次粘贴前自动清理。
const STALE_BATCH_SECS: u64 = 2 * 60 * 60;

#[derive(Clone, Debug, Serialize)]
pub struct ClipboardStagedItem {
    /// 暂存序号 ID（4 位数字字符串，如 "0001"）。
    pub id: String,
    /// 展示用的原始文件名（或截图默认名）。
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ClipboardVideoItem {
    pub token: String,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ClipboardPrepared {
    pub batch_id: String,
    pub items: Vec<ClipboardStagedItem>,
    /// 剪贴板文件列表中非图片扩展名（或文件夹）被跳过的个数。
    pub non_image_count: usize,
    /// 准备阶段即失败的明细（格式「文件名：原因」，与上传失败明细一致）。
    pub pre_failed: Vec<String>,
    /// 每日巡检混合粘贴时识别到的视频文件（只在 allow_video=true 时返回）。
    /// 视频不复制进暂存目录，只签发有界临时 token 供后端按源文件流式读取入库。
    pub videos: Vec<ClipboardVideoItem>,
}

fn clip_video_tokens() -> &'static std::sync::Mutex<Vec<(String, std::path::PathBuf, u64)>> {
    static M: std::sync::OnceLock<std::sync::Mutex<Vec<(String, std::path::PathBuf, u64)>>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

const MAX_CLIP_VIDEO_TOKENS: usize = 200;

fn register_clip_video_token(path: &std::path::Path, size: u64) -> String {
    let token = format!("cv_{}", itm_store::new_entity_id());
    let mut map = clip_video_tokens().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= MAX_CLIP_VIDEO_TOKENS {
        map.remove(0);
    }
    map.push((token.clone(), path.to_path_buf(), size));
    token
}

/// 凭后端签发的短期 token 解析视频源路径与登记大小（前端无法伪造任意文件路径）。
pub fn resolve_clip_video_token(token: &str) -> Option<(std::path::PathBuf, u64)> {
    if token.is_empty() || token.len() > 80 { return None; }
    let map = clip_video_tokens().lock().unwrap_or_else(|e| e.into_inner());
    map.iter().find(|(t, _, _)| t == token).map(|(_, p, s)| (p.clone(), *s))
}

/// 校验批次目录名：只允许字母数字与连字符，杜绝 `..` / 路径分隔符穿越。
pub fn valid_batch_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// 校验暂存序号 ID：纯数字、1~4 位、数值在 1..=9999。
pub fn valid_staged_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 4
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u32>().map(|n| (1..=9999).contains(&n)).unwrap_or(false)
}

/// 文件名净化：只保留文件名本身，去掉 Windows 非法字符与控制字符。
pub fn sanitize_clip_file_name(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "photo.jpg".to_string());
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .take(120)
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').to_string();
    if trimmed.is_empty() || trimmed.starts_with('.') {
        "photo.jpg".to_string()
    } else {
        trimmed
    }
}

fn is_image_ext_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "bmp"))
        .unwrap_or(false)
}

fn clipboard_root(data_dir: &Path) -> PathBuf {
    data_dir.join("tmp").join("clipboard")
}

/// 清理超过 2 小时的旧暂存批次目录（只动 clipboard 专用目录下的合法批次名子目录）。
pub fn cleanup_stale_batches(data_dir: &Path) {
    let root = clipboard_root(data_dir);
    let Ok(entries) = std::fs::read_dir(&root) else { return };
    let now = std::time::SystemTime::now();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !valid_batch_id(&name) { continue; }
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_dir() { continue; }
        let stale = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs() > STALE_BATCH_SECS)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// 从候选来源列表生成暂存批次（纯文件/字节操作，不依赖 Win32，便于测试与复用）。
pub fn stage_candidates(
    data_dir: &Path,
    candidates: Vec<(String, CandidateSourceKind)>,
    non_image_count: usize,
    mut pre_failed: Vec<String>,
) -> Result<ClipboardPrepared, String> {
    cleanup_stale_batches(data_dir);
    let root = clipboard_root(data_dir);
    std::fs::create_dir_all(&root).map_err(|e| format!("创建剪贴板临时目录失败：{e}"))?;
    let batch_id = itm_store::new_entity_id();
    let batch_dir = root.join(&batch_id);
    std::fs::create_dir_all(&batch_dir).map_err(|e| format!("创建剪贴板批次目录失败：{e}"))?;

    let mut items: Vec<ClipboardStagedItem> = Vec::new();
    for (raw_name, source) in candidates {
        let safe_name = sanitize_clip_file_name(&raw_name);
        if items.len() >= 9999 {
            pre_failed.push(format!("{safe_name}：单次粘贴照片过多（超过 9999 张），剩余已停止"));
            break;
        }
        let seq = items.len() + 1;
        let id = format!("{seq:04}");
        match load_candidate_bytes(source) {
            Ok(bytes) if !bytes.is_empty() && bytes.len() as u64 <= MAX_CLIP_IMAGE_BYTES => {
                // 暂存文件名只用于中转，正式入库时仍会经过 safe_photo_name 与像素处理。
                let stored_name = format!("{id}_{safe_name}");
                match write_staged_file(&batch_dir.join(&stored_name), &bytes) {
                    Ok(()) => {
                        items.push(ClipboardStagedItem {
                            id,
                            name: safe_name,
                            size: bytes.len() as u64,
                        });
                    }
                    Err(e) => pre_failed.push(format!("{safe_name}：{e}")),
                }
            }
            Ok(_) => {
                pre_failed.push(format!("{safe_name}：文件内容为空或超过大小上限"));
            }
            Err(e) => pre_failed.push(format!("{safe_name}：{e}")),
        }
    }

    if items.is_empty() && pre_failed.is_empty() {
        let _ = std::fs::remove_dir_all(&batch_dir);
        return Ok(ClipboardPrepared {
            batch_id: String::new(),
            items,
            non_image_count,
            pre_failed,
            videos: Vec::new(),
        });
    }

    Ok(ClipboardPrepared {
        batch_id,
        items,
        non_image_count,
        pre_failed,
        videos: Vec::new(),
    })
}

/// 暂存候选来源：本地文件路径或直接字节（截图/剪贴板 PNG）。
pub enum CandidateSourceKind {
    FilePath(PathBuf),
    Bytes(Vec<u8>),
}

fn load_candidate_bytes(kind: CandidateSourceKind) -> Result<Vec<u8>, String> {
    match kind {
        CandidateSourceKind::FilePath(p) => {
            let meta = std::fs::metadata(&p).map_err(|e| format!("读取文件信息失败：{e}"))?;
            if !meta.is_file() {
                return Err("不是文件".into());
            }
            if meta.len() > MAX_CLIP_IMAGE_BYTES {
                return Err("文件过大（超过 64 MB）".into());
            }
            std::fs::read(&p).map_err(|e| format!("读取文件失败：{e}"))
        }
        CandidateSourceKind::Bytes(b) => Ok(b),
    }
}

fn write_staged_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败：{e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存临时文件失败：{e}")
    })
}

/// 在指定暂存批次内定位某序号的暂存文件路径（不跟随批次目录外路径）。
fn find_staged_path(data_dir: &Path, batch_id: &str, staged_id: &str) -> Option<PathBuf> {
    if !valid_batch_id(batch_id) || !valid_staged_id(staged_id) {
        return None;
    }
    let dir = clipboard_root(data_dir).join(batch_id);
    let prefix = format!("{staged_id}_");
    let entries = std::fs::read_dir(&dir).ok()?;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with(&prefix) && !name.ends_with(".tmp") {
            if let Ok(ft) = e.file_type() {
                if ft.is_file() {
                    return Some(e.path());
                }
            }
        }
    }
    None
}

/// 读取某张暂存照片字节，返回 (原始展示文件名, 字节)。
pub fn read_staged_photo(data_dir: &Path, batch_id: &str, staged_id: &str) -> Result<(String, Vec<u8>), String> {
    let path = find_staged_path(data_dir, batch_id, staged_id)
        .ok_or_else(|| "剪贴板临时文件已失效，请重新复制后再粘贴".to_string())?;
    let full_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let display = full_name
        .split_once('_')
        .map(|(_, rest)| rest.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(full_name);
    let bytes = std::fs::read(&path).map_err(|e| format!("读取临时照片失败：{e}"))?;
    Ok((display, bytes))
}

/// 上传成功后删除单张暂存文件（只删本批次目录内匹配序号的那一个文件）。
pub fn remove_staged_photo(data_dir: &Path, batch_id: &str, staged_id: &str) {
    if let Some(p) = find_staged_path(data_dir, batch_id, staged_id) {
        let _ = std::fs::remove_file(p);
    }
}

/// 取消或结束时清理整批暂存目录。
pub fn cleanup_clipboard_batch(data_dir: &Path, batch_id: &str) {
    if !valid_batch_id(batch_id) {
        return;
    }
    let dir = clipboard_root(data_dir).join(batch_id);
    if dir.is_dir() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

// ==================== DIB 位图解析（纯函数，跨平台可单测） ====================

fn rd_u16(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(off)?, *b.get(off + 1)?]))
}
fn rd_u32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(off)?, *b.get(off + 1)?, *b.get(off + 2)?, *b.get(off + 3)?,
    ]))
}
fn rd_i32(b: &[u8], off: usize) -> Option<i32> {
    rd_u32(b, off).map(|v| v as i32)
}

fn extract_mask(v: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    if max == 0 {
        return 0;
    }
    (((v & mask) >> shift) as u64 * 255 / max as u64) as u8
}

/// 把剪贴板 CF_DIB / CF_DIBV5 字节解码为 PNG 字节。
/// 注意：Windows 32 位 BI_RGB 位图第 4 字节常为 0（保留位而非透明度），这里统一输出不透明 RGB8，
/// 避免把截图解码成全透明黑图。
pub fn dib_to_png_bytes(dib: &[u8]) -> Result<Vec<u8>, String> {
    if dib.len() < 40 {
        return Err("剪贴板位图头不完整".into());
    }
    let bi_size = rd_u32(dib, 0).unwrap_or(0) as usize;
    if bi_size < 40 || bi_size > dib.len() {
        return Err(format!("不支持的位图头大小：{bi_size}"));
    }
    let width = rd_i32(dib, 4).ok_or("缺少位图宽度")?;
    let height = rd_i32(dib, 8).ok_or("缺少位图高度")?;
    let planes = rd_u16(dib, 12).unwrap_or(1);
    let bpp = rd_u16(dib, 14).unwrap_or(0);
    let compression = rd_u32(dib, 16).unwrap_or(0);
    let clr_used = rd_u32(dib, 32).unwrap_or(0);

    if width <= 0 || height == 0 || width > 30000 || height.abs() > 30000 {
        return Err(format!("位图尺寸异常（{width}×{height}）"));
    }
    if planes != 1 {
        return Err("位图位面数异常".into());
    }
    let (w, h) = (width as u32, height.unsigned_abs());
    let pixel_count = u64::from(w)
        .checked_mul(u64::from(h))
        .ok_or("位图尺寸计算溢出")?;
    if pixel_count > MAX_DIB_PIXELS {
        return Err("图片分辨率过大（超过 2400 万像素），请压缩后再粘贴".into());
    }
    let top_down = height < 0;

    if !matches!(compression, 0 | 3) {
        return Err("剪贴板图片为压缩位图，请先保存为 JPG/PNG 文件后复制文件".into());
    }

    let header_size = bi_size;
    let mut palette_offset = header_size;
    let mut pixel_offset = header_size;
    let (mut rmask, mut gmask, mut bmask) = (0u32, 0u32, 0u32);

    if compression == 3 {
        if header_size == 40 {
            // BITMAPINFOHEADER + 12 字节颜色掩码紧跟在头部后面。
            if dib.len() < 52 {
                return Err("位图颜色掩码缺失".into());
            }
            rmask = rd_u32(dib, 40).unwrap_or(0);
            gmask = rd_u32(dib, 44).unwrap_or(0);
            bmask = rd_u32(dib, 48).unwrap_or(0);
            pixel_offset += 12;
            palette_offset = pixel_offset;
        } else if header_size >= 52 {
            rmask = rd_u32(dib, 40).unwrap_or(0);
            gmask = rd_u32(dib, 44).unwrap_or(0);
            bmask = rd_u32(dib, 48).unwrap_or(0);
        }
    }

    let mut palette: Vec<(u8, u8, u8)> = Vec::new();
    if bpp <= 8 {
        let count = if clr_used > 0 { clr_used } else { 1u32 << bpp } as usize;
        if count > 256 || palette_offset + count * 4 > dib.len() {
            return Err("位图调色板不完整".into());
        }
        for i in 0..count {
            let off = palette_offset + i * 4;
            palette.push((dib[off + 2], dib[off + 1], dib[off]));
        }
        pixel_offset = palette_offset + count * 4;
    }

    let stride = (w as usize)
        .checked_mul(bpp as usize)
        .and_then(|v| v.checked_add(31))
        .map(|v| (v / 32) * 4)
        .ok_or("位图行跨度溢出")?;
    let need = pixel_offset
        .checked_add(stride.checked_mul(h as usize).ok_or("位图过大")?)
        .ok_or("位图过大")?;
    if need > dib.len() {
        return Err("剪贴板位图数据不完整".into());
    }

    let rgb_len = usize::try_from(pixel_count)
        .ok()
        .and_then(|n| n.checked_mul(3))
        .ok_or("位图缓冲区尺寸溢出")?;
    let mut rgb = vec![0u8; rgb_len];
    for y in 0..h as usize {
        let src_y = if top_down { y } else { h as usize - 1 - y };
        let row = &dib[pixel_offset + src_y * stride..pixel_offset + (src_y + 1) * stride];
        for x in 0..w as usize {
            let (r, g, b) = match bpp {
                32 if compression == 3 => {
                    let off = x * 4;
                    let v = u32::from_le_bytes([row[off], row[off + 1], row[off + 2], row[off + 3]]);
                    (extract_mask(v, rmask), extract_mask(v, gmask), extract_mask(v, bmask))
                }
                32 => (row[x * 4 + 2], row[x * 4 + 1], row[x * 4]),
                24 => (row[x * 3 + 2], row[x * 3 + 1], row[x * 3]),
                16 if compression == 3 => {
                    let v = u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]) as u32;
                    (extract_mask(v, rmask), extract_mask(v, gmask), extract_mask(v, bmask))
                }
                16 => {
                    // RGB565
                    let v = u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]) as u32;
                    (extract_mask(v, 0xF800), extract_mask(v, 0x07E0), extract_mask(v, 0x001F))
                }
                8 => {
                    let idx = row[x] as usize;
                    *palette.get(idx).ok_or("位图调色板索引越界")?
                }
                4 => {
                    let byte = row[x / 2];
                    let idx = if x % 2 == 0 { (byte >> 4) as usize } else { (byte & 0x0F) as usize };
                    *palette.get(idx).ok_or("位图调色板索引越界")?
                }
                1 => {
                    let byte = row[x / 8];
                    let bit = (byte >> (7 - (x % 8))) & 1;
                    *palette.get(bit as usize).ok_or("位图调色板索引越界")?
                }
                other => return Err(format!("不支持的位图色深：{other} 位")),
            };
            let dst = (y * w as usize + x) * 3;
            rgb[dst] = r;
            rgb[dst + 1] = g;
            rgb[dst + 2] = b;
        }
    }

    let img = image::RgbImage::from_raw(w, h, rgb).ok_or("位图缓冲区构造失败")?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|e| format!("位图编码 PNG 失败：{e}"))?;
    Ok(cursor.into_inner())
}

// ==================== Windows 原生剪贴板读取 ====================

#[cfg(windows)]
mod win_clip {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    const CF_HDROP_U32: u32 = 15;
    const CF_DIB_U32: u32 = 8;
    const CF_DIBV5_U32: u32 = 17;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe { let _ = CloseClipboard(); }
        }
    }

    fn open_clipboard() -> Result<ClipboardGuard, String> {
        // 剪贴板常被输入法/聊天软件短暂占用几十毫秒：最多尝试 4 次（间隔 40ms，共约 120ms），仍失败再如实提示。
        let mut last_err = None;
        for attempt in 0..4 {
            unsafe {
                match OpenClipboard(HWND(0)) {
                    Ok(()) => return Ok(ClipboardGuard),
                    Err(e) => last_err = Some(e),
                }
            }
            if attempt < 3 {
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        }
        let _ = last_err;
        Err("剪贴板正被其他程序占用，请稍后再点一次粘贴".to_string())
    }

    fn has_format(fmt: u32) -> bool {
        unsafe { IsClipboardFormatAvailable(fmt).is_ok() }
    }

    /// 读取剪贴板句柄对应的全局内存副本（及时解锁并关闭剪贴板后再交给调用方处理）。
    fn read_hglobal_bytes(fmt: u32) -> Result<Vec<u8>, String> {
        unsafe {
            let h: HANDLE = GetClipboardData(fmt).map_err(|e| format!("读取剪贴板数据失败：{e}"))?;
            if h.0 == 0 {
                return Err("剪贴板数据句柄为空".into());
            }
            let hg = HGLOBAL(h.0 as *mut std::ffi::c_void);
            let size = GlobalSize(hg);
            if size == 0 || size as u64 > MAX_CLIP_IMAGE_BYTES {
                return Err("剪贴板数据大小异常".into());
            }
            let ptr = GlobalLock(hg) as *const u8;
            if ptr.is_null() {
                return Err("锁定剪贴板内存失败".into());
            }
            let slice = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(hg);
            Ok(slice)
        }
    }

    fn read_hdrop_paths() -> Result<Vec<PathBuf>, String> {
        unsafe {
            let h = GetClipboardData(CF_HDROP_U32).map_err(|e| format!("读取文件列表失败：{e}"))?;
            if h.0 == 0 {
                return Err("文件列表句柄为空".into());
            }
            let hdrop = HDROP(h.0 as isize);
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
            let mut paths = Vec::with_capacity(count as usize);
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, None) as usize;
                if len == 0 || len > 32768 { continue; }
                let mut buf = vec![0u16; len + 1];
                let got = DragQueryFileW(hdrop, i, Some(&mut buf)) as usize;
                if got > 0 {
                    paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..got])));
                }
            }
            Ok(paths)
        }
    }

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 读取剪贴板中的位图候选（PNG 注册格式优先，其次 DIB），返回 (候选列表, 失败原因)。
    fn read_bitmap_candidates() -> (Vec<(String, CandidateSourceKind)>, Vec<String>) {
        let mut out = Vec::new();
        let mut errs = Vec::new();
        let _guard = match open_clipboard() {
            Ok(g) => g,
            Err(e) => {
                errs.push(format!("剪贴板图片：{e}"));
                return (out, errs);
            }
        };
        let png_fmt = unsafe { RegisterClipboardFormatW(PCWSTR(wide_null("PNG").as_ptr())) };
        if png_fmt != 0 && has_format(png_fmt) {
            if let Ok(bytes) = read_hglobal_bytes(png_fmt) {
                if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
                    out.push(("剪贴板图片.png".to_string(), CandidateSourceKind::Bytes(bytes)));
                    return (out, errs);
                }
            }
        }
        if has_format(CF_DIB_U32) || has_format(CF_DIBV5_U32) {
            let fmt = if has_format(CF_DIB_U32) { CF_DIB_U32 } else { CF_DIBV5_U32 };
            match read_hglobal_bytes(fmt).and_then(|b| dib_to_png_bytes(&b)) {
                Ok(png) => out.push(("剪贴板截图.png".to_string(), CandidateSourceKind::Bytes(png))),
                Err(e) => errs.push(format!("剪贴板图片：{e}")),
            }
        }
        (out, errs)
    }

    /// 从系统剪贴板读取照片并落到暂存目录（文件列表优先，其次 PNG 原图格式，最后 DIB 位图）。
    pub fn read_system_clipboard_to_stage(data_dir: &Path) -> Result<ClipboardPrepared, String> {
        if has_format(CF_HDROP_U32) {
            let paths = {
                let _guard = open_clipboard()?;
                read_hdrop_paths()?
            };
            // 复用共用的文件过滤逻辑；若列表里全是非图片文件（例如 txt），再尝试位图兜底。
            let has_any_img = paths.iter().any(|p| {
                p.is_file() && p.file_name().map(|n| is_image_ext_name(&n.to_string_lossy())).unwrap_or(false)
            });
            if has_any_img {
                return super::stage_clip_paths(data_dir, paths);
            }
            let non_img = paths.len();
            let (bm, errs) = read_bitmap_candidates();
            if !bm.is_empty() || !errs.is_empty() {
                return stage_candidates(data_dir, bm, non_img, errs);
            }
            return stage_candidates(data_dir, Vec::new(), non_img, Vec::new());
        }

        let (bm, errs) = read_bitmap_candidates();
        stage_candidates(data_dir, bm, 0, errs)
    }

    /// 每日巡检混合粘贴版：文件列表里同时识别图片与视频；无文件或纯截图时回落到原位图逻辑。
    pub fn read_system_clipboard_to_stage_with_video(data_dir: &Path) -> Result<ClipboardPrepared, String> {
        if has_format(CF_HDROP_U32) {
            let paths = {
                let _guard = open_clipboard()?;
                read_hdrop_paths()?
            };
            let has_any_img = paths.iter().any(|p| {
                p.is_file() && p.file_name().map(|n| is_image_ext_name(&n.to_string_lossy())).unwrap_or(false)
            });
            let has_any_vid = paths.iter().any(|p| {
                p.is_file() && p.file_name().map(|n| crate::video_upload::safe_video_name(&n.to_string_lossy()).is_some()).unwrap_or(false)
            });
            if has_any_img || has_any_vid {
                return super::stage_clip_paths_with_video(data_dir, paths);
            }
            let non_img = paths.len();
            let (bm, errs) = read_bitmap_candidates();
            if !bm.is_empty() || !errs.is_empty() {
                return stage_candidates(data_dir, bm, non_img, errs);
            }
            return stage_candidates(data_dir, Vec::new(), non_img, Vec::new());
        }
        let (bm, errs) = read_bitmap_candidates();
        stage_candidates(data_dir, bm, 0, errs)
    }
}

/// 剪贴板文件路径列表（CF_HDROP）统一的过滤与暂存入口：
/// 生产环境来自 DragQueryFileW；离屏测试替身清单也走这里，确保过滤逻辑零分叉。
fn stage_clip_paths(data_dir: &Path, paths: Vec<PathBuf>) -> Result<ClipboardPrepared, String> {
    let mut file_cands = Vec::new();
    let mut non_img = 0usize;
    for p in paths {
        let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "未命名".into());
        if is_image_ext_name(&name) && p.is_file() {
            file_cands.push((name, CandidateSourceKind::FilePath(p)));
        } else {
            non_img += 1;
        }
    }
    if !file_cands.is_empty() {
        return stage_candidates(data_dir, file_cands, non_img, Vec::new());
    }
    // 文件列表里没有图片文件时，生产环境可再回退看位图；测试替身只按清单如实返回非图片计数。
    stage_candidates(data_dir, Vec::new(), non_img, Vec::new())
}

/// 带视频识别选项的文件列表过滤（仅每日巡检 allow_video=true 调用）。
/// 图片仍暂存走原照片管线；视频只登记 token 指向源文件（不复制、不读入内存），由视频后台流式入库读取。
fn stage_clip_paths_with_video(data_dir: &Path, paths: Vec<PathBuf>) -> Result<ClipboardPrepared, String> {
    let mut file_cands = Vec::new();
    let mut non_img = 0usize;
    let mut pre_failed: Vec<String> = Vec::new();
    let mut video_items: Vec<ClipboardVideoItem> = Vec::new();
    for p in paths {
        let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "未命名".into());
        if is_image_ext_name(&name) && p.is_file() {
            file_cands.push((name, CandidateSourceKind::FilePath(p)));
        } else if crate::video_upload::safe_video_name(&name).is_some() && p.is_file() {
            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            if size == 0 || size > itm_sync::photosync::MAX_VIDEO_SIZE {
                pre_failed.push(format!("{name}：视频文件为空或超过单个大小上限（{} MB）", itm_sync::photosync::MAX_VIDEO_SIZE / 1024 / 1024));
            } else if video_items.len() >= crate::video_upload::MAX_FILES_PER_BATCH {
                pre_failed.push(format!("{name}：单次粘贴视频过多（超过 {} 个），剩余已停止", crate::video_upload::MAX_FILES_PER_BATCH));
            } else {
                let token = register_clip_video_token(&p, size);
                video_items.push(ClipboardVideoItem { token, name, size });
            }
        } else {
            non_img += 1;
        }
    }
    if !file_cands.is_empty() {
        let mut out = stage_candidates(data_dir, file_cands, non_img, pre_failed)?;
        out.videos = video_items;
        return Ok(out);
    }
    // 纯视频粘贴：正常成功返回 videos，图片项为空，不报错
    Ok(ClipboardPrepared {
        batch_id: String::new(),
        items: Vec::new(),
        non_image_count: non_img,
        pre_failed,
        videos: video_items,
    })
}

/// 按 allow_video 参数读取系统剪贴板：默认 false 与原函数完全一致（实测/承租永远不收视频）；
/// allow_video=true（仅每日巡检）支持图片文件与视频文件混合粘贴。
pub fn prepare_system_clipboard_with_opts(data_dir: &Path, allow_video: bool) -> Result<ClipboardPrepared, String> {
    if !allow_video {
        return prepare_system_clipboard(data_dir);
    }
    if std::env::var("ITM_OFFSCREEN").as_deref() == Ok("1") {
        if let Ok(list_file) = std::env::var("ITM_TEST_CLIP_FILES") {
            let text = std::fs::read_to_string(&list_file).unwrap_or_default();
            let paths: Vec<PathBuf> = text.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).map(PathBuf::from).collect();
            return stage_clip_paths_with_video(data_dir, paths);
        }
    }
    #[cfg(windows)]
    { win_clip::read_system_clipboard_to_stage_with_video(data_dir) }
    #[cfg(not(windows))]
    { Err("当前平台不支持系统剪贴板读取".into()) }
}

/// 从系统剪贴板读取照片并暂存到 `data/tmp/clipboard/<batch>/`。
#[cfg(windows)]
pub fn prepare_system_clipboard(data_dir: &Path) -> Result<ClipboardPrepared, String> {
    // 离屏自动化测试替身（仅在 ITM_OFFSCREEN=1 且显式设置 ITM_TEST_CLIP_FILES 时生效）：
    // 清单每行一个文件路径，模拟资源管理器里复制的一批文件；绝不打开/修改用户真实剪贴板。
    // 正常用户启动没有 ITM_OFFSCREEN=1，永远走下方真实 Win32 剪贴板读取。
    if std::env::var("ITM_OFFSCREEN").as_deref() == Ok("1") {
        if let Ok(list_file) = std::env::var("ITM_TEST_CLIP_FILES") {
            let text = std::fs::read_to_string(&list_file).unwrap_or_default();
            let paths: Vec<PathBuf> = text.lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .map(PathBuf::from)
                .collect();
            return stage_clip_paths(data_dir, paths);
        }
    }
    win_clip::read_system_clipboard_to_stage(data_dir)
}

#[cfg(not(windows))]
pub fn prepare_system_clipboard(_data_dir: &Path) -> Result<ClipboardPrepared, String> {
    Err("当前平台不支持系统剪贴板读取".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dib24(w: i32, h: i32, pixels_top_down_rgb: &[(u8, u8, u8)]) -> Vec<u8> {
        let stride = (((w as usize * 24 + 31) / 32) * 4) as usize;
        let img_size = stride * h.unsigned_abs() as usize;
        let mut d = vec![0u8; 40 + img_size];
        d[0..4].copy_from_slice(&40u32.to_le_bytes());
        d[4..8].copy_from_slice(&w.to_le_bytes());
        d[8..12].copy_from_slice(&h.to_le_bytes());
        d[12..14].copy_from_slice(&1u16.to_le_bytes());
        d[14..16].copy_from_slice(&24u16.to_le_bytes());
        d[20..24].copy_from_slice(&(img_size as u32).to_le_bytes());
        let hh = h.unsigned_abs() as usize;
        for y in 0..hh {
            let src_y = if h < 0 { y } else { hh - 1 - y };
            for x in 0..w as usize {
                let (r, g, b) = pixels_top_down_rgb[y * w as usize + x];
                let off = 40 + src_y * stride + x * 3;
                d[off] = b;
                d[off + 1] = g;
                d[off + 2] = r;
            }
        }
        d
    }

    fn make_dib32(w: i32, h: i32, argb_top_down: &[(u8, u8, u8)]) -> Vec<u8> {
        let stride = (w as usize) * 4;
        let img_size = stride * h.unsigned_abs() as usize;
        let mut d = vec![0u8; 40 + img_size];
        d[0..4].copy_from_slice(&40u32.to_le_bytes());
        d[4..8].copy_from_slice(&w.to_le_bytes());
        d[8..12].copy_from_slice(&h.to_le_bytes());
        d[12..14].copy_from_slice(&1u16.to_le_bytes());
        d[14..16].copy_from_slice(&32u16.to_le_bytes());
        let hh = h.unsigned_abs() as usize;
        for y in 0..hh {
            let src_y = if h < 0 { y } else { hh - 1 - y };
            for x in 0..w as usize {
                let (r, g, b) = argb_top_down[y * w as usize + x];
                let off = 40 + src_y * stride + x * 4;
                d[off] = b;
                d[off + 1] = g;
                d[off + 2] = r;
                d[off + 3] = 0; // Windows 常见保留字节为 0：不能被当成透明
            }
        }
        d
    }

    #[test]
    fn dib24_bottom_up_decodes_correct_pixels() {
        // 2x2：上排 红/绿，下排 蓝/白；行跨度 6 -> 对齐 8 字节
        let px = [
            (255, 0, 0), (0, 255, 0),
            (0, 0, 255), (255, 255, 255),
        ];
        let dib = make_dib24(2, 2, &px);
        let png = dib_to_png_bytes(&dib).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 255, 0]);
        assert_eq!(decoded.get_pixel(0, 1).0, [0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 1).0, [255, 255, 255]);
    }

    #[test]
    fn dib32_top_down_zero_alpha_becomes_opaque_rgb() {
        let px = [(10, 20, 30), (40, 50, 60), (70, 80, 90), (100, 110, 120)];
        let dib = make_dib32(2, -2, &px); // 负高度 top-down
        let png = dib_to_png_bytes(&dib).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(decoded.get_pixel(0, 0).0, [10, 20, 30]);
        assert_eq!(decoded.get_pixel(1, 1).0, [100, 110, 120]);
    }

    #[test]
    fn stage_read_remove_and_path_safety() {
        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("clip-stage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let cands = vec![
            ("IMG_1.jpg".to_string(), CandidateSourceKind::Bytes(b"abc".to_vec())),
            ("../evil:2.png".to_string(), CandidateSourceKind::Bytes(b"defg".to_vec())),
        ];
        let prepared = stage_candidates(&base, cands, 2, Vec::new()).unwrap();
        assert!(valid_batch_id(&prepared.batch_id));
        assert_eq!(prepared.items.len(), 2);
        assert_eq!(prepared.non_image_count, 2);
        assert_eq!(prepared.items[1].name, "evil2.png");

        let (name0, b0) = read_staged_photo(&base, &prepared.batch_id, "0001").unwrap();
        assert_eq!(name0, "IMG_1.jpg");
        assert_eq!(b0, b"abc");
        let (name1, b1) = read_staged_photo(&base, &prepared.batch_id, "0002").unwrap();
        assert_eq!(name1, "evil2.png");
        assert_eq!(b1, b"defg");

        // 路径穿越与非法批次名一律拒绝
        assert!(read_staged_photo(&base, "../..", "0001").is_err());
        assert!(read_staged_photo(&base, &prepared.batch_id, "../1").is_err());
        cleanup_clipboard_batch(&base, "../../other");
        assert!(clipboard_root(&base).join(&prepared.batch_id).is_dir(), "穿越清理不得删掉合法目录");

        remove_staged_photo(&base, &prepared.batch_id, "0001");
        assert!(read_staged_photo(&base, &prepared.batch_id, "0001").is_err());
        assert!(read_staged_photo(&base, &prepared.batch_id, "0002").is_ok(), "只删指定张，不影响同批其它照片");

        cleanup_clipboard_batch(&base, &prepared.batch_id);
        assert!(!clipboard_root(&base).join(&prepared.batch_id).exists());

        // 空候选不留垃圾目录
        let empty = stage_candidates(&base, Vec::new(), 0, Vec::new()).unwrap();
        assert!(empty.batch_id.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
    #[test]
    fn mixed_and_pure_video_clip_paths_stage_tokens_without_copying_source() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp")
            .join(format!("clip-video-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("data");
        let src_dir = base.join("source");
        std::fs::create_dir_all(&src_dir).unwrap();
        let img1 = src_dir.join("a.jpg");
        std::fs::write(&img1, b"\xff\xd8\xff\xe0fakejpgbytes").unwrap();
        let vid1 = src_dir.join("v1.mp4");
        std::fs::write(&vid1, vec![7u8; 2048]).unwrap();
        let vid2 = src_dir.join("v2.mov");
        std::fs::write(&vid2, vec![9u8; 4096]).unwrap();
        let txt = src_dir.join("note.txt");
        std::fs::write(&txt, b"hello").unwrap();

        let out = stage_clip_paths_with_video(&data_dir, vec![img1.clone(), vid1.clone(), txt.clone(), vid2.clone()]).unwrap();
        assert_eq!(out.items.len(), 1, "混合列表里 1 张图片进图片暂存");
        assert_eq!(out.videos.len(), 2, "混合列表里 2 个视频进视频 token 列表");
        assert_eq!(out.non_image_count, 1, "txt 计为 1 个非媒体跳过");
        for v in &out.videos {
            let (p, sz) = resolve_clip_video_token(&v.token).expect("token 必须能解析");
            assert_eq!(sz, v.size);
            assert!(p == vid1 || p == vid2);
        }
        // 视频未复制进剪贴板图片暂存目录
        let cb_dir = data_dir.join("tmp").join("clipboard").join(&out.batch_id);
        let staged_cnt = std::fs::read_dir(&cb_dir).unwrap().count();
        assert_eq!(staged_cnt, 1, "剪贴板暂存目录里只应有 1 张图片，不应复制视频");

        // 纯视频粘贴也返回成功（不报错）
        let pure = stage_clip_paths_with_video(&data_dir, vec![vid1.clone()]).unwrap();
        assert_eq!(pure.videos.len(), 1);
        assert_eq!(pure.items.len(), 0);
        assert!(pure.batch_id.is_empty());

        assert!(resolve_clip_video_token("cv_forged_never_exists").is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

}
