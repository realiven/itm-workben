//! 与资源管理器一致的名称排序：数字按数值，其余按字典序。

pub fn natural(name: &str) -> (Vec<Segment>, String) {
    let mut segments = Vec::new();
    let mut digits = String::new();
    let mut text = String::new();
    for ch in name.chars() {
        if ch.is_ascii_digit() {
            if !text.is_empty() {
                segments.push(Segment::Text(std::mem::take(&mut text)));
            }
            digits.push(ch);
        } else {
            if !digits.is_empty() {
                segments.push(Segment::Number(std::mem::take(&mut digits)));
            }
            text.push(ch);
        }
    }
    if !digits.is_empty() {
        segments.push(Segment::Number(digits));
    }
    if !text.is_empty() {
        segments.push(Segment::Text(text));
    }
    (segments, name.to_string())
}

#[derive(PartialEq, Eq)]
pub enum Segment {
    Text(String),
    Number(String),
}

impl Ord for Segment {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Segment::Text(a), Segment::Text(b)) => a.cmp(b),
            (Segment::Number(a), Segment::Number(b)) => {
                // 数字段按数值长度再逐位比较，保证 2 < 10；数值相同再按原串稳定排序。
                let na = a.trim_start_matches('0');
                let nb = b.trim_start_matches('0');
                na.len()
                    .cmp(&nb.len())
                    .then_with(|| na.cmp(nb))
                    .then_with(|| a.cmp(b))
            }
            (Segment::Text(_), Segment::Number(_)) => Ordering::Less,
            (Segment::Number(_), Segment::Text(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for Segment {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::natural;

    #[test]
    fn numbers_sort_by_value_not_text() {
        let mut names = vec!["10#公寓", "2#公寓", "1#公寓", "11#公寓"];
        names.sort_by_key(|name| natural(name));
        assert_eq!(names, vec!["1#公寓", "2#公寓", "10#公寓", "11#公寓"]);
    }

    #[test]
    fn mixed_text_and_numbers() {
        let mut names = vec!["A10", "A2", "A1", "B1"];
        names.sort_by_key(|name| natural(name));
        assert_eq!(names, vec!["A1", "A2", "A10", "B1"]);
    }
}