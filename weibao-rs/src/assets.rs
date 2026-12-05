//! 前端资源（全部编译进 exe）

pub const INDEX_HTML: &str = include_str!("../assets/index.html");
pub const APP_JS: &str = include_str!("../assets/app.js");
/// 汉字拼音首字母表（自动生成），供搜索/筛选支持 dx -> 电信。
pub const PINYIN_JS: &str = include_str!("../assets/pinyin.js");
pub const STYLE_CSS: &str = include_str!("../assets/style.css");
pub const APP_ICON: &[u8] = include_bytes!("../assets/app.ico");
/// 界面内展示用的 192px PNG（登录页 / 侧边栏品牌位）。
/// 单独嵌入 PNG 是因为浏览器处理 ICO 的尺寸选择不稳定。
pub const APP_LOGO_PNG: &[u8] = include_bytes!("../assets/app-192.png");
/// 亳州学院南湖校区「消防安全场所码」，仅在当前项目名含「亳州学院」时于侧边栏展示。
pub const PROJECT_QR_PNG: &[u8] = include_bytes!("../assets/project-qr.png");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icon_is_ico() {
        assert_eq!(&APP_ICON[0..4], &[0, 0, 1, 0]);
        assert!(APP_ICON.len() > 10_000);
    }
}
