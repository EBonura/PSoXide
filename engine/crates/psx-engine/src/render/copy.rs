//! Fixed-length transfers for the packet writers. The generic memcpy path
//! has to account for misalignment even when both addresses are word aligned.

/// Copy exactly N words from src to dst, in that order of memory layout.
/// The console shares a straight-line tail for 9, 11, 12 and 14 words.
///
/// # Safety
/// Both pointers must be word aligned and valid for N words of normal
/// memory (readable at src, writable at dst). The ranges must not overlap.
/// As with copy_nonoverlapping, ownership of non-Copy values must be moved.
#[inline(always)]
pub unsafe fn copy_packet_words<const N: usize>(dst: *mut u32, src: *const u32) {
    #[cfg(target_arch = "mips")]
    // SAFETY: Each assembly entry copies exactly the promised N disjoint words.
    unsafe {
        match N {
            9 => return psx_engine_copy9(dst, src),
            11 => return psx_engine_copy11(dst, src),
            12 => return psx_engine_copy12(dst, src),
            14 => return psx_engine_copy14(dst, src),
            _ => {}
        }
    }
    // SAFETY: The caller supplies aligned, disjoint ranges valid for N words.
    unsafe { core::ptr::copy_nonoverlapping(src, dst, N) }
}

#[cfg(target_arch = "mips")]
extern "C" {
    fn psx_engine_copy9(dst: *mut u32, src: *const u32);
    fn psx_engine_copy11(dst: *mut u32, src: *const u32);
    fn psx_engine_copy12(dst: *mut u32, src: *const u32);
    fn psx_engine_copy14(dst: *mut u32, src: *const u32);
}

// Fall through to each shorter packet. No loads outside the source, even
// in delay slots. The single extra word in copy12 needs one load delay.
#[cfg(target_arch = "mips")]
core::arch::global_asm!(
    r#"
    .set push
    .set noreorder
    .section .text.psx_engine_packet_copy,"ax",@progbits
    .globl psx_engine_copy14
    .type psx_engine_copy14,@function
psx_engine_copy14:
    lw $t0, 52($a1)
    lw $t1, 48($a1)
    sw $t0, 52($a0)
    sw $t1, 48($a0)
    .globl psx_engine_copy12
    .type psx_engine_copy12,@function
psx_engine_copy12:
    lw $t0, 44($a1)
    nop
    sw $t0, 44($a0)
    .globl psx_engine_copy11
    .type psx_engine_copy11,@function
psx_engine_copy11:
    lw $t0, 40($a1)
    lw $t1, 36($a1)
    sw $t0, 40($a0)
    sw $t1, 36($a0)
    .globl psx_engine_copy9
    .type psx_engine_copy9,@function
psx_engine_copy9:
    lw $t0, 32($a1)
    lw $t1, 28($a1)
    lw $t2, 24($a1)
    sw $t0, 32($a0)
    sw $t1, 28($a0)
    sw $t2, 24($a0)
    lw $t0, 20($a1)
    lw $t1, 16($a1)
    lw $t2, 12($a1)
    sw $t0, 20($a0)
    sw $t1, 16($a0)
    sw $t2, 12($a0)
    lw $t0, 8($a1)
    lw $t1, 4($a1)
    lw $t2, 0($a1)
    sw $t0, 8($a0)
    sw $t1, 4($a0)
    jr $ra
    sw $t2, 0($a0)
    .set pop
    "#
);

#[cfg(test)]
mod tests {
    use super::*;

    fn check<const N: usize>() {
        let src: [u32; N] = core::array::from_fn(|i| (i as u32 + 1) * 0x1020304);
        let mut dst = [u32::MAX; 16];
        unsafe { copy_packet_words::<N>(dst.as_mut_ptr().add(1), src.as_ptr()) };
        assert_eq!(dst[0], u32::MAX);
        assert_eq!(&dst[1..=N], src.as_slice());
        assert!(dst[N + 1..].iter().all(|&v| v == u32::MAX));
    }

    #[test]
    fn transfers_preserve_adjacent_slots() {
        check::<9>();
        check::<11>();
        check::<12>();
        check::<14>();
        check::<10>();
    }
}
