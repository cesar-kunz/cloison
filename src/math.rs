//! `Math`'s transcendental functions, as fdlibm computes them (Sun's
//! freely distributable libm, 5.3), which is what V8 ships
//! (`base/ieee754.cc`). The platform's `libm` gives results that differ in
//! the last bit between systems (Apple's `tan(1)`, `asin(0.5)` and
//! `acos(0.5)` against glibc's), so a script's numbers would depend on the
//! host. These are bit-for-bit Node's on every platform.
//!
//! Each function is a direct port of its fdlibm source (`k_sin.c`,
//! `k_cos.c`, `k_tan.c`, `e_rem_pio2.c`, `k_rem_pio2.c`, `s_sin.c`,
//! `s_cos.c`, `s_tan.c`, `e_asin.c`, `e_acos.c`, `s_atan.c`, `e_atan2.c`,
//! `e_exp.c`, `e_log.c`, `s_scalbn.c`, `s_expm1.c`, `s_log1p.c`,
//! `e_log10.c`, `e_acosh.c`, `s_asinh.c`, `e_atanh.c`, `s_tanh.c`; and
//! FreeBSD's `e_log2.c` and `s_cbrt.c`, and V8's `cosh` and `sinh`, as
//! `ieee754.cc` has them), with the same operation order,
//! since that is what fixes the rounding. `sqrt` is exact everywhere and
//! stays the hardware's.
//!
//! `pow` is the exception: fdlibm's is too often a bit off, and V8 no
//! longer uses it either. It is Arm Optimized Routines' (see `pow`), ported
//! the same way, so the same on every platform too.
//!
//! The notices of what is ported here:
//!
//! fdlibm: Copyright (C) 1993 by Sun Microsystems, Inc. All rights
//! reserved. Developed at SunSoft, a Sun Microsystems, Inc. business.
//! Permission to use, copy, modify, and distribute this software is
//! freely granted, provided that this notice is preserved.
//!
//! Arm Optimized Routines (`math/pow.c`; its tables are in
//! `math_pow_data.rs`): Copyright (c) 2018-2020, Arm Limited.
//! SPDX-License-Identifier: MIT OR Apache-2.0 WITH LLVM-exception.
//!
//! So fdlibm's idioms stay as written, where Clippy would change them:
//! `x - x` and `x / x` make NaN or raise flags on purpose (`eq_op`), its
//! constants keep all their digits (`excessive_precision`), and some are
//! near `π`'s or `ln 2`'s without being them (`approx_constant`).
#![allow(clippy::eq_op, clippy::excessive_precision, clippy::approx_constant)]

/// The high 32 bits, as fdlibm's `__HI`.
#[inline(always)]
fn hi(x: f64) -> i32 {
    (x.to_bits() >> 32) as i32
}

/// The low 32 bits, as fdlibm's `__LO`.
#[inline(always)]
fn lo(x: f64) -> u32 {
    x.to_bits() as u32
}

#[inline(always)]
fn with_hi(x: f64, h: i32) -> f64 {
    f64::from_bits(((h as u32 as u64) << 32) | (x.to_bits() & 0xFFFF_FFFF))
}

#[inline(always)]
fn with_lo(x: f64, l: u32) -> f64 {
    f64::from_bits((x.to_bits() & 0xFFFF_FFFF_0000_0000) | l as u64)
}

#[inline(always)]
fn from_words(h: i32, l: u32) -> f64 {
    f64::from_bits(((h as u32 as u64) << 32) | l as u64)
}

const HUGE: f64 = 1.0e300;
const TINY: f64 = 1.0e-300;
const TWO54: f64 = 1.80143985094819840000e+16;
const TWOM54: f64 = 5.55111512312578270212e-17;
const TWO24: f64 = 1.67772160000000000000e+07;
const TWON24: f64 = 5.96046447753906250000e-08;

/// `x * 2^n`, exactly as fdlibm's `scalbn` rounds it (subnormal results
/// included).
fn scalbn(x: f64, n: i32) -> f64 {
    let mut x = x;
    let mut hx = hi(x);
    let lx = lo(x);
    let mut k = (hx & 0x7ff00000) >> 20;
    if k == 0 {
        if (lx | (hx & 0x7fffffff) as u32) == 0 {
            return x;
        }
        x *= TWO54;
        hx = hi(x);
        k = ((hx & 0x7ff00000) >> 20) - 54;
        if n < -50000 {
            return TINY * x;
        }
    }
    if k == 0x7ff {
        return x + x;
    }
    k += n;
    if k > 0x7fe {
        return HUGE * x.signum() * HUGE;
    }
    if k > 0 {
        return with_hi(x, (hx & 0x800fffff_u32 as i32) | (k << 20));
    }
    if k <= -54 {
        return if n > 50000 { HUGE * x.signum() * HUGE } else { TINY * x.signum() * TINY };
    }
    k += 54;
    with_hi(x, (hx & 0x800fffff_u32 as i32) | (k << 20)) * TWOM54
}

// ---- Trigonometry ----

/// sin on [-pi/4, pi/4], `x + y` the argument, `y` the tail of a reduction
/// (`iy` false: `y` is 0).
fn k_sin(x: f64, y: f64, iy: bool) -> f64 {
    const S1: f64 = -1.66666666666666324348e-01;
    const S2: f64 = 8.33333333332248946124e-03;
    const S3: f64 = -1.98412698298579493134e-04;
    const S4: f64 = 2.75573137070700676789e-06;
    const S5: f64 = -2.50507602534068634195e-08;
    const S6: f64 = 1.58969099521155010221e-10;
    let ix = hi(x) & 0x7fffffff;
    if ix < 0x3e400000 {
        // |x| < 2^-27
        return x;
    }
    let z = x * x;
    let v = z * x;
    let r = S2 + z * (S3 + z * (S4 + z * (S5 + z * S6)));
    if !iy { x + v * (S1 + z * r) } else { x - ((z * (0.5 * y - v * r) - y) - v * S1) }
}

/// cos on [-pi/4, pi/4], `x + y` the argument.
fn k_cos(x: f64, y: f64) -> f64 {
    const C1: f64 = 4.16666666666666019037e-02;
    const C2: f64 = -1.38888888888741095749e-03;
    const C3: f64 = 2.48015872894767294178e-05;
    const C4: f64 = -2.75573143513906633035e-07;
    const C5: f64 = 2.08757232129817482790e-09;
    const C6: f64 = -1.13596475577881948265e-11;
    let ix = hi(x) & 0x7fffffff;
    if ix < 0x3e400000 {
        return 1.0;
    }
    let z = x * x;
    let r = z * (C1 + z * (C2 + z * (C3 + z * (C4 + z * (C5 + z * C6)))));
    if ix < 0x3FD33333 {
        // |x| < 0.3
        1.0 - (0.5 * z - (z * r - x * y))
    } else {
        let qx = if ix > 0x3fe90000 {
            // x > 0.78125
            0.28125
        } else {
            from_words(ix - 0x00200000, 0)
        };
        let hz = 0.5 * z - qx;
        let a = 1.0 - qx;
        a - (hz - (z * r - x * y))
    }
}

/// tan on [-pi/4, pi/4], `x + y` the argument; `iy` 1 for tan, -1 for
/// -1/tan.
fn k_tan(x: f64, y: f64, iy: i32) -> f64 {
    const T: [f64; 13] = [
        3.33333333333334091986e-01,
        1.33333333333201242699e-01,
        5.39682539762260521377e-02,
        2.18694882948595424599e-02,
        8.86323982359930005737e-03,
        3.59207910759131235356e-03,
        1.45620945432529025516e-03,
        5.88041240820264096874e-04,
        2.46463134818469906812e-04,
        7.81794442939557092300e-05,
        7.14072491382608190305e-05,
        -1.85586374855275456654e-05,
        2.59073051863633712884e-05,
    ];
    const PIO4: f64 = 7.85398163397448278999e-01;
    const PIO4LO: f64 = 3.06161699786838301793e-17;
    let (mut x, mut y) = (x, y);
    let hx = hi(x);
    let ix = hx & 0x7fffffff;
    if ix < 0x3e300000 {
        // |x| < 2^-28
        if ((ix as u32 | lo(x)) | (iy + 1) as u32) == 0 {
            return 1.0 / x.abs();
        }
        if iy == 1 {
            return x;
        }
        // -1/(x+y), carefully.
        let w = x + y;
        let z = with_lo(w, 0);
        let v = y - (z - x);
        let a = -1.0 / w;
        let t = with_lo(a, 0);
        let s = 1.0 + t * z;
        return t + a * (s + t * v);
    }
    if ix >= 0x3FE59428 {
        // |x| >= 0.6744
        if hx < 0 {
            x = -x;
            y = -y;
        }
        let z = PIO4 - x;
        let w = PIO4LO - y;
        x = z + w;
        y = 0.0;
    }
    let z = x * x;
    let w = z * z;
    let r = T[1] + w * (T[3] + w * (T[5] + w * (T[7] + w * (T[9] + w * T[11]))));
    let v = z * (T[2] + w * (T[4] + w * (T[6] + w * (T[8] + w * (T[10] + w * T[12])))));
    let s = z * x;
    let mut r = y + z * (s * (r + v) + y);
    r += T[0] * s;
    let w = x + r;
    if ix >= 0x3FE59428 {
        let v = iy as f64;
        return (1 - ((hx >> 30) & 2)) as f64 * (v - 2.0 * (x - (w * w / (w + v) - r)));
    }
    if iy == 1 {
        return w;
    }
    // -1.0/(x+r), accurately.
    let z = with_lo(w, 0);
    let v = r - (z - x);
    let a = -1.0 / w;
    let t = with_lo(a, 0);
    let s = 1.0 + t * z;
    t + a * (s + t * v)
}

/// 2/pi, 24 bits per entry: `k_rem_pio2`'s table.
const IPIO2: [i32; 66] = [
    0xA2F983, 0x6E4E44, 0x1529FC, 0x2757D1, 0xF534DD, 0xC0DB62, 0x95993C, 0x439041, 0xFE5163, 0xABDEBB, 0xC561B7,
    0x246E3A, 0x424DD2, 0xE00649, 0x2EEA09, 0xD1921C, 0xFE1DEB, 0x1CB129, 0xA73EE8, 0x8235F5, 0x2EBB44, 0x84E99C,
    0x7026B4, 0x5F7E41, 0x3991D6, 0x398353, 0x39F49C, 0x845F8B, 0xBDF928, 0x3B1FF8, 0x97FFDE, 0x05980F, 0xEF2F11,
    0x8B5A0A, 0x6D1F6D, 0x367ECF, 0x27CB09, 0xB74F46, 0x3F669E, 0x5FEA2D, 0x7527BA, 0xC7EBE5, 0xF17B3D, 0x0739F7,
    0x8A5292, 0xEA6BFB, 0x5FB11F, 0x8D5D08, 0x560330, 0x46FC7B, 0x6BABF0, 0xCFBC20, 0x9AF436, 0x1DA9E3, 0x91615E,
    0xE61B08, 0x659985, 0x5F14A0, 0x68408D, 0xFFD880, 0x4D7327, 0x310606, 0x1556CA, 0x73A8C9, 0x60E27B, 0xC08C6B,
];

/// pi/2 in 24-bit pieces.
const PIO2: [f64; 8] = [
    1.57079625129699707031e+00,
    7.54978941586159635335e-08,
    5.39030252995776476554e-15,
    3.28200341580791294123e-22,
    1.27065575308067607349e-29,
    1.22933308981111328932e-36,
    2.73370053816464559624e-44,
    2.16741683877804979684e-51,
];

/// Reduce a large argument: `x` is `nx` doubles of 24 bits each (the
/// mantissa of |x| in pieces), scaled by `2^e0`. Returns `n mod 8` and
/// writes the remainder `(|x| mod pi/2)` as `y[0] + y[1]`, with `prec` 2
/// (two doubles).
fn k_rem_pio2(x: &[f64], y: &mut [f64; 2], e0: i32, nx: usize) -> i32 {
    const JK: usize = 4; // init_jk[prec = 2]
    const JP: usize = JK;
    let mut iq = [0i32; 20];
    let mut f = [0.0f64; 20];
    let mut fq = [0.0f64; 20];
    let mut q = [0.0f64; 20];

    let jx = nx - 1;
    let jv = ((e0 - 3) / 24).max(0);
    let mut q0 = e0 - 24 * (jv + 1);

    // f[0..=jx+jk] = ipio2[jv-jx..]
    let mut j = jv - jx as i32;
    let m = jx + JK;
    for fi in f.iter_mut().take(m + 1) {
        *fi = if j < 0 { 0.0 } else { IPIO2[j as usize] as f64 };
        j += 1;
    }
    // q[0..=jk]
    for i in 0..=JK {
        let mut fw = 0.0;
        for j in 0..=jx {
            fw += x[j] * f[jx + i - j];
        }
        q[i] = fw;
    }

    let mut jz = JK;
    let mut n;
    let mut ih;
    let mut z;
    loop {
        // Distill q[] into iq[] reversingly.
        z = q[jz];
        let mut i = 0;
        let mut j = jz;
        while j > 0 {
            let fw = ((TWON24 * z) as i32) as f64;
            iq[i] = (z - TWO24 * fw) as i32;
            z = q[j - 1] + fw;
            i += 1;
            j -= 1;
        }

        // n
        z = scalbn(z, q0);
        z -= 8.0 * (z * 0.125).floor();
        n = z as i32;
        z -= n as f64;
        ih = 0;
        if q0 > 0 {
            let i = iq[jz - 1] >> (24 - q0);
            n += i;
            iq[jz - 1] -= i << (24 - q0);
            ih = iq[jz - 1] >> (23 - q0);
        } else if q0 == 0 {
            ih = iq[jz - 1] >> 23;
        } else if z >= 0.5 {
            ih = 2;
        }
        if ih > 0 {
            n += 1;
            let mut carry = 0;
            for item in iq.iter_mut().take(jz) {
                let j = *item;
                if carry == 0 {
                    if j != 0 {
                        carry = 1;
                        *item = 0x1000000 - j;
                    }
                } else {
                    *item = 0xffffff - j;
                }
            }
            if q0 > 0 {
                match q0 {
                    1 => iq[jz - 1] &= 0x7fffff,
                    2 => iq[jz - 1] &= 0x3fffff,
                    _ => {}
                }
            }
            if ih == 2 {
                z = 1.0 - z;
                if carry != 0 {
                    z -= scalbn(1.0, q0);
                }
            }
        }

        // Recompute if z == 0 and the remaining terms are all zero.
        if z == 0.0 {
            let mut j = 0;
            let mut i = jz as i32 - 1;
            while i >= JK as i32 {
                j |= iq[i as usize];
                i -= 1;
            }
            if j == 0 {
                let mut k = 1;
                while iq[JK - k] == 0 {
                    k += 1;
                }
                for i in jz + 1..=jz + k {
                    f[jx + i] = IPIO2[jv as usize + i] as f64;
                    let mut fw = 0.0;
                    for j in 0..=jx {
                        fw += x[j] * f[jx + i - j];
                    }
                    q[i] = fw;
                }
                jz += k;
                continue;
            }
        }
        break;
    }

    // Chop off zero terms.
    if z == 0.0 {
        jz -= 1;
        q0 -= 24;
        while iq[jz] == 0 {
            jz -= 1;
            q0 -= 24;
        }
    } else {
        z = scalbn(z, -q0);
        if z >= TWO24 {
            let fw = ((TWON24 * z) as i32) as f64;
            iq[jz] = (z - TWO24 * fw) as i32;
            jz += 1;
            q0 += 24;
            iq[jz] = fw as i32;
        } else {
            iq[jz] = z as i32;
        }
    }

    // The chunks as doubles.
    let mut fw = scalbn(1.0, q0);
    let mut i = jz as i32;
    while i >= 0 {
        q[i as usize] = fw * iq[i as usize] as f64;
        fw *= TWON24;
        i -= 1;
    }

    // PIO2[0..=jp] * q[jz..=0]
    let mut i = jz as i32;
    while i >= 0 {
        let iu = i as usize;
        let mut fw = 0.0;
        let mut k = 0;
        while k <= JP && k <= jz - iu {
            fw += PIO2[k] * q[iu + k];
            k += 1;
        }
        fq[jz - iu] = fw;
        i -= 1;
    }

    // Compress fq[] into y[] (prec 2).
    let mut fw = 0.0;
    let mut i = jz as i32;
    while i >= 0 {
        fw += fq[i as usize];
        i -= 1;
    }
    y[0] = if ih == 0 { fw } else { -fw };
    let mut fw = fq[0] - fw;
    for item in fq.iter().take(jz + 1).skip(1) {
        fw += item;
    }
    y[1] = if ih == 0 { fw } else { -fw };
    n & 7
}

/// The high words of `n * pi/2`, n = 1..=32: where the medium-size
/// reduction must check for cancellation.
const NPIO2_HW: [i32; 32] = [
    0x3FF921FB, 0x400921FB, 0x4012D97C, 0x401921FB, 0x401F6A7A, 0x4022D97C, 0x4025FDBB, 0x402921FB, 0x402C463A,
    0x402F6A7A, 0x4031475C, 0x4032D97C, 0x40346B9C, 0x4035FDBB, 0x40378FDB, 0x403921FB, 0x403AB41B, 0x403C463A,
    0x403DD85A, 0x403F6A7A, 0x40407E4C, 0x4041475C, 0x4042106C, 0x4042D97C, 0x4043A28C, 0x40446B9C, 0x404534AC,
    0x4045FDBB, 0x4046C6CB, 0x40478FDB, 0x404858EB, 0x404921FB,
];

/// `x mod pi/2`: the quadrant `n` (mod 4 matters) and the remainder as
/// `y[0] + y[1]`.
fn rem_pio2(x: f64, y: &mut [f64; 2]) -> i32 {
    const INVPIO2: f64 = 6.36619772367581382433e-01;
    const PIO2_1: f64 = 1.57079632673412561417e+00;
    const PIO2_1T: f64 = 6.07710050650619224932e-11;
    const PIO2_2: f64 = 6.07710050630396597660e-11;
    const PIO2_2T: f64 = 2.02226624879595063154e-21;
    const PIO2_3: f64 = 2.02226624871116645580e-21;
    const PIO2_3T: f64 = 8.47842766036889956997e-32;

    let hx = hi(x);
    let ix = hx & 0x7fffffff;
    if ix <= 0x3fe921fb {
        // |x| <= pi/4, no reduction
        y[0] = x;
        y[1] = 0.0;
        return 0;
    }
    if ix < 0x4002d97c {
        // |x| < 3pi/4: n = +-1
        if hx > 0 {
            let mut z = x - PIO2_1;
            if ix != 0x3ff921fb {
                y[0] = z - PIO2_1T;
                y[1] = (z - y[0]) - PIO2_1T;
            } else {
                z -= PIO2_2;
                y[0] = z - PIO2_2T;
                y[1] = (z - y[0]) - PIO2_2T;
            }
            return 1;
        } else {
            let mut z = x + PIO2_1;
            if ix != 0x3ff921fb {
                y[0] = z + PIO2_1T;
                y[1] = (z - y[0]) + PIO2_1T;
            } else {
                z += PIO2_2;
                y[0] = z + PIO2_2T;
                y[1] = (z - y[0]) + PIO2_2T;
            }
            return -1;
        }
    }
    if ix <= 0x413921fb {
        // |x| <= 2^19 * pi/2, medium size
        let t = x.abs();
        let n = (t * INVPIO2 + 0.5) as i32;
        let fnn = n as f64;
        let mut r = t - fnn * PIO2_1;
        let mut w = fnn * PIO2_1T;
        if n < 32 && ix != NPIO2_HW[n as usize - 1] {
            y[0] = r - w;
        } else {
            let j = ix >> 20;
            y[0] = r - w;
            let i = j - ((hi(y[0]) >> 20) & 0x7ff);
            if i > 16 {
                // 2nd iteration, good to 118 bits
                let t = r;
                w = fnn * PIO2_2;
                r = t - w;
                w = fnn * PIO2_2T - ((t - r) - w);
                y[0] = r - w;
                let i = j - ((hi(y[0]) >> 20) & 0x7ff);
                if i > 49 {
                    // 3rd iteration, 151 bits
                    let t = r;
                    w = fnn * PIO2_3;
                    r = t - w;
                    w = fnn * PIO2_3T - ((t - r) - w);
                    y[0] = r - w;
                }
            }
        }
        y[1] = (r - y[0]) - w;
        if hx < 0 {
            y[0] = -y[0];
            y[1] = -y[1];
            return -n;
        }
        return n;
    }
    if ix >= 0x7ff00000 {
        // Infinity or NaN
        y[0] = x - x;
        y[1] = y[0];
        return 0;
    }
    // Large: z = |x| * 2^(23 - ilogb(x)), in 24-bit pieces.
    let e0 = (ix >> 20) - 1046;
    let mut z = from_words(ix - (e0 << 20), lo(x));
    let mut tx = [0.0f64; 3];
    for t in tx.iter_mut().take(2) {
        *t = (z as i32) as f64;
        z = (z - *t) * TWO24;
    }
    tx[2] = z;
    let mut nx = 3;
    while tx[nx - 1] == 0.0 {
        nx -= 1;
    }
    let n = k_rem_pio2(&tx, y, e0, nx);
    if hx < 0 {
        y[0] = -y[0];
        y[1] = -y[1];
        return -n;
    }
    n
}

pub fn sin(x: f64) -> f64 {
    let ix = hi(x) & 0x7fffffff;
    if ix <= 0x3fe921fb {
        return k_sin(x, 0.0, false);
    }
    if ix >= 0x7ff00000 {
        return x - x;
    }
    let mut y = [0.0; 2];
    match rem_pio2(x, &mut y) & 3 {
        0 => k_sin(y[0], y[1], true),
        1 => k_cos(y[0], y[1]),
        2 => -k_sin(y[0], y[1], true),
        _ => -k_cos(y[0], y[1]),
    }
}

pub fn cos(x: f64) -> f64 {
    let ix = hi(x) & 0x7fffffff;
    if ix <= 0x3fe921fb {
        return k_cos(x, 0.0);
    }
    if ix >= 0x7ff00000 {
        return x - x;
    }
    let mut y = [0.0; 2];
    match rem_pio2(x, &mut y) & 3 {
        0 => k_cos(y[0], y[1]),
        1 => -k_sin(y[0], y[1], true),
        2 => -k_cos(y[0], y[1]),
        _ => k_sin(y[0], y[1], true),
    }
}

pub fn tan(x: f64) -> f64 {
    let ix = hi(x) & 0x7fffffff;
    if ix <= 0x3fe921fb {
        return k_tan(x, 0.0, 1);
    }
    if ix >= 0x7ff00000 {
        return x - x;
    }
    let mut y = [0.0; 2];
    let n = rem_pio2(x, &mut y);
    k_tan(y[0], y[1], 1 - ((n & 1) << 1))
}

const PIO2_HI: f64 = 1.57079632679489655800e+00;
const PIO2_LO: f64 = 6.12323399573676603587e-17;
const PIO4_HI: f64 = 7.85398163397448278999e-01;
const PS0: f64 = 1.66666666666666657415e-01;
const PS1: f64 = -3.25565818622400915405e-01;
const PS2: f64 = 2.01212532134862925881e-01;
const PS3: f64 = -4.00555345006794114027e-02;
const PS4: f64 = 7.91534994289814532176e-04;
const PS5: f64 = 3.47933107596021167570e-05;
const QS1: f64 = -2.40339491173441421878e+00;
const QS2: f64 = 2.02094576023350569471e+00;
const QS3: f64 = -6.88283971605453293030e-01;
const QS4: f64 = 7.70381505559019352791e-02;

#[inline(always)]
fn asin_pq(t: f64) -> (f64, f64) {
    let p = t * (PS0 + t * (PS1 + t * (PS2 + t * (PS3 + t * (PS4 + t * PS5)))));
    let q = 1.0 + t * (QS1 + t * (QS2 + t * (QS3 + t * QS4)));
    (p, q)
}

pub fn asin(x: f64) -> f64 {
    let hx = hi(x);
    let ix = hx & 0x7fffffff;
    if ix >= 0x3ff00000 {
        // |x| >= 1
        if ((ix - 0x3ff00000) as u32 | lo(x)) == 0 {
            // asin(1) = +-pi/2 with inexact
            return x * PIO2_HI + x * PIO2_LO;
        }
        return (x - x) / (x - x);
    }
    if ix < 0x3fe00000 {
        // |x| < 0.5
        if ix < 0x3e400000 {
            // |x| < 2^-27
            return x;
        }
        let (p, q) = asin_pq(x * x);
        let w = p / q;
        return x + x * w;
    }
    // 1 > |x| >= 0.5
    let w = 1.0 - x.abs();
    let t = w * 0.5;
    let (p, q) = asin_pq(t);
    let s = t.sqrt();
    let t = if ix >= 0x3FEF3333 {
        // |x| > 0.975
        let w = p / q;
        PIO2_HI - (2.0 * (s + s * w) - PIO2_LO)
    } else {
        let w = with_lo(s, 0);
        let c = (t - w * w) / (s + w);
        let r = p / q;
        let p = 2.0 * s * r - (PIO2_LO - 2.0 * c);
        let q = PIO4_HI - 2.0 * w;
        PIO4_HI - (p - q)
    };
    if hx > 0 { t } else { -t }
}

pub fn acos(x: f64) -> f64 {
    const PI: f64 = 3.14159265358979311600e+00;
    let hx = hi(x);
    let ix = hx & 0x7fffffff;
    if ix >= 0x3ff00000 {
        // |x| >= 1
        if ((ix - 0x3ff00000) as u32 | lo(x)) == 0 {
            return if hx > 0 { 0.0 } else { PI + 2.0 * PIO2_LO };
        }
        return (x - x) / (x - x);
    }
    if ix < 0x3fe00000 {
        // |x| < 0.5
        if ix <= 0x3c600000 {
            // |x| < 2^-57
            return PIO2_HI + PIO2_LO;
        }
        let (p, q) = asin_pq(x * x);
        let r = p / q;
        PIO2_HI - (x - (PIO2_LO - x * r))
    } else if hx < 0 {
        // x < -0.5
        let z = (1.0 + x) * 0.5;
        let (p, q) = asin_pq(z);
        let s = z.sqrt();
        let r = p / q;
        let w = r * s - PIO2_LO;
        PI - 2.0 * (s + w)
    } else {
        // x > 0.5
        let z = (1.0 - x) * 0.5;
        let s = z.sqrt();
        let df = with_lo(s, 0);
        let c = (z - df * df) / (s + df);
        let (p, q) = asin_pq(z);
        let r = p / q;
        let w = r * s + c;
        2.0 * (df + w)
    }
}

const ATANHI: [f64; 4] =
    [4.63647609000806093515e-01, 7.85398163397448278999e-01, 9.82793723247329054082e-01, 1.57079632679489655800e+00];
const ATANLO: [f64; 4] =
    [2.26987774529616870924e-17, 3.06161699786838301793e-17, 1.39033110312309984516e-17, 6.12323399573676603587e-17];

pub fn atan(x: f64) -> f64 {
    const AT: [f64; 11] = [
        3.33333333333329318027e-01,
        -1.99999999998764832476e-01,
        1.42857142725034663711e-01,
        -1.11111104054623557880e-01,
        9.09088713343650656196e-02,
        -7.69187620504482999495e-02,
        6.66107313738753120669e-02,
        -5.83357013379057348645e-02,
        4.97687799461593236017e-02,
        -3.65315727442169155270e-02,
        1.62858201153657823623e-02,
    ];
    let mut x = x;
    let hx = hi(x);
    let ix = hx & 0x7fffffff;
    if ix >= 0x44100000 {
        // |x| >= 2^66
        if ix > 0x7ff00000 || (ix == 0x7ff00000 && lo(x) != 0) {
            return x + x;
        }
        return if hx > 0 { ATANHI[3] + ATANLO[3] } else { -ATANHI[3] - ATANLO[3] };
    }
    let id: i32;
    if ix < 0x3fdc0000 {
        // |x| < 0.4375
        if ix < 0x3e200000 {
            // |x| < 2^-29
            return x;
        }
        id = -1;
    } else {
        x = x.abs();
        if ix < 0x3ff30000 {
            // |x| < 1.1875
            if ix < 0x3fe60000 {
                // 7/16 <= |x| < 11/16
                id = 0;
                x = (2.0 * x - 1.0) / (2.0 + x);
            } else {
                // 11/16 <= |x| < 19/16
                id = 1;
                x = (x - 1.0) / (x + 1.0);
            }
        } else if ix < 0x40038000 {
            // |x| < 2.4375
            id = 2;
            x = (x - 1.5) / (1.0 + 1.5 * x);
        } else {
            // 2.4375 <= |x| < 2^66
            id = 3;
            x = -1.0 / x;
        }
    }
    let z = x * x;
    let w = z * z;
    let s1 = z * (AT[0] + w * (AT[2] + w * (AT[4] + w * (AT[6] + w * (AT[8] + w * AT[10])))));
    let s2 = w * (AT[1] + w * (AT[3] + w * (AT[5] + w * (AT[7] + w * AT[9]))));
    if id < 0 {
        return x - x * (s1 + s2);
    }
    let z = ATANHI[id as usize] - ((x * (s1 + s2) - ATANLO[id as usize]) - x);
    if hx < 0 { -z } else { z }
}

pub fn atan2(y: f64, x: f64) -> f64 {
    const PI_O_4: f64 = 7.8539816339744827900E-01;
    const PI_O_2: f64 = 1.5707963267948965580E+00;
    const PI: f64 = 3.1415926535897931160E+00;
    const PI_LO: f64 = 1.2246467991473531772E-16;
    let hx = hi(x);
    let ix = hx & 0x7fffffff;
    let lx = lo(x);
    let hy = hi(y);
    let iy = hy & 0x7fffffff;
    let ly = lo(y);
    if (ix as u32 | ((lx | lx.wrapping_neg()) >> 31)) > 0x7ff00000
        || (iy as u32 | ((ly | ly.wrapping_neg()) >> 31)) > 0x7ff00000
    {
        // x or y is NaN
        return x + y;
    }
    if (hx.wrapping_sub(0x3ff00000) as u32 | lx) == 0 {
        // x = 1
        return atan(y);
    }
    // 2 * sign(x) + sign(y)
    let m = ((hy >> 31) & 1) | ((hx >> 30) & 2);
    if (iy as u32 | ly) == 0 {
        // y = 0
        return match m {
            0 | 1 => y,
            2 => PI + TINY,
            _ => -PI - TINY,
        };
    }
    if (ix as u32 | lx) == 0 {
        // x = 0
        return if hy < 0 { -PI_O_2 - TINY } else { PI_O_2 + TINY };
    }
    if ix == 0x7ff00000 {
        // x is infinite
        if iy == 0x7ff00000 {
            return match m {
                0 => PI_O_4 + TINY,
                1 => -PI_O_4 - TINY,
                2 => 3.0 * PI_O_4 + TINY,
                _ => -3.0 * PI_O_4 - TINY,
            };
        }
        return match m {
            0 => 0.0,
            1 => -0.0,
            2 => PI + TINY,
            _ => -PI - TINY,
        };
    }
    if iy == 0x7ff00000 {
        // y is infinite
        return if hy < 0 { -PI_O_2 - TINY } else { PI_O_2 + TINY };
    }
    let k = (iy - ix) >> 20;
    let mut m = m;
    let z = if k > 60 {
        // |y/x| > 2^60: +-pi/2 whatever x's sign (fdlibm's `m &= 1`)
        m &= 1;
        PI_O_2 + 0.5 * PI_LO
    } else if hx < 0 && k < -60 {
        // |y|/x < -2^60
        0.0
    } else {
        atan((y / x).abs())
    };
    match m {
        0 => z,
        1 => with_hi(z, hx_neg(z)),
        2 => PI - (z - PI_LO),
        _ => (z - PI_LO) - PI,
    }
}

#[inline(always)]
fn hx_neg(z: f64) -> i32 {
    hi(z) ^ (0x80000000_u32 as i32)
}

// ---- exp, log, pow ----

const P1: f64 = 1.66666666666666019037e-01;
const P2: f64 = -2.77777777770155933842e-03;
const P3: f64 = 6.61375632143793436117e-05;
const P4: f64 = -1.65339022054652515390e-06;
const P5: f64 = 4.13813679705723846039e-08;

/// `exp`, as V8 has it: fdlibm's with FreeBSD's scaling of the result,
/// and `exp(1)` returning `E` exactly (the computation gets its last bit
/// wrong, which V8 special-cases).
pub fn exp(x: f64) -> f64 {
    const HALF: [f64; 2] = [0.5, -0.5];
    const TWOM1000: f64 = 9.33263618503218878990e-302;
    const TWO1023: f64 = 8.988465674311579539e307;
    const E: f64 = 2.718281828459045;
    const O_THRESHOLD: f64 = 7.09782712893383973096e+02;
    const U_THRESHOLD: f64 = -7.45133219101941108420e+02;
    const LN2HI: [f64; 2] = [6.93147180369123816490e-01, -6.93147180369123816490e-01];
    const LN2LO: [f64; 2] = [1.90821492927058770002e-10, -1.90821492927058770002e-10];
    const INVLN2: f64 = 1.44269504088896338700e+00;
    let mut x = x;
    let mut hx = hi(x);
    let xsb = ((hx >> 31) & 1) as usize;
    hx &= 0x7fffffff;
    if hx >= 0x40862E42 {
        // |x| >= 709.78...
        if hx >= 0x7ff00000 {
            if ((hx & 0xfffff) as u32 | lo(x)) != 0 {
                return x + x; // NaN
            }
            return if xsb == 0 { x } else { 0.0 }; // exp(+-inf) = inf, 0
        }
        if x > O_THRESHOLD {
            return HUGE * HUGE;
        }
        if x < U_THRESHOLD {
            return TWOM1000 * TWOM1000;
        }
    }
    let (k, hi_, lo_);
    if hx > 0x3fd62e42 {
        // |x| > 0.5 ln2
        if hx < 0x3FF0A2B2 {
            // and |x| < 1.5 ln2
            if x == 1.0 {
                return E;
            }
            hi_ = x - LN2HI[xsb];
            lo_ = LN2LO[xsb];
            k = 1 - xsb as i32 - xsb as i32;
        } else {
            k = (INVLN2 * x + HALF[xsb]) as i32;
            let t = k as f64;
            hi_ = x - t * LN2HI[0];
            lo_ = t * LN2LO[0];
        }
        x = hi_ - lo_;
    } else if hx < 0x3e300000 {
        // |x| < 2^-28
        return 1.0 + x;
    } else {
        k = 0;
        hi_ = 0.0;
        lo_ = 0.0;
    }
    let t = x * x;
    let twopk =
        if k >= -1021 { from_words(0x3ff00000 + (k << 20), 0) } else { from_words(0x3ff00000 + ((k + 1000) << 20), 0) };
    let c = x - t * (P1 + t * (P2 + t * (P3 + t * (P4 + t * P5))));
    if k == 0 {
        return 1.0 - ((x * c) / (c - 2.0) - x);
    }
    let y = 1.0 - ((lo_ - (x * c) / (2.0 - c)) - hi_);
    if k >= -1021 {
        if k == 1024 {
            return y * 2.0 * TWO1023;
        }
        y * twopk
    } else {
        y * twopk * TWOM1000
    }
}

pub fn log(x: f64) -> f64 {
    const LN2_HI: f64 = 6.93147180369123816490e-01;
    const LN2_LO: f64 = 1.90821492927058770002e-10;
    const LG1: f64 = 6.666666666666735130e-01;
    const LG2: f64 = 3.999999999940941908e-01;
    const LG3: f64 = 2.857142874366239149e-01;
    const LG4: f64 = 2.222219843214978396e-01;
    const LG5: f64 = 1.818357216161805012e-01;
    const LG6: f64 = 1.531383769920937332e-01;
    const LG7: f64 = 1.479819860511658591e-01;
    let mut x = x;
    let mut hx = hi(x);
    let lx = lo(x);
    let mut k = 0;
    if hx < 0x00100000 {
        // x < 2^-1022
        if ((hx & 0x7fffffff) as u32 | lx) == 0 {
            return f64::NEG_INFINITY; // log(+-0) = -inf
        }
        if hx < 0 {
            return (x - x) / 0.0; // log(-#) = NaN
        }
        k -= 54;
        x *= TWO54;
        hx = hi(x);
    }
    if hx >= 0x7ff00000 {
        return x + x;
    }
    k += (hx >> 20) - 1023;
    hx &= 0x000fffff;
    let i = (hx + 0x95f64) & 0x100000;
    x = with_hi(x, hx | (i ^ 0x3ff00000)); // normalize x or x/2
    k += i >> 20;
    let f = x - 1.0;
    if (0x000fffff & (2 + hx)) < 3 {
        // |f| < 2^-20
        if f == 0.0 {
            if k == 0 {
                return 0.0;
            }
            let dk = k as f64;
            return dk * LN2_HI + dk * LN2_LO;
        }
        let r = f * f * (0.5 - 0.33333333333333333 * f);
        if k == 0 {
            return f - r;
        }
        let dk = k as f64;
        return dk * LN2_HI - ((r - dk * LN2_LO) - f);
    }
    let s = f / (2.0 + f);
    let dk = k as f64;
    let z = s * s;
    let i = hx - 0x6147a;
    let w = z * z;
    let j = 0x6b851 - hx;
    let t1 = w * (LG2 + w * (LG4 + w * LG6));
    let t2 = z * (LG1 + w * (LG3 + w * (LG5 + w * LG7)));
    let i = i | j;
    let r = t2 + t1;
    if i > 0 {
        let hfsq = 0.5 * f * f;
        if k == 0 { f - (hfsq - s * (hfsq + r)) } else { dk * LN2_HI - ((hfsq - (s * (hfsq + r) + dk * LN2_LO)) - f) }
    } else if k == 0 {
        f - s * (f - r)
    } else {
        dk * LN2_HI - ((s * (f - r) - dk * LN2_LO) - f)
    }
}

// ---- The rest of ES2015's: logarithms, hyperbolics, cbrt ----
//
// As V8 has them (`base/ieee754.cc`): fdlibm's `s_expm1.c`, `s_log1p.c`,
// `e_log10.c`, `e_acosh.c`, `s_asinh.c`, `e_atanh.c` and `s_tanh.c`, and
// FreeBSD's `e_log2.c` (with `k_log.h`'s `k_log1p`) and `s_cbrt.c`, whose
// `cosh` and `sinh` V8 rewrote around `expm1` and `exp`.

const LN2_HI: f64 = 6.93147180369123816490e-01;
const LN2_LO: f64 = 1.90821492927058770002e-10;
const LG1: f64 = 6.666666666666735130e-01;
const LG2: f64 = 3.999999999940941908e-01;
const LG3: f64 = 2.857142874366239149e-01;
const LG4: f64 = 2.222219843214978396e-01;
const LG5: f64 = 1.818357216161805012e-01;
const LG6: f64 = 1.531383769920937332e-01;
const LG7: f64 = 1.479819860511658591e-01;

/// `e^x - 1`, accurate near 0.
pub fn expm1(x: f64) -> f64 {
    const O_THRESHOLD: f64 = 7.09782712893383973096e+02;
    const INVLN2: f64 = 1.44269504088896338700e+00;
    const Q1: f64 = -3.33333333333331316428e-02;
    const Q2: f64 = 1.58730158725481460165e-03;
    const Q3: f64 = -7.93650757867487942473e-05;
    const Q4: f64 = 4.00821782732936239552e-06;
    const Q5: f64 = -2.01099218183624371326e-07;
    let mut x = x;
    let mut hx = hi(x) as u32;
    let xsb = hx & 0x80000000; // sign bit of x
    hx &= 0x7fffffff; // high word of |x|
    // Huge and non-finite arguments.
    if hx >= 0x4043687A {
        // |x| >= 56 ln2
        if hx >= 0x40862E42 {
            // |x| >= 709.78...
            if hx >= 0x7ff00000 {
                if ((hx & 0xfffff) | lo(x)) != 0 {
                    return x + x; // NaN
                }
                return if xsb == 0 { x } else { -1.0 }; // exp(+-inf) - 1 = {inf, -1}
            }
            if x > O_THRESHOLD {
                return HUGE * HUGE; // overflow
            }
        }
        if xsb != 0 && x + TINY < 0.0 {
            // x < -56 ln2: -1, inexact
            return TINY - 1.0;
        }
    }
    // Argument reduction.
    let (k, c);
    if hx > 0x3fd62e42 {
        // |x| > 0.5 ln2
        let (hi_, lo_);
        if hx < 0x3FF0A2B2 {
            // and |x| < 1.5 ln2
            if xsb == 0 {
                hi_ = x - LN2_HI;
                lo_ = LN2_LO;
                k = 1;
            } else {
                hi_ = x + LN2_HI;
                lo_ = -LN2_LO;
                k = -1;
            }
        } else {
            k = (INVLN2 * x + if xsb == 0 { 0.5 } else { -0.5 }) as i32;
            let t = k as f64;
            hi_ = x - t * LN2_HI; // t * LN2_HI is exact here
            lo_ = t * LN2_LO;
        }
        x = hi_ - lo_;
        c = (hi_ - x) - lo_;
    } else if hx < 0x3c900000 {
        // |x| < 2^-54: x
        return x;
    } else {
        k = 0;
        c = 0.0;
    }
    // x is now in the primary range.
    let hfx = 0.5 * x;
    let hxs = x * hfx;
    let r1 = 1.0 + hxs * (Q1 + hxs * (Q2 + hxs * (Q3 + hxs * (Q4 + hxs * Q5))));
    let t = 3.0 - r1 * hfx;
    let mut e = hxs * ((r1 - t) / (6.0 - x * t));
    if k == 0 {
        return x - (x * e - hxs); // c is 0
    }
    let twopk = from_words(0x3ff00000 + (k << 20), 0); // 2^k
    e = x * (e - c) - c;
    e -= hxs;
    if k == -1 {
        return 0.5 * (x - e) - 0.5;
    }
    if k == 1 {
        return if x < -0.25 { -2.0 * (e - (x + 0.5)) } else { 1.0 + 2.0 * (x - e) };
    }
    if k <= -2 || k > 56 {
        // exp(x) - 1 is enough
        let mut y = 1.0 - (e - x);
        if k == 1024 {
            y = y * 2.0 * 8.98846567431158e+307;
        } else {
            y *= twopk;
        }
        return y - 1.0;
    }
    if k < 20 {
        let t = from_words(0x3ff00000 - (0x200000 >> k), 0); // 1 - 2^-k
        (t - (e - x)) * twopk
    } else {
        let t = from_words((0x3ff - k) << 20, 0); // 2^-k
        let y = x - (e + t) + 1.0;
        y * twopk
    }
}

/// `ln(1 + x)`, accurate near 0.
pub fn log1p(x: f64) -> f64 {
    const LP1: f64 = LG1;
    const LP2: f64 = LG2;
    const LP3: f64 = LG3;
    const LP4: f64 = LG4;
    const LP5: f64 = LG5;
    const LP6: f64 = LG6;
    const LP7: f64 = LG7;
    let hx = hi(x);
    let ax = hx & 0x7fffffff;
    let mut k = 1;
    let mut f = 0.0;
    let mut hu = 0;
    let mut c = 0.0;
    if hx < 0x3FDA827A {
        // 1 + x < sqrt(2)+
        if ax >= 0x3ff00000 {
            // x <= -1.0
            return if x == -1.0 { f64::NEG_INFINITY } else { (x - x) / (x - x) }; // log1p(-1) = -inf, NaN below
        }
        if ax < 0x3e200000 {
            // |x| < 2^-29
            return if ax < 0x3c900000 { x } else { x - x * x * 0.5 };
        }
        if hx > 0 || hx <= 0xbfd2bec4_u32 as i32 {
            // sqrt(2)/2- <= 1 + x < sqrt(2)+
            k = 0;
            f = x;
            hu = 1;
        }
    }
    if hx >= 0x7ff00000 {
        return x + x;
    }
    if k != 0 {
        let mut u;
        if hx < 0x43400000 {
            u = 1.0 + x;
            hu = hi(u);
            k = (hu >> 20) - 1023;
            c = if k > 0 { 1.0 - (u - x) } else { x - (u - 1.0) }; // correction term
            c /= u;
        } else {
            u = x;
            hu = hi(u);
            k = (hu >> 20) - 1023;
            c = 0.0;
        }
        hu &= 0x000fffff;
        // (The thresholds above are looser than this one, so that k = 0
        // never comes from here, where the correction term is used.)
        if hu < 0x6a09e {
            // u ~< sqrt(2)
            u = with_hi(u, hu | 0x3ff00000); // normalize u
        } else {
            k += 1;
            u = with_hi(u, hu | 0x3fe00000); // normalize u/2
            hu = (0x00100000 - hu) >> 2;
        }
        f = u - 1.0;
    }
    let hfsq = 0.5 * f * f;
    let dk = k as f64;
    if hu == 0 {
        // |f| < 2^-20
        if f == 0.0 {
            if k == 0 {
                return 0.0;
            }
            c += dk * LN2_LO;
            return dk * LN2_HI + c;
        }
        let r = hfsq * (1.0 - 0.66666666666666666 * f);
        return if k == 0 { f - r } else { dk * LN2_HI - ((r - (dk * LN2_LO + c)) - f) };
    }
    let s = f / (2.0 + f);
    let z = s * s;
    let r = z * (LP1 + z * (LP2 + z * (LP3 + z * (LP4 + z * (LP5 + z * (LP6 + z * LP7))))));
    if k == 0 { f - (hfsq - s * (hfsq + r)) } else { dk * LN2_HI - ((hfsq - (s * (hfsq + r) + (dk * LN2_LO + c))) - f) }
}

/// `log(1 + f) - f + f*f/2` for `1 + f` in [sqrt(2)/2, sqrt(2)]
/// (`k_log.h`'s `k_log1p`).
fn k_log1p(f: f64) -> f64 {
    let s = f / (2.0 + f);
    let z = s * s;
    let w = z * z;
    let t1 = w * (LG2 + w * (LG4 + w * LG6));
    let t2 = z * (LG1 + w * (LG3 + w * (LG5 + w * LG7)));
    let r = t2 + t1;
    let hfsq = 0.5 * f * f;
    s * (hfsq + r)
}

/// `log2(x)`, FreeBSD's.
pub fn log2(x: f64) -> f64 {
    const IVLN2HI: f64 = 1.44269504072144627571e+00;
    const IVLN2LO: f64 = 1.67517131648865118353e-10;
    let mut x = x;
    let mut hx = hi(x);
    let lx = lo(x);
    let mut k = 0;
    if hx < 0x00100000 {
        // x < 2^-1022
        if ((hx & 0x7fffffff) as u32 | lx) == 0 {
            return f64::NEG_INFINITY; // log(+-0) = -inf
        }
        if hx < 0 {
            return (x - x) / 0.0; // log(-#) = NaN
        }
        k -= 54;
        x *= TWO54; // subnormal: scaled up
        hx = hi(x);
    }
    if hx >= 0x7ff00000 {
        return x + x;
    }
    if hx == 0x3ff00000 && lx == 0 {
        return 0.0; // log(1) = +0
    }
    k += (hx >> 20) - 1023;
    hx &= 0x000fffff;
    let i = (hx + 0x95f64) & 0x100000;
    x = with_hi(x, hx | (i ^ 0x3ff00000)); // normalize x or x/2
    k += i >> 20;
    let y = k as f64;
    let f = x - 1.0;
    let hfsq = 0.5 * f * f;
    let r = k_log1p(f);
    // (`f - hfsq` in extra precision, as `hi + lo`, and `y` added in extra
    // precision: see FreeBSD's comments.)
    let hi_ = with_lo(f - hfsq, 0);
    let lo_ = (f - hi_) - hfsq + r;
    let mut val_hi = hi_ * IVLN2HI;
    let mut val_lo = (lo_ + hi_) * IVLN2LO + lo_ * IVLN2HI;
    let w = y + val_hi;
    val_lo += (y - w) + val_hi;
    val_hi = w;
    val_lo + val_hi
}

/// `log10(x)`, fdlibm's (through [`log`]).
pub fn log10(x: f64) -> f64 {
    const IVLN10: f64 = 4.34294481903251816668e-01;
    const LOG10_2HI: f64 = 3.01029995663611771306e-01;
    const LOG10_2LO: f64 = 3.69423907715893078616e-13;
    let mut x = x;
    let mut hx = hi(x);
    let lx = lo(x);
    let mut k = 0;
    if hx < 0x00100000 {
        // x < 2^-1022
        if ((hx & 0x7fffffff) as u32 | lx) == 0 {
            return f64::NEG_INFINITY; // log(+-0) = -inf
        }
        if hx < 0 {
            return (x - x) / 0.0; // log(-#) = NaN
        }
        k -= 54;
        x *= TWO54; // subnormal: scaled up
        hx = hi(x);
    }
    if hx >= 0x7ff00000 {
        return x + x;
    }
    if hx == 0x3ff00000 && lo(x) == 0 {
        return 0.0; // log(1) = +0
    }
    k += (hx >> 20) - 1023;
    let i = ((k as u32 & 0x80000000) >> 31) as i32;
    hx = (hx & 0x000fffff) | ((0x3ff - i) << 20);
    let y = (k + i) as f64;
    x = with_hi(x, hx);
    let z = y * LOG10_2LO + IVLN10 * log(x);
    z + y * LOG10_2HI
}

/// The inverse hyperbolic cosine.
pub fn acosh(x: f64) -> f64 {
    const LN2: f64 = 6.93147180559945286227e-01;
    let hx = hi(x);
    if hx < 0x3ff00000 {
        // x < 1
        (x - x) / (x - x)
    } else if hx >= 0x41b00000 {
        // x > 2^28
        if hx >= 0x7ff00000 {
            x + x // inf or NaN
        } else {
            log(x) + LN2 // acosh(huge) = log(2x)
        }
    } else if ((hx - 0x3ff00000) as u32 | lo(x)) == 0 {
        0.0 // acosh(1) = 0
    } else if hx > 0x40000000 {
        // 2^28 > x > 2
        let t = x * x;
        log(2.0 * x - 1.0 / (x + (t - 1.0).sqrt()))
    } else {
        // 1 < x < 2
        let t = x - 1.0;
        log1p(t + (2.0 * t + t * t).sqrt())
    }
}

/// The inverse hyperbolic sine.
pub fn asinh(x: f64) -> f64 {
    const LN2: f64 = 6.93147180559945286227e-01;
    let hx = hi(x);
    let ix = hx & 0x7fffffff;
    if ix >= 0x7ff00000 {
        return x + x; // inf or NaN
    }
    if ix < 0x3e300000 {
        // |x| < 2^-28
        return x;
    }
    let w = if ix > 0x41b00000 {
        // |x| > 2^28
        log(x.abs()) + LN2
    } else if ix > 0x40000000 {
        // 2^28 > |x| > 2.0
        let t = x.abs();
        log(2.0 * t + 1.0 / ((x * x + 1.0).sqrt() + t))
    } else {
        // 2.0 > |x| > 2^-28
        let t = x * x;
        log1p(x.abs() + t / (1.0 + (1.0 + t).sqrt()))
    };
    if hx > 0 { w } else { -w }
}

/// The inverse hyperbolic tangent: computed on |x|, so odd.
pub fn atanh(x: f64) -> f64 {
    let hx = hi(x);
    let lx = lo(x);
    let ix = hx & 0x7fffffff;
    if (ix as u32 | ((lx | lx.wrapping_neg()) >> 31)) > 0x3ff00000 {
        // |x| > 1
        return (x - x) / (x - x);
    }
    if ix == 0x3ff00000 {
        return x / 0.0;
    }
    if ix < 0x3e300000 {
        // |x| < 2^-28
        return x;
    }
    let x = with_hi(x, ix); // |x|
    let t = if ix < 0x3fe00000 {
        // |x| < 0.5
        let t = x + x;
        0.5 * log1p(t + t * x / (1.0 - x))
    } else {
        0.5 * log1p((x + x) / (1.0 - x))
    };
    if hx >= 0 { t } else { -t }
}

/// The hyperbolic cosine, V8's.
pub fn cosh(x: f64) -> f64 {
    const KCOSH_OVERFLOW: f64 = 710.4758600739439;
    let ix = hi(x) & 0x7fffffff;
    // |x| in [0, 0.5 ln2]: 1 + expm1(|x|)^2 / (2 exp(|x|))
    if ix < 0x3fd62e43 {
        let t = expm1(x.abs());
        let w = 1.0 + t;
        // For |x| < 2^-55, cosh(x) = 1
        if ix < 0x3c800000 {
            return w;
        }
        return 1.0 + (t * t) / (w + w);
    }
    // |x| in [0.5 ln2, 22]: (exp(|x|) + 1 / exp(|x|)) / 2
    if ix < 0x40360000 {
        let t = exp(x.abs());
        return 0.5 * t + 0.5 / t;
    }
    // |x| in [22, log(maxdouble)]: exp(|x|) / 2
    if ix < 0x40862e42 {
        return 0.5 * exp(x.abs());
    }
    // |x| in [log(maxdouble), overflow threshold]
    if x.abs() <= KCOSH_OVERFLOW {
        let w = exp(0.5 * x.abs());
        let t = 0.5 * w;
        return t * w;
    }
    // inf or NaN
    if ix >= 0x7ff00000 {
        return x * x;
    }
    // |x| > the overflow threshold
    HUGE * HUGE
}

/// The hyperbolic sine, V8's.
pub fn sinh(x: f64) -> f64 {
    const KSINH_OVERFLOW: f64 = 710.4758600739439;
    const TWO_M28: f64 = 3.725290298461914e-9; // 2^-28, empty lower half
    const LOG_MAXD: f64 = 709.7822265625; // 0x40862E42 00000000, empty lower half
    const SHUGE: f64 = 1.0e307;
    let h = if x < 0.0 { -0.5 } else { 0.5 };
    // |x| in [0, 22]: sign(x) * 0.5 * (E + E / (E + 1))
    let ax = x.abs();
    if ax < 22.0 {
        // For |x| < 2^-28, sinh(x) = x
        if ax < TWO_M28 {
            return x;
        }
        let t = expm1(ax);
        if ax < 1.0 {
            return h * (2.0 * t - t * t / (t + 1.0));
        }
        return h * (t + t / (t + 1.0));
    }
    // |x| in [22, log(maxdouble)]: exp(|x|) / 2
    if ax < LOG_MAXD {
        return h * exp(ax);
    }
    // |x| in [log(maxdouble), overflow threshold]
    if ax <= KSINH_OVERFLOW {
        let w = exp(0.5 * ax);
        let t = h * w;
        return t * w;
    }
    // |x| > the overflow threshold, or NaN
    x * SHUGE
}

/// The hyperbolic tangent.
pub fn tanh(x: f64) -> f64 {
    let jx = hi(x);
    let ix = jx & 0x7fffffff;
    // inf or NaN
    if ix >= 0x7ff00000 {
        return if jx >= 0 { 1.0 / x + 1.0 } else { 1.0 / x - 1.0 }; // tanh(+-inf) = +-1, tanh(NaN) = NaN
    }
    let z = if ix < 0x40360000 {
        // |x| < 22
        if ix < 0x3e300000 {
            // |x| < 2^-28
            return x;
        }
        if ix >= 0x3ff00000 {
            // |x| >= 1
            let t = expm1(2.0 * x.abs());
            1.0 - 2.0 / (t + 2.0)
        } else {
            let t = expm1(-2.0 * x.abs());
            -t / (t + 2.0)
        }
    } else {
        // |x| >= 22: +-1
        1.0 - TINY
    };
    if jx >= 0 { z } else { -z }
}

/// The cube root, FreeBSD's (an estimate to 23 bits, rounded, then one
/// Newton step): exact for exact cubes.
pub fn cbrt(x: f64) -> f64 {
    const B1: u32 = 715094163; // (1023 - 1023/3 - 0.03306235651) * 2^20
    const B2: u32 = 696219795; // (1023 - 1023/3 - 54/3 - 0.03306235651) * 2^20
    // |1/cbrt(x) - p(x)| < 2^-23.5 (~[-7.93e-8, 7.929e-8]).
    const P0: f64 = 1.87595182427177009643;
    const P1: f64 = -1.88497979543377169875;
    const P2: f64 = 1.621429720105354466140;
    const P3: f64 = -0.758397934778766047437;
    const P4: f64 = 0.145996192886612446982;
    let mut hx = hi(x) as u32;
    let low = lo(x);
    let sign = hx & 0x80000000;
    hx ^= sign;
    if hx >= 0x7ff00000 {
        return x + x; // cbrt(NaN, inf) is itself
    }
    // A rough cbrt, to 5 bits.
    let mut t;
    if hx < 0x00100000 {
        // zero or subnormal
        if (hx | low) == 0 {
            return x; // cbrt(+-0) is itself
        }
        t = from_words(0x43500000, 0) * x; // 2^54 x
        let high = hi(t) as u32;
        t = from_words((sign | ((high & 0x7fffffff) / 3 + B2)) as i32, 0);
    } else {
        t = from_words((sign | (hx / 3 + B1)) as i32, 0);
    }
    // To 23 bits: cbrt(x) = t * cbrt(x / t^3) ~= t * P(t^3 / x).
    let r = (t * t) * (t / x);
    t *= (P0 + r * (P1 + r * P2)) + ((r * r) * r) * (P3 + r * P4);
    // Rounded away from zero to 23 bits.
    t = f64::from_bits((t.to_bits().wrapping_add(0x80000000)) & 0xffffffffc0000000);
    // One Newton step, to 53 bits with an error below 0.667 ulps.
    let s = t * t; // exact
    let r = x / s; // error <= 0.5 ulps; |r| < |t|
    let w = t + t; // exact
    let r = (r - t) / (w + r); // r - t exact; w + r ~= 3t
    t + t * r // error <= 0.5 + 0.5/3 + epsilon
}

/// The top 12 bits of a double: its sign and exponent.
#[inline(always)]
fn top12(x: f64) -> u32 {
    (x.to_bits() >> 52) as u32
}

const ONE_BITS: u64 = 0x3ff0_0000_0000_0000;
const INF_BITS: u64 = 0x7ff0_0000_0000_0000;
const SIGN_BIT: u64 = 0x8000_0000_0000_0000;
/// `pow_exp`'s `sign_bias` for a negative result.
const SIGN_BIAS: u32 = 0x800 << 7;

/// `log(x)` for `pow`, as `(y, tail)`: `y` the rounded result and `tail`
/// about 15 more bits of it. `ix` is `x`'s bits (`x` positive), a
/// subnormal's normalized with a negative exponent that runs into the sign
/// bit.
#[inline(always)]
fn pow_log(ix: u64) -> (f64, f64) {
    use crate::math_pow_data::{LN2_HI, LN2_LO, LOG_POLY as A, LOG_TAB};
    const OFF: u64 = 0x3fe6_9555_0000_0000;
    // x = 2^k z, z in [OFF, 2 OFF) and exact; the range is 128 intervals,
    // and c is near the centre of z's.
    let tmp = ix.wrapping_sub(OFF);
    let i = ((tmp >> (52 - 7)) % 128) as usize;
    let k = (tmp as i64) >> 52;
    let iz = ix.wrapping_sub(tmp & (0xfff << 52));
    let z = f64::from_bits(iz);
    let kd = k as f64;
    // log(x) = k ln2 + log(c) + log1p(z/c - 1)
    let [invc, logc, logctail] = LOG_TAB[i];
    // 1/c is j/128 or j/256, j an integer in [128, 256), and |z/c - 1| <
    // 1/128, so r = z/c - 1 is representable. z is split so that rhi, rlo
    // and rhi*rhi are exact, and |rlo| <= |r|.
    let zhi = f64::from_bits(iz.wrapping_add(1 << 31) & (!0 << 32));
    let zlo = z - zhi;
    let rhi = zhi * invc - 1.0;
    let rlo = zlo * invc;
    let r = rhi + rlo;
    // k ln2 + log(c) + r
    let t1 = kd * LN2_HI + logc;
    let t2 = t1 + r;
    let lo1 = kd * LN2_LO + logctail;
    let lo2 = t1 - t2 + r;
    let ar = A[0] * r; // A[0] is -0.5
    let ar2 = r * ar;
    let ar3 = r * ar2;
    // k ln2 + log(c) + r + A[0] r r
    let arhi = A[0] * rhi;
    let arhi2 = rhi * arhi;
    let hi = t2 + arhi2;
    let lo3 = rlo * (ar + arhi);
    let lo4 = t2 - hi + arhi2;
    // p = log1p(r) - r - A[0] r r
    let p = ar3 * (A[1] + r * A[2] + ar2 * (A[3] + r * A[4] + ar2 * (A[5] + r * A[6])));
    let lo = lo1 + lo2 + lo3 + lo4 + p;
    let y = hi + lo;
    (y, hi - y + lo)
}

/// `pow_exp`'s result where it may overflow or underflow: `scale * (1 +
/// tmp)` without an intermediate rounding. `sbits` is `scale`'s bits, its
/// exponent possibly overflown into the sign bit; `ki`'s low 32 bits are
/// the `k` of the argument reduction (positive: the result may overflow;
/// negative: underflow).
#[cold]
fn pow_exp_special(tmp: f64, sbits: u64, ki: u64) -> f64 {
    if ki & 0x8000_0000 == 0 {
        // k > 0: the exponent of scale may have overflowed, by <= 460.
        let scale = f64::from_bits(sbits.wrapping_sub(1009 << 52));
        return f64::from_bits((1009 + 1023) << 52) * (scale + scale * tmp);
    }
    // k < 0: the subnormal range needs care. (`sbits` is a signed scale.)
    let sbits = sbits.wrapping_add(1022 << 52);
    let scale = f64::from_bits(sbits);
    let mut y = scale + scale * tmp;
    if y.abs() < 1.0 {
        // y rounded to the right precision before it is scaled into the
        // subnormal range, against a double rounding.
        let one = if y < 0.0 { -1.0 } else { 1.0 };
        let lo = scale - y + scale * tmp;
        let hi = one + y;
        let lo = one - hi + y + lo;
        y = (hi + lo) - one;
        // The sign of 0.
        if y == 0.0 {
            y = f64::from_bits(sbits & SIGN_BIT);
        }
    }
    f64::MIN_POSITIVE * y
}

/// `±exp(x + xtail)` for `pow`, where `|xtail| < 2^-8/128` and `|xtail| <=
/// |x|`; `sign_bias` is `SIGN_BIAS` for a negative result, or 0.
#[inline(always)]
fn pow_exp(x: f64, xtail: f64, sign_bias: u32) -> f64 {
    use crate::math_pow_data::{EXP_POLY as C, EXP_TAB, INV_LN2_N, NEG_LN2_HI_N, NEG_LN2_LO_N};
    const SHIFT: f64 = 6755399441055744.0; // 1.5 * 2^52
    const TOP_2M54: u32 = 0x3ff - 54;
    const TOP_512: u32 = 0x3ff + 9;
    const TOP_1024: u32 = 0x3ff + 10;
    let mut abstop = top12(x) & 0x7ff;
    if abstop.wrapping_sub(TOP_2M54) >= TOP_512 - TOP_2M54 {
        if abstop.wrapping_sub(TOP_2M54) >= 0x8000_0000 {
            // |x| is tiny (0 is common): the result rounds to ±1.
            return if sign_bias != 0 { -1.0 } else { 1.0 };
        }
        if abstop >= TOP_1024 {
            // Under- or overflow. (Infinities and NaNs are handled before.)
            let r = if x.is_sign_negative() { 0.0 } else { f64::INFINITY };
            return if sign_bias != 0 { -r } else { r };
        }
        // A large x is special-cased below.
        abstop = 0;
    }
    // exp(x) = 2^(k/128) exp(r), where x = k ln2/128 + r, k an integer and
    // r in [-ln2/256, ln2/256].
    let z = INV_LN2_N * x;
    let kd = z + SHIFT;
    let ki = kd.to_bits();
    let kd = kd - SHIFT;
    let r = x + kd * NEG_LN2_HI_N + kd * NEG_LN2_LO_N;
    let r = r + xtail;
    // 2^(k/128) ~= scale * (1 + tail)
    let idx = 2 * (ki % 128) as usize;
    let top = ki.wrapping_add(sign_bias as u64) << (52 - 7);
    let tail = f64::from_bits(EXP_TAB[idx]);
    // (A valid scale only when -1023*128 < k < 1024*128.)
    let sbits = EXP_TAB[idx + 1].wrapping_add(top);
    // exp(x) = 2^(k/128) exp(r) ~= scale + scale * (tail + exp(r) - 1)
    let r2 = r * r;
    let tmp = tail + r + r2 * (C[0] + r * C[1]) + r2 * r2 * (C[2] + r * C[3]);
    if abstop == 0 {
        return pow_exp_special(tmp, sbits, ki);
    }
    let scale = f64::from_bits(sbits);
    scale + scale * tmp
}

/// Whether the non-zero finite double of bits `iy` is an integer: 0 (no),
/// 1 (odd) or 2 (even).
fn pow_checkint(iy: u64) -> i32 {
    let e = (iy >> 52 & 0x7ff) as i32;
    if e < 0x3ff {
        return 0;
    }
    if e > 0x3ff + 52 {
        return 2;
    }
    if iy & ((1 << (0x3ff + 52 - e)) - 1) != 0 {
        return 0;
    }
    if iy & (1 << (0x3ff + 52 - e)) != 0 {
        return 1;
    }
    2
}

/// Whether `i` is the bits of a zero, an infinity or a NaN.
#[inline(always)]
fn zeroinfnan(i: u64) -> bool {
    (i << 1).wrapping_sub(1) >= (INF_BITS << 1) - 1
}

/// `x ** y` (Number::exponentiate), as Arm Optimized Routines' `pow`
/// computes it (`math/pow.c`, v23.01; glibc's since 2.28, musl's and
/// bionic's), in its form without fused multiply-add: `exp(y * log(x))`
/// with `log(x)` to about 68 bits, for an error under 0.52 ULP. So nearly
/// every result is the correctly rounded one, as in the other engines,
/// which call the platform's `pow`; fdlibm's `e_pow.c` (0.70 ULP) gets the
/// last bit of one in ten wrong (`2 ** -0.5` isn't `Math.SQRT1_2`), and an
/// audio synthesizer's output shows it. `x ** ±1`, `x ** 2` and `x ** 0.5`
/// are `x`, `1 / x`, `x * x` and `sqrt(x)`, exactly. Where C and
/// ECMAScript differ, this is ECMAScript's: a NaN `y` gives NaN even for
/// `x` 1, and `(±1) ** ±∞` is NaN.
pub fn pow(x: f64, y: f64) -> f64 {
    let mut sign_bias = 0;
    let mut ix = x.to_bits();
    let iy = y.to_bits();
    let mut topx = top12(x);
    let topy = top12(y);
    // The powers that are one exact operation, which the general path only
    // gets within its error.
    match iy {
        ONE_BITS => return x,
        0xbff0_0000_0000_0000 => return 1.0 / x,
        0x4000_0000_0000_0000 => return x * x,
        // (Not of -0 or -inf, whose square roots aren't their powers.)
        0x3fe0_0000_0000_0000 if ix <= INF_BITS => return x.sqrt(),
        _ => {}
    }
    if topx.wrapping_sub(0x001) >= 0x7ff - 0x001 || (topy & 0x7ff).wrapping_sub(0x3be) >= 0x43e - 0x3be {
        // The special cases: x < 2^-1022, negative, an infinity or NaN; or
        // |y| < 2^-65, |y| >= 2^63, or NaN. (If |y| > 1075 ln2 2^53 the
        // result is an infinity or 0; if |y| < 2^-54 / 1075, ±1.)
        if zeroinfnan(iy) {
            if iy << 1 == 0 {
                return 1.0; // x**±0 is 1, even for a NaN x
            }
            if x.is_nan() || y.is_nan() || ix << 1 == ONE_BITS << 1 {
                return f64::NAN; // (±1)**±inf is NaN too
            }
            // y is ±inf: (|x|<1)**inf and (|x|>1)**-inf are 0.
            return if (ix << 1 < ONE_BITS << 1) == (iy >> 63 == 0) { 0.0 } else { y * y };
        }
        if zeroinfnan(ix) {
            let mut x2 = x * x;
            if ix >> 63 != 0 && pow_checkint(iy) == 1 {
                x2 = -x2;
            }
            return if iy >> 63 != 0 { 1.0 / x2 } else { x2 };
        }
        // x and y are non-zero and finite.
        if ix >> 63 != 0 {
            // x < 0
            match pow_checkint(iy) {
                0 => return f64::NAN,
                1 => sign_bias = SIGN_BIAS,
                _ => {}
            }
            ix &= !SIGN_BIT;
            topx &= 0x7ff;
        }
        if (topy & 0x7ff).wrapping_sub(0x3be) >= 0x43e - 0x3be {
            // (sign_bias is 0: y isn't odd.)
            if ix == ONE_BITS || (topy & 0x7ff) < 0x3be {
                return 1.0; // |y| < 2^-65: x**y ~= 1 + y log(x)
            }
            return if (ix > ONE_BITS) == (topy < 0x800) { f64::INFINITY } else { 0.0 };
        }
        if topx == 0 {
            // A subnormal x, normalized: its exponent becomes negative.
            ix = (x * 4503599627370496.0).to_bits();
            ix &= !SIGN_BIT;
            ix = ix.wrapping_sub(52 << 52);
        }
    }
    let (hi, lo) = pow_log(ix);
    let yhi = f64::from_bits(iy & (!0 << 27));
    let ylo = y - yhi;
    let lhi = f64::from_bits(hi.to_bits() & (!0 << 27));
    let llo = hi - lhi + lo;
    let ehi = yhi * lhi;
    let elo = ylo * lhi + y * llo; // |elo| < |ehi| * 2^-25
    pow_exp(ehi, elo, sign_bias)
}

/// The integer that `digits` (most significant first, each below `radix`)
/// write in base `radix`, rounded once to the nearest double (ties to
/// even), as a literal's and StringToNumber's value is (§12.9.3, §7.1.4.1.1)
/// and `parseInt`'s must be for radix 2, 4, 8, 16 and 32 (§19.2.5 step 16).
/// Other radixes, which `parseInt` may approximate, are folded digit by
/// digit, exact below 2^53. (Decimal digits past that are the decimal
/// parser's: see `builtins::parse_int`.)
pub fn integer_of_digits(digits: impl IntoIterator<Item = u32>, radix: u32) -> f64 {
    if radix.is_power_of_two() {
        let bits = radix.trailing_zeros();
        // A prefix of the bits, at least 60 once that many are seen (more
        // than the 54 the rounding reads), the bits past it dropped (`exp`
        // of them), whether any of those is set (`sticky`).
        let (mut m, mut exp, mut sticky) = (0u64, 0i32, false);
        for d in digits {
            if m >> (64 - bits) == 0 {
                m = m << bits | d as u64;
            } else {
                exp = exp.saturating_add(bits as i32);
                sticky |= d != 0;
            }
        }
        // (A set bit far below the rounding position: past a tie, if any
        // dropped bit is set. `u64 as f64` rounds to nearest, ties to even;
        // the scaling is exact, or overflows as the rounded value would.)
        return scalbn((m | sticky as u64) as f64, exp.min(2000));
    }
    // (Exact while below 2^53.)
    digits.into_iter().fold(0.0, |x, d| x * radix as f64 + d as f64)
}

/// `d` rounded to the nearest IEEE binary16 (ties to even), as its bits:
/// what a `Float16Array` stores and `Math.f16round` rounds to. NaN is the
/// canonical quiet NaN.
pub fn f16_bits(d: f64) -> u16 {
    if d.is_nan() {
        return 0x7E00;
    }
    let sign = if d.is_sign_negative() { 0x8000 } else { 0 };
    let a = d.abs();
    // Below 2^-14, subnormals: multiples of 2^-24 (1024 is the least
    // normal, which its bits are too).
    if a < 2f64.powi(-14) {
        return sign | (a * 2f64.powi(24)).round_ties_even() as u16;
    }
    // `a` = 2^`e` * `m`, `m` in [1, 2): 10 bits of `m` kept. (Each step is
    // exact: scaling by a power of two, and `m - 1` of a double in [1, 2).)
    let mut e = ((a.to_bits() >> 52) as i32) - 1023;
    let mut frac = ((a / 2f64.powi(e) - 1.0) * 1024.0).round_ties_even() as u16;
    if frac == 1024 {
        frac = 0;
        e += 1;
    }
    if e > 15 {
        return sign | 0x7C00;
    }
    sign | ((e + 15) as u16) << 10 | frac
}

/// The binary16 of bits `h`, as a double (exactly).
pub fn f16_value(h: u16) -> f64 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let (e, m) = ((h >> 10) & 0x1F, (h & 0x3FF) as f64);
    sign * match e {
        0 => m * 2f64.powi(-24),
        31 if m == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        e => (1024.0 + m) * 2f64.powi(e as i32 - 25),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A power-of-two radix's digits past 2^31 bits drop more bits than an
    /// `i32` counts: still Infinity, not 0 from a count that wrapped (nor
    /// a debug build's overflow panic). 2^29 + 100 hex digits, as
    /// `parseInt` of a string of that length takes them.
    #[test]
    fn many_dropped_bits_still_overflow() {
        let digits = std::iter::once(1).chain(std::iter::repeat_n(0, (1 << 29) + 100));
        assert_eq!(integer_of_digits(digits, 16), f64::INFINITY);
        let digits = std::iter::once(1).chain(std::iter::repeat_n(0, (1 << 28) + 100));
        assert_eq!(integer_of_digits(digits, 32), f64::INFINITY);
        assert_eq!(integer_of_digits([1, 0, 0], 16), 256.0);
    }

    /// Node's (V8's) results, as bits, on x86-64: every reduction path of
    /// the trigonometry (none, +-1, medium, large), the tie in `exp(1)`,
    /// the subnormal ends of `exp` and `log`; and `pow`'s special cases.
    #[test]
    fn bit_for_bit_with_v8() {
        let b = f64::to_bits;
        assert_eq!(b(tan(1.0)), 0x3ff8eb245cbee3a6);
        assert_eq!(b(asin(0.5)), 0x3fe0c152382d7366);
        assert_eq!(b(acos(0.5)), 0x3ff0c152382d7366);
        assert_eq!(b(atan(3.0)), 0x3ff3fc176b7a8560);
        assert_eq!(b(atan(1e5)), 0x3ff921f0d7e968a8);
        assert_eq!(b(atan2(1.0, -1.0)), 0x4002d97c7f3321d2);
        assert_eq!(b(sin(1e5)), 0x3fa24daa9c527e96);
        assert_eq!(b(cos(1e5)), 0xbfeffac3841b3da7);
        assert_eq!(b(tan(1e5)), 0xbfa250a9d503313d);
        assert_eq!(b(sin(823549.0)), 0xbfe3bc41ec71c06d);
        assert_eq!(b(cos(823549.0)), 0x3fe930880dddf826);
        assert_eq!(b(tan(823549.0)), 0xbfe91238517e869a);
        assert_eq!(b(sin(1e6)), 0xbfd6664b2568d867);
        assert_eq!(b(cos(1e6)), 0x3fedf9df9906d32c);
        assert_eq!(b(tan(1e6)), 0xbfd7e9768ab734c0);
        assert_eq!(b(sin(1e10)), 0xbfdf334c7896a4e3);
        assert_eq!(b(cos(1e10)), 0x3febf098901c931a);
        assert_eq!(b(tan(1e10)), 0xbfe1de000f443f50);
        assert_eq!(b(sin(1e22)), 0xbfeb453ab76bf397);
        assert_eq!(b(cos(1e22)), 0x3fe0be2cef01c8f4);
        assert_eq!(b(sin(1e300)), 0xbfea2c16b010e385);
        assert_eq!(b(cos(1e300)), 0xbfe2699022adc4c1);
        assert_eq!(b(exp(1.0)), 0x4005bf0a8b145769);
        assert_eq!(b(exp(0.5)), 0x3ffa61298e1e069c);
        assert_eq!(b(exp(100.0)), 0x48f3494a9b171bf5);
        assert_eq!(b(exp(709.782712893384)), 0x7fefffffffffff2a);
        assert_eq!(b(exp(-745.1332191019411)), 0x0000000000000001);
        assert_eq!(b(log(10.0)), 0x40026bb1bbb55516);
        assert_eq!(b(log(1e300)), 0x4085963447f87fb5);
        assert_eq!(b(log(0.7071)), 0xbfd62e6b3842a25e);
        assert_eq!(b(log(5e-324)), 0xc0874385446d71c3);
        assert_eq!(b(pow(2.0, 0.5)), 0x3ff6a09e667f3bcd);
        assert_eq!(b(pow(-2.0, 3.0)), 0xc020000000000000);
        assert_eq!(b(pow(2.0, -1074.0)), 0x0000000000000001);
        assert_eq!(b(pow(1.0000001, 1e12)), 0x7ff0000000000000);
        assert!(pow(1.0, f64::NAN).is_nan());
        assert!(pow(-1.0, f64::INFINITY).is_nan());
        assert!(pow(-0.5, 0.5).is_nan());
        assert_eq!(pow(f64::NAN, 0.0), 1.0);
        assert_eq!(b(pow(-0.0, -3.0)), b(f64::NEG_INFINITY));
        assert_eq!(b(atan2(-0.0, -1.0)), b(-std::f64::consts::PI));
    }

    /// The ES2015 functions against Node's (V8's) results, as bits, on
    /// x86-64: each one's ranges and thresholds, `atanh`'s cancellation for
    /// negative arguments, and libm's misses (`cbrt(27)`).
    #[test]
    fn es2015_functions_bit_for_bit_with_v8() {
        let b = f64::to_bits;
        assert_eq!(b(cbrt(27.0)), 0x4008000000000000);
        assert_eq!(b(cbrt(0.125)), 0x3fe0000000000000);
        assert_eq!(b(cbrt(5.960464477539063e-8)), 0x3f70000000000000);
        assert_eq!(b(cbrt(-1000.0)), 0xc024000000000000);
        assert_eq!(b(cbrt(3.0)), 0x3ff7137449123ef6);
        assert_eq!(b(cbrt(-0.3)), 0xbfe56bfea66ef78d);
        assert_eq!(b(cbrt(1.0e-310)), 0x2a7a9d1b0b5d7427);
        assert_eq!(b(cbrt(1e+300)), 0x54b249ad2594c37d);
        assert_eq!(b(cbrt(1.5523733198283213e+201)), 0x4ddb7ca7dab9519e);
        assert_eq!(b(cosh(1.0e-17)), 0x3ff0000000000000);
        assert_eq!(b(cosh(0.3)), 0x3ff0b9b4e0b6ec4c);
        assert_eq!(b(cosh(-0.3)), 0x3ff0b9b4e0b6ec4c);
        assert_eq!(b(cosh(1.5)), 0x4002d1bc21e22022);
        assert_eq!(b(cosh(21.9)), 0x41d82afcca727c18);
        assert_eq!(b(cosh(-30.0)), 0x429370470aec28ed);
        assert_eq!(b(cosh(709.9)), 0x7fe1fdb71f9335b9);
        assert_eq!(b(cosh(710.4)), 0x7feda98a7371610a);
        assert_eq!(b(sinh(1.0e-10)), 0x3ddb7cdfd9d7bdbb);
        assert_eq!(b(sinh(0.3)), 0x3fd37d42af54b926);
        assert_eq!(b(sinh(-0.7)), 0xbfe8465153d5bdbc);
        assert_eq!(b(sinh(1.5)), 0x400108c3aabd6a60);
        assert_eq!(b(sinh(-6.4632415771484375)), 0xc07409134cc32c3b);
        assert_eq!(b(sinh(30.0)), 0x429370470aec28ed);
        assert_eq!(b(sinh(709.9)), 0x7fe1fdb71f9335b9);
        assert_eq!(b(sinh(-710.4)), 0xffeda98a7371610a);
        assert_eq!(b(tanh(1.0e-10)), 0x3ddb7cdfd9d7bdbb);
        assert_eq!(b(tanh(0.3)), 0x3fd2a4dda7d914fa);
        assert_eq!(b(tanh(-0.7)), 0xbfe356fb17af2e92);
        assert_eq!(b(tanh(1.5)), 0x3fecf6f9786df577);
        assert_eq!(b(tanh(-21.0)), 0xbff0000000000000);
        assert_eq!(b(acosh(1.0000001)), 0x3f3d4effc065cae4);
        assert_eq!(b(acosh(1.5)), 0x3feecc2caec5160a);
        assert_eq!(b(acosh(3.0)), 0x3ffc34366179d426);
        assert_eq!(b(acosh(100000.0)), 0x402869825a921700);
        assert_eq!(b(acosh(10000000000.0)), 0x4037b810429a7c2a);
        assert_eq!(b(asinh(1.0e-10)), 0x3ddb7cdfd9d7bdbb);
        assert_eq!(b(asinh(-0.3)), 0xbfd2ec4ea565fcc1);
        assert_eq!(b(asinh(1.5)), 0x3ff31dc0090b63d9);
        assert_eq!(b(asinh(-3.0)), 0xbffd185b507edc0e);
        assert_eq!(b(asinh(100000.0)), 0x402869825a9284f4);
        assert_eq!(b(asinh(-10000000000.0)), 0xc037b810429a7c2a);
        assert_eq!(b(atanh(1.0e-10)), 0x3ddb7cdfd9d7bdbb);
        assert_eq!(b(atanh(0.3)), 0x3fd3cf2b50617c96);
        assert_eq!(b(atanh(-0.3)), 0xbfd3cf2b50617c96);
        assert_eq!(b(atanh(-0.5)), 0xbfe193ea7aad030a);
        assert_eq!(b(atanh(0.75)), 0x3fef2272ae325a57);
        assert_eq!(b(atanh(-0.9999999999999999)), 0xc032b708872320e2);
        assert_eq!(b(atanh(0.9999999999999999)), 0x4032b708872320e2);
        assert_eq!(b(expm1(1.0e-20)), 0x3bc79ca10c924223);
        assert_eq!(b(expm1(1.0e-10)), 0x3ddb7cdfd9dda4e3);
        assert_eq!(b(expm1(-0.3)), 0xbfd0966f2c7907f6);
        assert_eq!(b(expm1(0.5)), 0x3fe4c2531c3c0d38);
        assert_eq!(b(expm1(-1.0)), 0xbfe43a54e4e98864);
        assert_eq!(b(expm1(1.0)), 0x3ffb7e151628aed2);
        assert_eq!(b(expm1(5.0)), 0x40626d389970338f);
        assert_eq!(b(expm1(-5.0)), 0xbfefc8cd803fe559);
        assert_eq!(b(expm1(30.0)), 0x42a370470aec26ed);
        assert_eq!(b(expm1(50.0)), 0x44719103e4080b45);
        assert_eq!(b(expm1(700.0)), 0x7f0d945df4f8ec8e);
        assert_eq!(b(expm1(-40.0)), 0xbff0000000000000);
        assert_eq!(b(log1p(1.0e-20)), 0x3bc79ca10c924223);
        assert_eq!(b(log1p(1.0e-10)), 0x3ddb7cdfd9d1d693);
        assert_eq!(b(log1p(-0.3)), 0xbfd6d3c324e13f4e);
        assert_eq!(b(log1p(0.5)), 0x3fd9f323ecbf984c);
        assert_eq!(b(log1p(-0.9)), 0xc0026bb1bbb55516);
        assert_eq!(b(log1p(1.0)), 0x3fe62e42fefa39ef);
        assert_eq!(b(log1p(5.0)), 0x3ffcab0bfa2a2002);
        assert_eq!(b(log1p(100000000000000000000.0)), 0x4047069e2aa2aa5b);
        assert_eq!(b(log1p(1e+300)), 0x4085963447f87fb5);
        assert_eq!(b(log2(3.0)), 0x3ff95c01a39fbd68);
        assert_eq!(b(log2(0.3)), 0xbffbca9c6f53897b);
        assert_eq!(b(log2(1.5)), 0x3fe2b803473f7ad1);
        assert_eq!(b(log2(1.0e-310)), 0xc0901730dabca5f6);
        assert_eq!(b(log2(1e+300)), 0x408f24a09f1a8b89);
        assert_eq!(b(log2(0.7071067811865476)), 0xbfdffffffffffffe);
        assert_eq!(b(log10(3.0)), 0x3fde8927964fd5fd);
        assert_eq!(b(log10(0.3)), 0xbfe0bb6c34d81502);
        assert_eq!(b(log10(1.392209529876709)), 0x3fc264e9937602c0);
        assert_eq!(b(log10(1.0e-310)), 0xc073600000000000);
        assert_eq!(b(log10(1e+300)), 0x4072c00000000000);
        assert_eq!(b(log10(1e+23)), 0x4037000000000000);
    }

    /// Exact cubes give their cube root back, and `atanh` is odd.
    #[test]
    fn cbrt_of_cubes_and_atanh_odd() {
        for i in 1..=100_000u64 {
            let c = (i * i * i) as f64;
            assert_eq!(cbrt(c), i as f64, "cbrt({c})");
            assert_eq!(cbrt(-c), -(i as f64), "cbrt(-{c})");
        }
        for i in 1..100_000 {
            let x = i as f64 / 100_000.0;
            assert_eq!(atanh(-x), -atanh(x), "atanh(-{x})");
        }
        assert!(atanh(-0.0).is_sign_negative() && expm1(-0.0).is_sign_negative() && log1p(-0.0).is_sign_negative());
        assert_eq!((atanh(1.0), atanh(-1.0), log1p(-1.0)), (f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY));
        assert!(atanh(1.5).is_nan() && acosh(0.5).is_nan() && log2(-1.0).is_nan() && log10(-1.0).is_nan());
    }

    /// `pow` against Arm Optimized Routines' `pow.c` compiled without fused
    /// multiply-add or contraction, as bits: results fdlibm's `e_pow.c`
    /// gets a bit off (the first six; BeepBox computes the first four), a
    /// tie, negative bases, the over- and underflow thresholds, subnormal
    /// arguments and results, and tiny and huge exponents; then the powers
    /// that are exact.
    #[test]
    fn pow_bit_for_bit_with_arm_routines() {
        let b = f64::to_bits;
        assert_eq!(pow(2.0, -0.5), std::f64::consts::FRAC_1_SQRT_2);
        assert_eq!(b(pow(2.0, -2.5)), 0x3fc6a09e667f3bcd);
        assert_eq!(b(pow(2.0, 3.5)), 0x4026a09e667f3bcd);
        assert_eq!(b(pow(0.5, -0.7272970622351479)), 0x3ffa7d11ba4cd933);
        assert_eq!(b(pow(2.0, 0.8333333333333334)), 0x3ffc823e074ec129);
        assert_eq!(b(pow(7.696667909622192, -0.640742301940918)), 0x3fd14f4549252790);
        assert_eq!(pow(10.0, -5.0), 1e-5);
        assert_eq!(pow(10.0, 308.0), 1e308);
        assert_eq!(pow(9.0, 17.0), 16677181699666568.0);
        assert_eq!(pow(-2.5, 7.0), -610.3515625);
        assert_eq!(b(pow(-2.5, -8.0)), 0x3f45798ee2308c3a);
        assert!(pow(-8.0, 1.0 / 3.0).is_nan());
        assert_eq!(b(pow(1.0000001, 1e9)), 0x48f349445c228792);
        assert_eq!(b(pow(0.9999999, 1e9)), 0x36ea8c1679619156);
        assert_eq!(b(pow(2.0, 1023.9999999999999)), 0x7feffffffffffd3a);
        assert_eq!(pow(f64::MAX, 1.0000000000000002), f64::INFINITY);
        assert_eq!(b(pow(2.0, -1073.3)), 0x0000000000000002);
        assert_eq!(b(pow(2.0, -1074.5)), 0x0000000000000001);
        assert_eq!(b(pow(0.1, 323.5)), 0x0000000000000001);
        assert_eq!(b(pow(3.0, -678.5)), 0);
        assert_eq!(b(pow(5e-324, 0.3)), 0x2bcbdb8cdadbe161);
        assert_eq!(b(pow(1e-310, -0.9)), 0x79dc34c70a777ae0);
        assert_eq!(pow(1.5, 1e-70), 1.0);
        assert_eq!(b(pow(1.0000000000000002, 4.5e15)), 0x4005ba97e5c5ee1c);
        assert_eq!(b(pow(-1.0000000000000002, 4503599627370497.0)), 0xc005bf0a8b14576a);
        for x in [0.9999999999999999, 4503599627370495.5, f64::MAX, 5e-324, 0.1] {
            assert_eq!(b(pow(x, 0.5)), b(x.sqrt()));
            assert_eq!(b(pow(-x, 1.0)), b(-x));
            assert_eq!(b(pow(-x, -1.0)), b(-1.0 / x));
            assert_eq!(b(pow(-x, 2.0)), b(x * x));
        }
        assert_eq!(b(pow(-0.0, 0.5)), 0);
        assert_eq!(pow(f64::NEG_INFINITY, 0.5), f64::INFINITY);
        assert!(pow(f64::NAN, 0.5).is_nan());
    }
}
