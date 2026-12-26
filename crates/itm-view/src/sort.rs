//! 与资源管理器一致的名称排序：数字按数值，其余按字典序。

/// 预计算的自然排序键：一次构造后在 sort_by 中 O(段数) 比较，无任何堆分配。
pub type NaturalKey = (Vec<Segment>, String);

pub fn natural_key(name: &str) -> NaturalKey {
    natural(name)
}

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

/// 零分配自然比较：与 `natural(a).cmp(&natural(b))` 结果完全等价，
/// 但不在每次比较时构造 `Vec<Segment>` 与临时 `String`（万行级台账排序可少上百万次堆分配）。
/// 说明：分段拼接恒等于原串，因此 `(segments, name)` 字典序比较等价于仅比较 segments 序列；
/// UTF-8 多字节字符内部字节不会落在 ASCII 数字区间（0x30..=0x39），按字节切段的边界必为合法字符边界。
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let ba = a.as_bytes();
    let bb = b.as_bytes();
    let (la, lb) = (ba.len(), bb.len());
    let (mut ia, mut ib) = (0usize, 0usize);
    loop {
        if ia >= la && ib >= lb {
            return Ordering::Equal;
        }
        if ia >= la {
            return Ordering::Less;
        }
        if ib >= lb {
            return Ordering::Greater;
        }
        let da = ba[ia].is_ascii_digit();
        let db = bb[ib].is_ascii_digit();
        if da && db {
            let (sa, mut ea) = (ia, ia);
            while ea < la && ba[ea].is_ascii_digit() {
                ea += 1;
            }
            let (sb, mut eb) = (ib, ib);
            while eb < lb && bb[eb].is_ascii_digit() {
                eb += 1;
            }
            let seg_a = &a[sa..ea];
            let seg_b = &b[sb..eb];
            let na = seg_a.trim_start_matches('0');
            let nb = seg_b.trim_start_matches('0');
            let ord = na
                .len()
                .cmp(&nb.len())
                .then_with(|| na.cmp(nb))
                .then_with(|| seg_a.cmp(seg_b));
            if ord != Ordering::Equal {
                return ord;
            }
            ia = ea;
            ib = eb;
        } else if !da && db {
            return Ordering::Less;
        } else if da && !db {
            return Ordering::Greater;
        } else {
            // 双方都是 Text 段：必须各取完整 Text 段（到下一个数字或串尾为止）再比较，
            // 不能直接拿剩余整串比（否则 "a-1" vs "a0" 会把数字位卷进 Text 段比较）。
            let mut ea = ia;
            while ea < la && !ba[ea].is_ascii_digit() {
                ea += 1;
            }
            let mut eb = ib;
            while eb < lb && !bb[eb].is_ascii_digit() {
                eb += 1;
            }
            let ord = a[ia..ea].cmp(&b[ib..eb]);
            if ord != Ordering::Equal {
                return ord;
            }
            ia = ea;
            ib = eb;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{natural, natural_cmp};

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

    #[test]
    fn natural_cmp_matches_allocating_key_on_adversarial_and_random_strings() {
        let atoms = ["", "a", "ab", "-", "0", "00", "1", "01", "2", "10", "12", "中", "楼", "#", "（", "）", "10#"];
        let mut corpus: Vec<String> = Vec::new();
        for &x in &atoms {
            for &y in &atoms {
                for &z in &atoms {
                    corpus.push(format!("{x}{y}{z}"));
                }
            }
        }
        let mut state: u64 = 0x9e3779b97f4a7c15;
        for _ in 0..1500 {
            let mut s = String::new();
            for _ in 0..6 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                s.push_str(atoms[(state as usize) % atoms.len()]);
            }
            corpus.push(s);
        }
        for a in &corpus {
            for b in &corpus {
                let expect = natural(a).cmp(&natural(b));
                let got = natural_cmp(a, b);
                assert_eq!(got, expect, "natural_cmp mismatch for {a:?} vs {b:?}");
            }
        }
        let mut v1 = corpus.clone();
        let mut v2 = corpus.clone();
        v1.sort_by_key(|s| natural(s));
        v2.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v1, v2);
    }
}