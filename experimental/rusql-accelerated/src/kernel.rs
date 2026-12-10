use rusql::{Error, Result};
use std::cmp::Ordering;

/// SQL comparison after NULL propagation; integer operands stay integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}
impl Comparison {
    pub const ALL: [Self; 6] = [Self::Eq, Self::Ne, Self::Lt, Self::Le, Self::Gt, Self::Ge];
    pub fn test_ordering(self, ordering: Ordering) -> bool {
        match self {
            Self::Eq => ordering == Ordering::Equal,
            Self::Ne => ordering != Ordering::Equal,
            Self::Lt => ordering == Ordering::Less,
            Self::Le => ordering != Ordering::Greater,
            Self::Gt => ordering == Ordering::Greater,
            Self::Ge => ordering != Ordering::Less,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dispatch {
    /// Runtime detection; unsupported CPUs and architectures use scalar code.
    #[default]
    Auto,
    /// Also useful for deterministic differential tests and benchmarking.
    Scalar,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kernel {
    Scalar,
    Avx512,
}
pub fn avx512_available() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        std::is_x86_feature_detected!("avx512f")
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        false
    }
}

/// Write a physical-row selection bitmap into caller-owned storage.
///
/// NULL bits mean NULL, so they are always cleared from the WHERE selection,
/// including `Ne`. Both masks must cover every input row; surplus output words
/// and unused tail bits are cleared. No alignment or vector-width requirement
/// is imposed on the input. This function allocates no memory.
pub fn compare_i64_into(
    values: &[i64],
    nulls: &[u64],
    rhs: i64,
    op: Comparison,
    dispatch: Dispatch,
    output: &mut [u64],
) -> Result<Kernel> {
    let words = values.len().div_ceil(64);
    if nulls.len() < words || output.len() < words {
        return Err(Error::new("integer comparison bitmap too short"));
    }
    output.fill(0);
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if dispatch == Dispatch::Auto && avx512_available() && values.len() >= 8 {
        // SAFETY: runtime detection includes OS AVX-512 support. The isolated
        // kernel uses full in-bounds unaligned loads and scalar tails only.
        unsafe { avx512::compare(values, rhs, op, output) };
        clear_nulls(output, nulls, words);
        return Ok(Kernel::Avx512);
    }
    let _ = dispatch;
    for (index, &value) in values.iter().enumerate() {
        if op.test_ordering(value.cmp(&rhs)) {
            output[index / 64] |= 1 << (index % 64);
        }
    }
    clear_nulls(output, nulls, words);
    Ok(Kernel::Scalar)
}
fn clear_nulls(output: &mut [u64], nulls: &[u64], words: usize) {
    for index in 0..words {
        output[index] &= !nulls[index];
    }
}

// The only unsafe implementation in the companion. No unsafe code enters core.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod avx512 {
    use super::Comparison;
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    // Contract: caller has checked avx512f at runtime and output covers values.
    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn compare(values: &[i64], rhs: i64, op: Comparison, output: &mut [u64]) {
        let broadcast = _mm512_set1_epi64(rhs);
        let full = values.len() / 8 * 8;
        for index in (0..full).step_by(8) {
            // SAFETY: index + 8 <= full <= values.len(). loadu accepts any
            // alignment and reads exactly 64 initialized bytes of this slice.
            let lanes = unsafe { _mm512_loadu_si512(values.as_ptr().add(index).cast()) };
            // Intel VPCMPQ immediates: EQ=0, NE=4, LT=1, LE=2, GT=6, GE=5.
            let mask = match op {
                Comparison::Eq => _mm512_cmp_epi64_mask::<0>(lanes, broadcast),
                Comparison::Ne => _mm512_cmp_epi64_mask::<4>(lanes, broadcast),
                Comparison::Lt => _mm512_cmp_epi64_mask::<1>(lanes, broadcast),
                Comparison::Le => _mm512_cmp_epi64_mask::<2>(lanes, broadcast),
                Comparison::Gt => _mm512_cmp_epi64_mask::<6>(lanes, broadcast),
                Comparison::Ge => _mm512_cmp_epi64_mask::<5>(lanes, broadcast),
            };
            output[index / 64] |= u64::from(mask) << (index % 64);
        }
        for (index, value) in values.iter().enumerate().skip(full) {
            if op.test_ordering(value.cmp(&rhs)) {
                output[index / 64] |= 1 << (index % 64);
            }
        }
    }
}
