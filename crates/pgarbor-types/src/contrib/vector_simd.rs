//! Dense distance kernels — NEON / AVX2+FMA f64 SIMD with safe scalar fallback.

// ---------------------------------------------------------------------------------------------
// Distance math (dense & sparse) — NEON / AVX2+FMA f64 SIMD with safe scalar fallback
// ---------------------------------------------------------------------------------------------

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
#[inline]
pub(super) fn dense_l2_squared_scalar(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        let d0 = f64::from(x[0]) - f64::from(y[0]);
        let d1 = f64::from(x[1]) - f64::from(y[1]);
        let d2 = f64::from(x[2]) - f64::from(y[2]);
        let d3 = f64::from(x[3]) - f64::from(y[3]);
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    let mut rem = 0.0f64;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        let d = f64::from(x) - f64::from(y);
        rem += d * d;
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
#[inline]
pub(super) fn dense_dot_scalar(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        s0 += f64::from(x[0]) * f64::from(y[0]);
        s1 += f64::from(x[1]) * f64::from(y[1]);
        s2 += f64::from(x[2]) * f64::from(y[2]);
        s3 += f64::from(x[3]) * f64::from(y[3]);
    }
    let mut rem = 0.0f64;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        rem += f64::from(x) * f64::from(y);
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[inline]
pub(super) fn finalize_cosine(dot: f64, na: f64, nb: f64) -> f64 {
    let denom = (na * nb).sqrt();
    if denom == 0.0 {
        return f64::NAN;
    }
    let sim = (dot / denom).clamp(-1.0, 1.0);
    1.0 - sim
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
#[inline]
pub(super) fn dense_cosine_parts_scalar(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let (mut d0, mut d1, mut d2, mut d3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let (mut a0, mut a1, mut a2, mut a3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let (mut b0, mut b1, mut b2, mut b3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        let (x0, y0) = (f64::from(x[0]), f64::from(y[0]));
        let (x1, y1) = (f64::from(x[1]), f64::from(y[1]));
        let (x2, y2) = (f64::from(x[2]), f64::from(y[2]));
        let (x3, y3) = (f64::from(x[3]), f64::from(y[3]));
        d0 += x0 * y0; a0 += x0 * x0; b0 += y0 * y0;
        d1 += x1 * y1; a1 += x1 * x1; b1 += y1 * y1;
        d2 += x2 * y2; a2 += x2 * x2; b2 += y2 * y2;
        d3 += x3 * y3; a3 += x3 * x3; b3 += y3 * y3;
    }
    let (mut dot, mut na, mut nb) = ((d0 + d1) + (d2 + d3), (a0 + a1) + (a2 + a3), (b0 + b1) + (b2 + b3));
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        let (fx, fy) = (f64::from(x), f64::from(y));
        dot += fx * fy;
        na += fx * fx;
        nb += fy * fy;
    }
    (dot, na, nb)
}

#[cfg(test)]
#[inline]
pub(super) fn dense_cosine_distance_scalar(a: &[f32], b: &[f32]) -> f64 {
    let (dot, na, nb) = dense_cosine_parts_scalar(a, b);
    finalize_cosine(dot, na, nb)
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
#[inline]
pub(super) fn dense_l1_scalar(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        s0 += (f64::from(x[0]) - f64::from(y[0])).abs();
        s1 += (f64::from(x[1]) - f64::from(y[1])).abs();
        s2 += (f64::from(x[2]) - f64::from(y[2])).abs();
        s3 += (f64::from(x[3]) - f64::from(y[3])).abs();
    }
    let mut rem = 0.0f64;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        rem += (f64::from(x) - f64::from(y)).abs();
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dense_l2_squared_neon(a: &[f32], b: &[f32]) -> f64 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f64(0.0);
    let mut s1 = vdupq_n_f64(0.0);
    let mut s2 = vdupq_n_f64(0.0);
    let mut s3 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: `i + 8 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            let a1 = vld1q_f32(pa.add(i + 4));
            let b1 = vld1q_f32(pb.add(i + 4));
            let d0 = vsubq_f64(vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0)));
            let d1 = vsubq_f64(vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0));
            let d2 = vsubq_f64(vcvt_f64_f32(vget_low_f32(a1)), vcvt_f64_f32(vget_low_f32(b1)));
            let d3 = vsubq_f64(vcvt_high_f64_f32(a1), vcvt_high_f64_f32(b1));
            s0 = vfmaq_f64(s0, d0, d0);
            s1 = vfmaq_f64(s1, d1, d1);
            s2 = vfmaq_f64(s2, d2, d2);
            s3 = vfmaq_f64(s3, d3, d3);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: `i + 4 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            let d0 = vsubq_f64(vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0)));
            let d1 = vsubq_f64(vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0));
            s0 = vfmaq_f64(s0, d0, d0);
            s1 = vfmaq_f64(s1, d1, d1);
        }
        i += 4;
    }
    let mut sum = vaddvq_f64(vaddq_f64(vaddq_f64(s0, s1), vaddq_f64(s2, s3)));
    while i < n {
        let d = f64::from(a[i]) - f64::from(b[i]);
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dense_dot_neon(a: &[f32], b: &[f32]) -> f64 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f64(0.0);
    let mut s1 = vdupq_n_f64(0.0);
    let mut s2 = vdupq_n_f64(0.0);
    let mut s3 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: `i + 8 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            let a1 = vld1q_f32(pa.add(i + 4));
            let b1 = vld1q_f32(pb.add(i + 4));
            s0 = vfmaq_f64(s0, vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0)));
            s1 = vfmaq_f64(s1, vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0));
            s2 = vfmaq_f64(s2, vcvt_f64_f32(vget_low_f32(a1)), vcvt_f64_f32(vget_low_f32(b1)));
            s3 = vfmaq_f64(s3, vcvt_high_f64_f32(a1), vcvt_high_f64_f32(b1));
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: `i + 4 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            s0 = vfmaq_f64(s0, vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0)));
            s1 = vfmaq_f64(s1, vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0));
        }
        i += 4;
    }
    let mut sum = vaddvq_f64(vaddq_f64(vaddq_f64(s0, s1), vaddq_f64(s2, s3)));
    while i < n {
        sum += f64::from(a[i]) * f64::from(b[i]);
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dense_cosine_parts_neon(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let (mut d0, mut d1, mut d2, mut d3) =
        (vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0));
    let (mut a0_acc, mut a1_acc, mut a2_acc, mut a3_acc) =
        (vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0));
    let (mut b0_acc, mut b1_acc, mut b2_acc, mut b3_acc) =
        (vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0));
    let mut i = 0usize;
    // SAFETY: Each loop/tail guards `i + k <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
    unsafe {
        while i + 8 <= n {
            let va0 = vld1q_f32(pa.add(i));
            let vb0 = vld1q_f32(pb.add(i));
            let va1 = vld1q_f32(pa.add(i + 4));
            let vb1 = vld1q_f32(pb.add(i + 4));
            let xa0 = vcvt_f64_f32(vget_low_f32(va0));
            let yb0 = vcvt_f64_f32(vget_low_f32(vb0));
            let xa1 = vcvt_high_f64_f32(va0);
            let yb1 = vcvt_high_f64_f32(vb0);
            d0 = vfmaq_f64(d0, xa0, yb0);
            a0_acc = vfmaq_f64(a0_acc, xa0, xa0);
            b0_acc = vfmaq_f64(b0_acc, yb0, yb0);
            d1 = vfmaq_f64(d1, xa1, yb1);
            a1_acc = vfmaq_f64(a1_acc, xa1, xa1);
            b1_acc = vfmaq_f64(b1_acc, yb1, yb1);
            let xa2 = vcvt_f64_f32(vget_low_f32(va1));
            let yb2 = vcvt_f64_f32(vget_low_f32(vb1));
            let xa3 = vcvt_high_f64_f32(va1);
            let yb3 = vcvt_high_f64_f32(vb1);
            d2 = vfmaq_f64(d2, xa2, yb2);
            a2_acc = vfmaq_f64(a2_acc, xa2, xa2);
            b2_acc = vfmaq_f64(b2_acc, yb2, yb2);
            d3 = vfmaq_f64(d3, xa3, yb3);
            a3_acc = vfmaq_f64(a3_acc, xa3, xa3);
            b3_acc = vfmaq_f64(b3_acc, yb3, yb3);
            i += 8;
        }
        if i + 4 <= n {
            let va0 = vld1q_f32(pa.add(i));
            let vb0 = vld1q_f32(pb.add(i));
            let xa0 = vcvt_f64_f32(vget_low_f32(va0));
            let yb0 = vcvt_f64_f32(vget_low_f32(vb0));
            let xa1 = vcvt_high_f64_f32(va0);
            let yb1 = vcvt_high_f64_f32(vb0);
            d0 = vfmaq_f64(d0, xa0, yb0);
            a0_acc = vfmaq_f64(a0_acc, xa0, xa0);
            b0_acc = vfmaq_f64(b0_acc, yb0, yb0);
            d1 = vfmaq_f64(d1, xa1, yb1);
            a1_acc = vfmaq_f64(a1_acc, xa1, xa1);
            b1_acc = vfmaq_f64(b1_acc, yb1, yb1);
            i += 4;
        }
    }
    let mut dot = vaddvq_f64(vaddq_f64(vaddq_f64(d0, d1), vaddq_f64(d2, d3)));
    let mut na = vaddvq_f64(vaddq_f64(vaddq_f64(a0_acc, a1_acc), vaddq_f64(a2_acc, a3_acc)));
    let mut nb = vaddvq_f64(vaddq_f64(vaddq_f64(b0_acc, b1_acc), vaddq_f64(b2_acc, b3_acc)));
    while i < n {
        let (fx, fy) = (f64::from(a[i]), f64::from(b[i]));
        dot += fx * fy;
        na += fx * fx;
        nb += fy * fy;
        i += 1;
    }
    (dot, na, nb)
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dense_l1_neon(a: &[f32], b: &[f32]) -> f64 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f64(0.0);
    let mut s1 = vdupq_n_f64(0.0);
    let mut s2 = vdupq_n_f64(0.0);
    let mut s3 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: `i + 8 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            let a1 = vld1q_f32(pa.add(i + 4));
            let b1 = vld1q_f32(pb.add(i + 4));
            s0 = vaddq_f64(s0, vabdq_f64(vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0))));
            s1 = vaddq_f64(s1, vabdq_f64(vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0)));
            s2 = vaddq_f64(s2, vabdq_f64(vcvt_f64_f32(vget_low_f32(a1)), vcvt_f64_f32(vget_low_f32(b1))));
            s3 = vaddq_f64(s3, vabdq_f64(vcvt_high_f64_f32(a1), vcvt_high_f64_f32(b1)));
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: `i + 4 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            s0 = vaddq_f64(s0, vabdq_f64(vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0))));
            s1 = vaddq_f64(s1, vabdq_f64(vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0)));
        }
        i += 4;
    }
    let mut sum = vaddvq_f64(vaddq_f64(vaddq_f64(s0, s1), vaddq_f64(s2, s3)));
    while i < n {
        sum += (f64::from(a[i]) - f64::from(b[i])).abs();
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn hsum_m256d(
    #[cfg(target_arch = "x86")] v: core::arch::x86::__m256d,
    #[cfg(target_arch = "x86_64")] v: core::arch::x86_64::__m256d,
) -> f64 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let hi = _mm256_extractf128_pd(v, 1);
    let lo = _mm256_castpd256_pd128(v);
    let sum2 = _mm_add_pd(lo, hi);
    let shuf = _mm_unpackhi_pd(sum2, sum2);
    _mm_cvtsd_f64(_mm_add_sd(sum2, shuf))
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dense_l2_squared_avx2(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = _mm256_setzero_pd();
    let mut s1 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let a1 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i + 4)));
            let b1 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i + 4)));
            let d0 = _mm256_sub_pd(a0, b0);
            let d1 = _mm256_sub_pd(a1, b1);
            s0 = _mm256_fmadd_pd(d0, d0, s0);
            s1 = _mm256_fmadd_pd(d1, d1, s1);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 4 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let d0 = _mm256_sub_pd(a0, b0);
            s0 = _mm256_fmadd_pd(d0, d0, s0);
        }
        i += 4;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256d(_mm256_add_pd(s0, s1)) };
    while i < n {
        let d = f64::from(a[i]) - f64::from(b[i]);
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dense_dot_avx2(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = _mm256_setzero_pd();
    let mut s1 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let a1 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i + 4)));
            let b1 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i + 4)));
            s0 = _mm256_fmadd_pd(a0, b0, s0);
            s1 = _mm256_fmadd_pd(a1, b1, s1);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 4 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            s0 = _mm256_fmadd_pd(a0, b0, s0);
        }
        i += 4;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256d(_mm256_add_pd(s0, s1)) };
    while i < n {
        sum += f64::from(a[i]) * f64::from(b[i]);
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dense_cosine_parts_avx2(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let (mut d0, mut d1) = (_mm256_setzero_pd(), _mm256_setzero_pd());
    let (mut a0_acc, mut a1_acc) = (_mm256_setzero_pd(), _mm256_setzero_pd());
    let (mut b0_acc, mut b1_acc) = (_mm256_setzero_pd(), _mm256_setzero_pd());
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let x0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let y0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let x1 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i + 4)));
            let y1 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i + 4)));
            d0 = _mm256_fmadd_pd(x0, y0, d0);
            a0_acc = _mm256_fmadd_pd(x0, x0, a0_acc);
            b0_acc = _mm256_fmadd_pd(y0, y0, b0_acc);
            d1 = _mm256_fmadd_pd(x1, y1, d1);
            a1_acc = _mm256_fmadd_pd(x1, x1, a1_acc);
            b1_acc = _mm256_fmadd_pd(y1, y1, b1_acc);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 4 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let x0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let y0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            d0 = _mm256_fmadd_pd(x0, y0, d0);
            a0_acc = _mm256_fmadd_pd(x0, x0, a0_acc);
            b0_acc = _mm256_fmadd_pd(y0, y0, b0_acc);
        }
        i += 4;
    }
    // SAFETY: Caller verified AVX2.
    let (mut dot, mut na, mut nb) = unsafe {
        (
            hsum_m256d(_mm256_add_pd(d0, d1)),
            hsum_m256d(_mm256_add_pd(a0_acc, a1_acc)),
            hsum_m256d(_mm256_add_pd(b0_acc, b1_acc)),
        )
    };
    while i < n {
        let (fx, fy) = (f64::from(a[i]), f64::from(b[i]));
        dot += fx * fy;
        na += fx * fx;
        nb += fy * fy;
        i += 1;
    }
    (dot, na, nb)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dense_l1_avx2(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let sign_mask = _mm256_set1_pd(-0.0);
    let mut s0 = _mm256_setzero_pd();
    let mut s1 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let a1 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i + 4)));
            let b1 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i + 4)));
            s0 = _mm256_add_pd(s0, _mm256_andnot_pd(sign_mask, _mm256_sub_pd(a0, b0)));
            s1 = _mm256_add_pd(s1, _mm256_andnot_pd(sign_mask, _mm256_sub_pd(a1, b1)));
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 4 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            s0 = _mm256_add_pd(s0, _mm256_andnot_pd(sign_mask, _mm256_sub_pd(a0, b0)));
        }
        i += 4;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256d(_mm256_add_pd(s0, s1)) };
    while i < n {
        sum += (f64::from(a[i]) - f64::from(b[i])).abs();
        i += 1;
    }
    sum
}

pub fn dense_l2_squared(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
        unsafe { dense_l2_squared_neon(a, b) }
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA verified at runtime; callee bounds all loads to `min(len)`.
            return unsafe { dense_l2_squared_avx2(a, b) };
        }
        dense_l2_squared_scalar(a, b)
    }
}

pub fn dense_l2(a: &[f32], b: &[f32]) -> f64 {
    dense_l2_squared(a, b).sqrt()
}

pub fn dense_dot(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
        unsafe { dense_dot_neon(a, b) }
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA verified at runtime; callee bounds all loads to `min(len)`.
            return unsafe { dense_dot_avx2(a, b) };
        }
        dense_dot_scalar(a, b)
    }
}

/// Every `f32` widens cleanly into `f64` without overflow/underflow when squared
/// (`f32::MAX^2 ≈ 1.16e77 << f64::MAX`, `min_subnormal^2 ≈ 1.96e-90 >> f64::MIN_POSITIVE`),
/// and `NaN` / `±Inf` propagate identically through `dense_dot(a, a).sqrt()`.
pub fn dense_norm(a: &[f32]) -> f64 {
    dense_dot(a, a).sqrt()
}

#[inline]
pub(super) fn dense_cosine_parts(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
        unsafe { dense_cosine_parts_neon(a, b) }
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA verified at runtime; callee bounds all loads to `min(len)`.
            return unsafe { dense_cosine_parts_avx2(a, b) };
        }
        dense_cosine_parts_scalar(a, b)
    }
}

pub fn dense_cosine_distance(a: &[f32], b: &[f32]) -> f64 {
    let (dot, na, nb) = dense_cosine_parts(a, b);
    finalize_cosine(dot, na, nb)
}

pub fn dense_l1(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
        unsafe { dense_l1_neon(a, b) }
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA verified at runtime; callee bounds all loads to `min(len)`.
            return unsafe { dense_l1_avx2(a, b) };
        }
        dense_l1_scalar(a, b)
    }
}
