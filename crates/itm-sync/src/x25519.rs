//! X25519（RFC 7748）最小实现。
//!
//! 为什么不用 ring 的 `agreement`：ring 的 `EphemeralPrivateKey` 只允许做一次
//! 密钥协商（`agree_ephemeral` 消费私钥），而 Noise XX 需要对同一个临时密钥
//! 做两次 DH（发起方 e 参与 ee 与 se，响应方 e 参与 ee 与 es）。
//!
//! 正确性由测试保证：用 ring 的 X25519 做对端，随机 32 组交叉验证共享密钥；
//! 另外校验公钥生成（base point 乘法）与已知的迭代向量。

const MASK: u64 = (1 << 51) - 1;
const MASK128: u128 = (1 << 51) - 1;

/// 2^255 - 19 的 5×51 位表示。
const P: [u64; 5] = [
    (1 << 51) - 19,
    (1 << 51) - 1,
    (1 << 51) - 1,
    (1 << 51) - 1,
    (1 << 51) - 1,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fe([u64; 5]);

impl Fe {
    const ZERO: Fe = Fe([0; 5]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    fn from_u64(v: u64) -> Fe {
        Fe([v, 0, 0, 0, 0])
    }

    /// 解码 32 字节小端 u 坐标；最高位按 RFC 7748 忽略。
    fn from_bytes(b: &[u8; 32]) -> Fe {
        let lo = u128::from_le_bytes(b[0..16].try_into().unwrap());
        let hi = u128::from_le_bytes(b[16..32].try_into().unwrap());
        Fe([
            (lo & MASK128) as u64,
            ((lo >> 51) & MASK128) as u64,
            // h2 的 bit0 = 全局 bit102，hi 的 bit0 = 全局 bit128 → 左移 26。
            ((lo >> 102) as u64) | (((hi & 0x1FF_FFFF) as u64) << 26),
            // h3 的 bit0 = 全局 bit153，hi 的 bit25 = 全局 bit153。
            ((hi >> 25) & MASK128) as u64,
            // h4 的 bit0 = 全局 bit204，hi 的 bit76 = 全局 bit204。
            ((hi >> 76) & MASK128) as u64,
        ])
    }

    fn to_bytes(self) -> [u8; 32] {
        let t = carry64(self.0);
        // 判断 t >= p：计算 t + 19，若进位到 bit255 则说明 t >= p。
        let mut u = [t[0] + 19, t[1], t[2], t[3], t[4]];
        let mut c = u[0] >> 51;
        u[0] &= MASK;
        u[1] += c;
        c = u[1] >> 51;
        u[1] &= MASK;
        u[2] += c;
        c = u[2] >> 51;
        u[2] &= MASK;
        u[3] += c;
        c = u[3] >> 51;
        u[3] &= MASK;
        u[4] += c;
        let carry_out = u[4] >> 51;
        u[4] &= MASK;
        let h = if carry_out == 1 { u } else { t };
        let lo = (h[0] as u128) | ((h[1] as u128) << 51) | (((h[2] & 0x3FF_FFFF) as u128) << 102);
        let hi = ((h[2] >> 26) as u128) | ((h[3] as u128) << 25) | ((h[4] as u128) << 76);
        let mut out = [0u8; 32];
        out[0..16].copy_from_slice(&lo.to_le_bytes());
        out[16..32].copy_from_slice(&hi.to_le_bytes());
        out
    }
}

fn carry64(mut t: [u64; 5]) -> [u64; 5] {
    let mut c = t[0] >> 51;
    t[0] &= MASK;
    t[1] += c;
    c = t[1] >> 51;
    t[1] &= MASK;
    t[2] += c;
    c = t[2] >> 51;
    t[2] &= MASK;
    t[3] += c;
    c = t[3] >> 51;
    t[3] &= MASK;
    t[4] += c;
    c = t[4] >> 51;
    t[4] &= MASK;
    t[0] += c * 19;
    c = t[0] >> 51;
    t[0] &= MASK;
    t[1] += c;
    let mut c2 = t[1] >> 51;
    t[1] &= MASK;
    t[2] += c2;
    c2 = t[2] >> 51;
    t[2] &= MASK;
    t[3] += c2;
    c2 = t[3] >> 51;
    t[3] &= MASK;
    t[4] += c2;
    t
}

fn carry128(mut t: [u128; 5]) -> [u64; 5] {
    let mut c = t[0] >> 51;
    t[0] &= MASK128;
    t[1] += c;
    c = t[1] >> 51;
    t[1] &= MASK128;
    t[2] += c;
    c = t[2] >> 51;
    t[2] &= MASK128;
    t[3] += c;
    c = t[3] >> 51;
    t[3] &= MASK128;
    t[4] += c;
    c = t[4] >> 51;
    t[4] &= MASK128;
    t[0] += c * 19;
    c = t[0] >> 51;
    t[0] &= MASK128;
    t[1] += c;
    [
        t[0] as u64,
        t[1] as u64,
        t[2] as u64,
        t[3] as u64,
        t[4] as u64,
    ]
}

fn add(a: &Fe, b: &Fe) -> Fe {
    Fe(carry64([
        a.0[0] + b.0[0],
        a.0[1] + b.0[1],
        a.0[2] + b.0[2],
        a.0[3] + b.0[3],
        a.0[4] + b.0[4],
    ]))
}

fn sub(a: &Fe, b: &Fe) -> Fe {
    // a + 2p - b，保证每个 limb 不下溢。
    Fe(carry64([
        a.0[0] + 2 * P[0] - b.0[0],
        a.0[1] + 2 * P[1] - b.0[1],
        a.0[2] + 2 * P[2] - b.0[2],
        a.0[3] + 2 * P[3] - b.0[3],
        a.0[4] + 2 * P[4] - b.0[4],
    ]))
}

fn mul(a: &Fe, b: &Fe) -> Fe {
    let a = a.0;
    let b = b.0;
    let b1_19 = (b[1] as u128) * 19;
    let b2_19 = (b[2] as u128) * 19;
    let b3_19 = (b[3] as u128) * 19;
    let b4_19 = (b[4] as u128) * 19;
    let t0 = (a[0] as u128) * (b[0] as u128)
        + (a[1] as u128) * b4_19
        + (a[2] as u128) * b3_19
        + (a[3] as u128) * b2_19
        + (a[4] as u128) * b1_19;
    let t1 = (a[0] as u128) * (b[1] as u128)
        + (a[1] as u128) * (b[0] as u128)
        + (a[2] as u128) * b4_19
        + (a[3] as u128) * b3_19
        + (a[4] as u128) * b2_19;
    let t2 = (a[0] as u128) * (b[2] as u128)
        + (a[1] as u128) * (b[1] as u128)
        + (a[2] as u128) * (b[0] as u128)
        + (a[3] as u128) * b4_19
        + (a[4] as u128) * b3_19;
    let t3 = (a[0] as u128) * (b[3] as u128)
        + (a[1] as u128) * (b[2] as u128)
        + (a[2] as u128) * (b[1] as u128)
        + (a[3] as u128) * (b[0] as u128)
        + (a[4] as u128) * b4_19;
    let t4 = (a[0] as u128) * (b[4] as u128)
        + (a[1] as u128) * (b[3] as u128)
        + (a[2] as u128) * (b[2] as u128)
        + (a[3] as u128) * (b[1] as u128)
        + (a[4] as u128) * (b[0] as u128);
    Fe(carry128([t0, t1, t2, t3, t4]))
}

fn square(a: &Fe) -> Fe {
    mul(a, a)
}

fn cswap(swap: u64, a: &mut Fe, b: &mut Fe) {
    let mask = 0u64.wrapping_sub(swap);
    for i in 0..5 {
        let x = mask & (a.0[i] ^ b.0[i]);
        a.0[i] ^= x;
        b.0[i] ^= x;
    }
}

/// z^(p-2)；用固定指数二进制幂，只有在每次 DH 末尾调用一次。
fn invert(z: &Fe) -> Fe {
    // p - 2 = 2^255 - 21，小端字节：0xEB 后 30 个 0xFF，最高字节 0x7F。
    let mut e = [0xFFu8; 32];
    e[0] = 0xEB;
    e[31] = 0x7F;
    let mut r = Fe::ONE;
    for bit in (0..255).rev() {
        r = square(&r);
        if (e[bit / 8] >> (bit % 8)) & 1 == 1 {
            r = mul(&r, z);
        }
    }
    r
}

fn ladder(scalar: &[u8; 32], point: &Fe) -> Fe {
    let mut k = *scalar;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;

    let x1 = *point;
    let mut x2 = Fe::ONE;
    let mut z2 = Fe::ZERO;
    let mut x3 = x1;
    let mut z3 = Fe::ONE;
    let mut swap = 0u64;

    for t in (0..255).rev() {
        let kt = ((k[t / 8] >> (t % 8)) & 1) as u64;
        swap ^= kt;
        cswap(swap, &mut x2, &mut x3);
        cswap(swap, &mut z2, &mut z3);
        swap = kt;

        let a = add(&x2, &z2);
        let aa = square(&a);
        let b = sub(&x2, &z2);
        let bb = square(&b);
        let e = sub(&aa, &bb);
        let c = add(&x3, &z3);
        let d = sub(&x3, &z3);
        let da = mul(&d, &a);
        let cb = mul(&c, &b);
        x3 = square(&add(&da, &cb));
        z3 = mul(&x1, &square(&sub(&da, &cb)));
        x2 = mul(&aa, &bb);
        z2 = mul(&e, &add(&aa, &mul(&e, &Fe::from_u64(121665))));
    }
    cswap(swap, &mut x2, &mut x3);
    cswap(swap, &mut z2, &mut z3);
    mul(&x2, &invert(&z2))
}

/// X25519 标量乘法：返回 scalar * point 的 u 坐标。
pub fn x25519(scalar: &[u8; 32], point: &[u8; 32]) -> [u8; 32] {
    ladder(scalar, &Fe::from_bytes(point)).to_bytes()
}

/// X25519 公钥：scalar * 9。
pub fn x25519_base(scalar: &[u8; 32]) -> [u8; 32] {
    let mut base = [0u8; 32];
    base[0] = 9;
    x25519(scalar, &base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::agreement;
    use ring::rand::{SecureRandom, SystemRandom};

    #[test]
    fn base_point_public_keys_match_ring() {
        // 用 ring 校验：ring 生成私钥并导出公钥；再用 ring 与我们交叉 DH，
        // 若公钥推导有误会立刻暴露。
        let rng = SystemRandom::new();
        for _ in 0..16 {
            let mut scalar = [0u8; 32];
            rng.fill(&mut scalar).unwrap();
            let ours = x25519_base(&scalar);

            let theirs = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rng).unwrap();
            let their_pub = theirs.compute_public_key().unwrap();
            let shared_ring = agreement::agree_ephemeral(
                theirs,
                &agreement::UnparsedPublicKey::new(&agreement::X25519, &ours),
                |k| k.to_vec(),
            )
            .unwrap();
            let shared_ours = x25519(&scalar, their_pub.as_ref().try_into().unwrap());
            assert_eq!(shared_ring, shared_ours);
        }
    }

    #[test]
    fn dh_is_symmetric() {
        let rng = SystemRandom::new();
        for _ in 0..16 {
            let mut a = [0u8; 32];
            let mut b = [0u8; 32];
            rng.fill(&mut a).unwrap();
            rng.fill(&mut b).unwrap();
            let ap = x25519_base(&a);
            let bp = x25519_base(&b);
            assert_eq!(x25519(&a, &bp), x25519(&b, &ap));
        }
    }

    #[test]
    fn rfc7748_iterated_vector() {
        // RFC 7748 §5.2：1 次迭代后 k=u=422c8e7a...（1000 次迭代一致）。
        let mut k = [0u8; 32];
        k[0] = 9;
        let mut u = k;
        for _ in 0..1000 {
            let next = x25519(&k, &u);
            u = k;
            k = next;
        }
        let expect =
            hex("684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51");
        // 1000 次迭代的结果是 684c...；1 次是 422c...，这里按 1000 次断言。
        assert_eq!(k, expect);
    }

    fn hex(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for i in 0..32 {
            out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }
}