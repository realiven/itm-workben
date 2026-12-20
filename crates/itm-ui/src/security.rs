//! 安全相关：运行日志脱敏。

/// 日志脱敏：32 位以上连续十六进制（密钥/哈希/设备 ID）与 6 位数字（配对校验码）。
/// 配对码即使紧邻字母（如 IMG_123456）也掩码，避免照片名/路径里的校验码漏出。
pub fn redact_log(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_hexdigit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            let len = i - start;
            let all_digits = chars[start..i].iter().all(|ch| ch.is_ascii_digit());
            if len >= 32 {
                out.push_str("[已脱敏]");
            } else if len == 6 && all_digits {
                out.push_str("******");
            } else {
                for ch in &chars[start..i] {
                    out.push(*ch);
                }
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_masks_pairing_codes_and_long_hex() {
        let key = "9525a5ebbc813d62c6a8cc51d3a86aab9dcb1ffd0a69707185a661be682a3764";
        let line = format!("校验码 123456 设备 {key} 时间 2026-12-16 20:30:45");
        let out = redact_log(&line);
        assert!(!out.contains("123456"), "{out}");
        assert!(!out.contains(key), "{out}");
        assert!(out.contains("2026-12-16"), "{out}");
        assert!(out.contains("[已脱敏]"), "{out}");
        assert_eq!(redact_log("正常中文日志 1234567"), "正常中文日志 1234567");
    }

    #[test]
    fn redact_masks_six_digits_next_to_letters() {
        // 紧邻字母/下划线的 6 位数字（照片名、路径里的配对码）也必须掩码。
        let out = redact_log("照片 IMG_123456.jpg 与 id_123456 都要盖掉");
        assert!(!out.contains("123456"), "{out}");
        assert!(out.contains("IMG_******.jpg"), "{out}");
    }
}
