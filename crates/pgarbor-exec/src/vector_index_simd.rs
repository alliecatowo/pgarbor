//! SIMD-accelerated `f32` distance kernels (NEON, AVX2+FMA, and scalar fallback).

use pgarbor_catalog::index_am::VectorMetric;

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
#[inline]
pub(super) fn fast_dot_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut s4 = 0.0f32;
    let mut s5 = 0.0f32;
    let mut s6 = 0.0f32;
    let mut s7 = 0.0f32;
    let mut ac = a.chunks_exact(8);
    let mut bc = b.chunks_exact(8);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        s0 += x[0] * y[0];
        s1 += x[1] * y[1];
        s2 += x[2] * y[2];
        s3 += x[3] * y[3];
        s4 += x[4] * y[4];
        s5 += x[5] * y[5];
        s6 += x[6] * y[6];
        s7 += x[7] * y[7];
    }
    let mut rem = 0.0f32;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        rem += x * y;
    }
    ((s0 + s1) + (s2 + s3)) + ((s4 + s5) + (s6 + s7)) + rem
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
#[inline]
pub(super) fn fast_l2_sq_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        let d0 = x[0] - y[0];
        let d1 = x[1] - y[1];
        let d2 = x[2] - y[2];
        let d3 = x[3] - y[3];
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    let mut rem = 0.0f32;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        let d = x - y;
        rem += d * d;
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
#[inline]
pub(super) fn fast_l1_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        s0 += (x[0] - y[0]).abs();
        s1 += (x[1] - y[1]).abs();
        s2 += (x[2] - y[2]).abs();
        s3 += (x[3] - y[3]).abs();
    }
    let mut rem = 0.0f32;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        rem += (x - y).abs();
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
pub(super) unsafe fn fast_dot_f32_neon(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f32(0.0);
    let mut s1 = vdupq_n_f32(0.0);
    let mut s2 = vdupq_n_f32(0.0);
    let mut s3 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    // SAFETY: Both loops guard loads with `i + 16 <= n` / `i + 4 <= n` where `n = a.len().min(b.len())`;
    // `vld1q_f32` permits unaligned loads.
    unsafe {
        while i + 16 <= n {
            s0 = vfmaq_f32(s0, vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
            s1 = vfmaq_f32(s1, vld1q_f32(pa.add(i + 4)), vld1q_f32(pb.add(i + 4)));
            s2 = vfmaq_f32(s2, vld1q_f32(pa.add(i + 8)), vld1q_f32(pb.add(i + 8)));
            s3 = vfmaq_f32(s3, vld1q_f32(pa.add(i + 12)), vld1q_f32(pb.add(i + 12)));
            i += 16;
        }
        while i + 4 <= n {
            s0 = vfmaq_f32(s0, vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
            i += 4;
        }
    }
    let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
    while i < n {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
pub(super) unsafe fn fast_l2_sq_f32_neon(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f32(0.0);
    let mut s1 = vdupq_n_f32(0.0);
    let mut s2 = vdupq_n_f32(0.0);
    let mut s3 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    // SAFETY: Both loops guard loads with `i + 16 <= n` / `i + 4 <= n` where `n = a.len().min(b.len())`;
    // `vld1q_f32` permits unaligned loads.
    unsafe {
        while i + 16 <= n {
            let d0 = vsubq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
            let d1 = vsubq_f32(vld1q_f32(pa.add(i + 4)), vld1q_f32(pb.add(i + 4)));
            let d2 = vsubq_f32(vld1q_f32(pa.add(i + 8)), vld1q_f32(pb.add(i + 8)));
            let d3 = vsubq_f32(vld1q_f32(pa.add(i + 12)), vld1q_f32(pb.add(i + 12)));
            s0 = vfmaq_f32(s0, d0, d0);
            s1 = vfmaq_f32(s1, d1, d1);
            s2 = vfmaq_f32(s2, d2, d2);
            s3 = vfmaq_f32(s3, d3, d3);
            i += 16;
        }
        while i + 4 <= n {
            let d0 = vsubq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
            s0 = vfmaq_f32(s0, d0, d0);
            i += 4;
        }
    }
    let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
    while i < n {
        let d = a[i] - b[i];
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
pub(super) unsafe fn fast_l1_f32_neon(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f32(0.0);
    let mut s1 = vdupq_n_f32(0.0);
    let mut s2 = vdupq_n_f32(0.0);
    let mut s3 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    // SAFETY: Both loops guard loads with `i + 16 <= n` / `i + 4 <= n` where `n = a.len().min(b.len())`;
    // `vld1q_f32` permits unaligned loads.
    unsafe {
        while i + 16 <= n {
            s0 = vaddq_f32(s0, vabdq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i))));
            s1 = vaddq_f32(s1, vabdq_f32(vld1q_f32(pa.add(i + 4)), vld1q_f32(pb.add(i + 4))));
            s2 = vaddq_f32(s2, vabdq_f32(vld1q_f32(pa.add(i + 8)), vld1q_f32(pb.add(i + 8))));
            s3 = vaddq_f32(s3, vabdq_f32(vld1q_f32(pa.add(i + 12)), vld1q_f32(pb.add(i + 12))));
            i += 16;
        }
        while i + 4 <= n {
            s0 = vaddq_f32(s0, vabdq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i))));
            i += 4;
        }
    }
    let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
    while i < n {
        sum += (a[i] - b[i]).abs();
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
pub(super) unsafe fn hsum_m256(
    #[cfg(target_arch = "x86")] v: core::arch::x86::__m256,
    #[cfg(target_arch = "x86_64")] v: core::arch::x86_64::__m256,
) -> f32 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let hi = _mm256_extractf128_ps(v, 1);
    let lo = _mm256_castps256_ps128(v);
    let s4 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(s4);
    let s2 = _mm_add_ps(s4, shuf);
    let hi1 = _mm_movehl_ps(shuf, s2);
    _mm_cvtss_f32(_mm_add_ss(s2, hi1))
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
pub(super) unsafe fn fast_dot_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = _mm256_setzero_ps();
    let mut s1 = _mm256_setzero_ps();
    let mut s2 = _mm256_setzero_ps();
    let mut s3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 32 <= n`; `_mm256_loadu_ps` allows unaligned loads.
        unsafe {
            s0 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)), s0);
            s1 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 8)), _mm256_loadu_ps(pb.add(i + 8)), s1);
            s2 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 16)), _mm256_loadu_ps(pb.add(i + 16)), s2);
            s3 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 24)), _mm256_loadu_ps(pb.add(i + 24)), s3);
        }
        i += 32;
    }
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`.
        unsafe {
            s0 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)), s0);
        }
        i += 8;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256(_mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3))) };
    while i < n {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
pub(super) unsafe fn fast_l2_sq_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = _mm256_setzero_ps();
    let mut s1 = _mm256_setzero_ps();
    let mut s2 = _mm256_setzero_ps();
    let mut s3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 32 <= n`.
        unsafe {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            let d1 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 8)), _mm256_loadu_ps(pb.add(i + 8)));
            let d2 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 16)), _mm256_loadu_ps(pb.add(i + 16)));
            let d3 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 24)), _mm256_loadu_ps(pb.add(i + 24)));
            s0 = _mm256_fmadd_ps(d0, d0, s0);
            s1 = _mm256_fmadd_ps(d1, d1, s1);
            s2 = _mm256_fmadd_ps(d2, d2, s2);
            s3 = _mm256_fmadd_ps(d3, d3, s3);
        }
        i += 32;
    }
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`.
        unsafe {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            s0 = _mm256_fmadd_ps(d0, d0, s0);
        }
        i += 8;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256(_mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3))) };
    while i < n {
        let d = a[i] - b[i];
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
pub(super) unsafe fn fast_l1_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let sign_mask = _mm256_set1_ps(-0.0);
    let mut s0 = _mm256_setzero_ps();
    let mut s1 = _mm256_setzero_ps();
    let mut s2 = _mm256_setzero_ps();
    let mut s3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 32 <= n`.
        unsafe {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            let d1 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 8)), _mm256_loadu_ps(pb.add(i + 8)));
            let d2 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 16)), _mm256_loadu_ps(pb.add(i + 16)));
            let d3 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 24)), _mm256_loadu_ps(pb.add(i + 24)));
            s0 = _mm256_add_ps(s0, _mm256_andnot_ps(sign_mask, d0));
            s1 = _mm256_add_ps(s1, _mm256_andnot_ps(sign_mask, d1));
            s2 = _mm256_add_ps(s2, _mm256_andnot_ps(sign_mask, d2));
            s3 = _mm256_add_ps(s3, _mm256_andnot_ps(sign_mask, d3));
        }
        i += 32;
    }
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`.
        unsafe {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            s0 = _mm256_add_ps(s0, _mm256_andnot_ps(sign_mask, d0));
        }
        i += 8;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256(_mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3))) };
    while i < n {
        sum += (a[i] - b[i]).abs();
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline(always)]
pub(super) fn dot_f32_neon_safe(a: &[f32], b: &[f32]) -> f32 {
    // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
    unsafe { fast_dot_f32_neon(a, b) }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline(always)]
pub(super) fn l2_sq_f32_neon_safe(a: &[f32], b: &[f32]) -> f32 {
    // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
    unsafe { fast_l2_sq_f32_neon(a, b) }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline(always)]
pub(super) fn l1_f32_neon_safe(a: &[f32], b: &[f32]) -> f32 {
    // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
    unsafe { fast_l1_f32_neon(a, b) }
}

pub(super) fn cosine_from_dot(dot: f32) -> f32 {
    if dot.is_finite() { 1.0 - dot.clamp(-1.0, 1.0) } else { f32::NAN }
}

pub(super) type F32DistFn = fn(&[f32], &[f32]) -> f32;

pub(super) fn resolve_dot_fn() -> F32DistFn {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        dot_f32_neon_safe
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            return |a, b| {
                // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                unsafe { fast_dot_f32_avx2(a, b) }
            };
        }
        fast_dot_f32_scalar
    }
}

pub(super) fn resolve_l2_sq_fn() -> F32DistFn {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        l2_sq_f32_neon_safe
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            return |a, b| {
                // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                unsafe { fast_l2_sq_f32_avx2(a, b) }
            };
        }
        fast_l2_sq_f32_scalar
    }
}

pub(super) fn resolve_l1_fn() -> F32DistFn {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        l1_f32_neon_safe
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            return |a, b| {
                // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                unsafe { fast_l1_f32_avx2(a, b) }
            };
        }
        fast_l1_f32_scalar
    }
}

/// Resolve the flat `f32` metric distance function pointer once per `MemVecStore`,
/// hoisting both CPU feature detection and `metric` dispatch out of the hot loop.
pub(super) fn resolve_dist_fn(metric: VectorMetric) -> Option<F32DistFn> {
    match metric {
        VectorMetric::Cosine => {
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            {
                Some(|a, b| cosine_from_dot(dot_f32_neon_safe(a, b)))
            }
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            {
                #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
                if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
                    return Some(|a, b| {
                        // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                        cosine_from_dot(unsafe { fast_dot_f32_avx2(a, b) })
                    });
                }
                Some(|a, b| cosine_from_dot(fast_dot_f32_scalar(a, b)))
            }
        }
        VectorMetric::InnerProduct => {
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            {
                Some(|a, b| -dot_f32_neon_safe(a, b))
            }
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            {
                #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
                if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
                    return Some(|a, b| {
                        // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                        -unsafe { fast_dot_f32_avx2(a, b) }
                    });
                }
                Some(|a, b| -fast_dot_f32_scalar(a, b))
            }
        }
        VectorMetric::L2 => Some(resolve_l2_sq_fn()),
        VectorMetric::L1 => Some(resolve_l1_fn()),
        _ => None,
    }
}

/// SIMD-accelerated `f32` dot product (NEON / AVX2+FMA with safe scalar fallback for WASM).
#[inline(always)]
pub(super) fn fast_dot_f32(a: &[f32], b: &[f32]) -> f32 {
    resolve_dot_fn()(a, b)
}

/// SIMD-accelerated `f32` squared L2 distance (NEON / AVX2+FMA with safe scalar fallback for WASM).
#[inline(always)]
pub(super) fn fast_l2_sq_f32(a: &[f32], b: &[f32]) -> f32 {
    resolve_l2_sq_fn()(a, b)
}

/// SIMD-accelerated `f32` L1 distance (NEON / AVX2+FMA with safe scalar fallback for WASM).
#[inline(always)]
pub(super) fn fast_l1_f32(a: &[f32], b: &[f32]) -> f32 {
    resolve_l1_fn()(a, b)
}
