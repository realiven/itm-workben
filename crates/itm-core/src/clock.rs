//! 混合逻辑时钟（HLC）。
//!
//! 物理毫秒只用来让时间「看起来合理」；因果先后由逻辑计数器保证。
//! 设备时钟回拨、漂移、时区变化都不会让「后发生的修改」被判成更早。

use std::cmp::Ordering;

use crate::ids::DeviceId;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Hlc {
    pub ms: u64,
    pub counter: u16,
}

impl Hlc {
    pub const ZERO: Self = Self { ms: 0, counter: 0 };

    pub const fn new(ms: u64, counter: u16) -> Self {
        Self { ms, counter }
    }
}

impl Ord for Hlc {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.ms, self.counter).cmp(&(other.ms, other.counter))
    }
}

impl PartialOrd for Hlc {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 单台设备的时钟：每次本地写入调用 [`Clock::send`]，收到远端操作调用 [`Clock::receive`]。
#[derive(Clone, Debug)]
pub struct Clock {
    device: DeviceId,
    last: Hlc,
}

/// 计数器递增一步；到达 `u16::MAX` 时向毫秒进位，保证严格单调。
fn step_hlc(ms: u64, counter: u16) -> Hlc {
    match counter.checked_add(1) {
        Some(next) => Hlc::new(ms, next),
        None => Hlc::new(ms.saturating_add(1), 0),
    }
}

impl Clock {
    pub fn new(device: DeviceId) -> Self {
        Self {
            device,
            last: Hlc::ZERO,
        }
    }

    /// 从持久化状态恢复，重启后 HLC 不倒退。
    pub fn restore(device: DeviceId, last: Hlc) -> Self {
        Self { device, last }
    }

    pub fn device(&self) -> DeviceId {
        self.device
    }

    pub fn last(&self) -> Hlc {
        self.last
    }

    /// 本地写入：保证比本机上一次更大（即使物理时钟回拨）。
    pub fn send(&mut self, now_ms: u64) -> Hlc {
        let ms = now_ms.max(self.last.ms);
        self.last = if ms == self.last.ms {
            step_hlc(ms, self.last.counter)
        } else {
            Hlc::new(ms, 0)
        };
        self.last
    }

    /// 收到远端操作：保证新时间同时大于本地与远端（因果单调）。
    pub fn receive(&mut self, remote: Hlc, now_ms: u64) -> Hlc {
        let ms = now_ms.max(self.last.ms).max(remote.ms);
        self.last = if ms == self.last.ms && ms == remote.ms {
            step_hlc(ms, self.last.counter.max(remote.counter))
        } else if ms == self.last.ms {
            step_hlc(ms, self.last.counter)
        } else if ms == remote.ms {
            step_hlc(ms, remote.counter)
        } else {
            Hlc::new(ms, 0)
        };
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::Id128;

    fn dev() -> DeviceId {
        Id128::derive("device", &["测试机"])
    }

    #[test]
    fn send_is_monotonic_even_when_wall_clock_goes_back() {
        let mut c = Clock::new(dev());
        let a = c.send(1_000);
        let b = c.send(1_000);
        let d = c.send(999);
        assert!(a < b);
        assert!(b < d, "物理时钟回拨后逻辑时间仍必须前进");
        assert_eq!(d.ms, 1_000);
        assert_eq!(d.counter, 2);
    }

    #[test]
    fn receive_dominates_both_sides() {
        let mut c = Clock::new(dev());
        let local = c.send(1_000);
        let remote = Hlc::new(5_000, 7);
        let merged = c.receive(remote, 1_100);
        assert!(merged > remote);
        assert!(merged > local);
        assert_eq!(merged.ms, 5_000);
        assert_eq!(merged.counter, 8);
    }

    #[test]
    fn receive_uses_wall_clock_when_ahead() {
        let mut c = Clock::new(dev());
        let merged = c.receive(Hlc::new(10, 0), 9_000);
        assert_eq!(merged, Hlc::new(9_000, 0));
    }

    #[test]
    fn send_and_receive_carry_when_counter_overflows() {
        let mut c = Clock::restore(dev(), Hlc::new(1_000, u16::MAX));
        let next = c.send(1_000);
        assert_eq!(next, Hlc::new(1_001, 0));
        assert!(next > Hlc::new(1_000, u16::MAX));

        // receive：本地与远端同毫秒且一方为 u16::MAX
        let mut c2 = Clock::restore(dev(), Hlc::new(2_000, 5));
        let merged = c2.receive(Hlc::new(2_000, u16::MAX), 1_000);
        assert_eq!(merged, Hlc::new(2_001, 0));
        assert!(merged > Hlc::new(2_000, u16::MAX));

        // receive：仅本地到达 u16::MAX
        let mut c3 = Clock::restore(dev(), Hlc::new(3_000, u16::MAX));
        let merged3 = c3.receive(Hlc::new(1_000, 1), 500);
        assert_eq!(merged3, Hlc::new(3_001, 0));
        assert!(merged3 > Hlc::new(3_000, u16::MAX));

        // receive：仅远端到达 u16::MAX
        let mut c4 = Clock::new(dev());
        let merged4 = c4.receive(Hlc::new(4_000, u16::MAX), 1_000);
        assert_eq!(merged4, Hlc::new(4_001, 0));
        assert!(merged4 > Hlc::new(4_000, u16::MAX));
    }
}
