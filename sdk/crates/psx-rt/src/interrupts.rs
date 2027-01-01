//! Minimal interrupt support used by engine-level clocks.
//!
//! The first consumer is a monotonic VBlank counter. We install a
//! tiny exception-vector trampoline that handles VBlank IRQs itself,
//! increments a volatile counter, acknowledges the IRQ, then returns
//! with `rfe`. The handler deliberately uses only the MIPS kernel
//! registers `$k0/$k1`, so it does not need a stack frame.

#[cfg(target_arch = "mips")]
use psx_hw::{cop0, dma, gpu, gte, memory};
#[cfg(target_arch = "mips")]
use psx_io::irq;

/// What the exception handler and the dispatcher share, in one place so the handler reaches
/// it with one `lui`. Zero `registered` (a program that registers nothing) means the handler
/// never leaves for the dispatcher.
#[repr(C, align(16))]
pub(crate) struct IrqCell {
    /// The sources the dispatcher is to serve: `I_STAT & I_MASK` as the handler read it on entry
    /// for a source interrupt, VBlank alone (1) for the VBlank hooks. The handler writes it only
    /// on its way to the dispatcher.
    pub(crate) pending: u32,
    /// The `I_STAT` bits something is registered with the dispatcher for (bit 0: VBlank hooks).
    pub(crate) registered: u32,
    /// Where the handler jumps for a registered bit. Set by the first registration, so the
    /// dispatcher's code, stack and table are linked only into a program that registers.
    pub(crate) vector: u32,
    /// The dispatcher's address once a VBlank hook is registered, else 0. The VBlank path tests
    /// this one word, so a program with no hook pays a load and a branch per VBlank.
    pub(crate) vblank_vector: u32,
}

#[no_mangle]
pub(crate) static mut __psx_rt_irq: IrqCell = IrqCell {
    pending: 0,
    registered: 0,
    vector: 0,
    vblank_vector: 0,
};

#[cfg(target_arch = "mips")]
core::arch::global_asm!(
    r#"
    .set noreorder
    # The presentation cap's bookkeeping for one applied display flip: arm the
    # hold (the cap's VBlanks, counted down once per edge below) and count the
    # flip in the interval histogram by the edges since the last one. Clobbers
    # $26 and $27.
    .macro PSX_RT_FLIP_RECORD
    lui   $26, %hi(__psx_rt_flip_min)
    lw    $27, %lo(__psx_rt_flip_min)($26)
    lui   $26, %hi(__psx_rt_flip_hold)
    sw    $27, %lo(__psx_rt_flip_hold)($26)
    lui   $26, %hi(__psx_rt_flip_age)
    lw    $27, %lo(__psx_rt_flip_age)($26)
    nop
    sw    $zero, %lo(__psx_rt_flip_age)($26)
    sltiu $26, $27, 7
    bnez  $26, .Lpsx_flip_bucket\@
    nop
    addiu $27, $zero, 7
.Lpsx_flip_bucket\@:
    sll   $27, $27, 2
    lui   $26, %hi(__psx_rt_flip_hist)
    addu  $26, $26, $27
    lw    $27, %lo(__psx_rt_flip_hist)($26)
    nop
    addiu $27, $27, 1
    sw    $27, %lo(__psx_rt_flip_hist)($26)
    .endm
    # The present queue's kick (`crate::present`), one implementation run in
    # two places: by the VBlank handler below with $26 and $27, and by
    # `__psx_rt_present_kick` with $8 and $9, which the thread calls with CPU
    # interrupts masked, so the two never run at once. A published part waits
    # in __psx_rt_present_head (0 = empty) with its display word in
    # __psx_rt_present_display (0 for a part that is not the frame's last). It
    # is kicked once the frame before it is on screen (the flip word is 0: the
    # buffer it draws into is no longer shown, and that frame's GP0(1Fh) has
    # run) and DMA channel 2 is idle: acknowledge GPUSTAT bit 24 with GP1(02h)
    # (the part's own GP0(1Fh), if it is the last, raises it again), point GP0
    # DMA at the CPU, enable channel 2 in DPCR, start the linked-list walk,
    # then move the display word to the flip word and empty the slot. The
    # kick never writes GP1(05h): a flip is the handler's alone, at an edge.
    # Falls through when the slot is empty or the part was kicked, and
    # branches to \busy when a part waits.
    .macro PSX_RT_PRESENT_KICK a, b, kicks, busy
    lui   \a, %hi(__psx_rt_present_head)
    lw    \b, %lo(__psx_rt_present_head)(\a)
    nop
    beqz  \b, .Lpsx_kick_end\@
    nop
    lui   \a, %hi(__psx_rt_pending_gp1)
    lw    \a, %lo(__psx_rt_pending_gp1)(\a)
    nop
    bnez  \a, \busy
    nop
    lui   \a, {io_hi}
    lw    \b, {gpu_chcr}(\a)
    nop
    srl   \b, \b, {chcr_start_shift}
    andi  \b, \b, 1
    bnez  \b, \busy
    nop
    lui   \b, {ack_irq_hi}
    sw    \b, {gp1}(\a)
    lui   \b, {dma_dir_hi}
    ori   \b, \b, {dma_dir_lo}
    sw    \b, {gp1}(\a)
    lw    \b, {dpcr}(\a)
    nop
    ori   \b, \b, {gpu_dpcr_enable}
    sw    \b, {dpcr}(\a)
    lui   \b, %hi(__psx_rt_present_head)
    lw    \b, %lo(__psx_rt_present_head)(\b)
    nop
    sw    \b, {gpu_madr}(\a)
    sw    $zero, {gpu_bcr}(\a)
    lui   \b, {chcr_hi}
    ori   \b, \b, {chcr_lo}
    sw    \b, {gpu_chcr}(\a)
    lui   \a, %hi(__psx_rt_present_display)
    lw    \b, %lo(__psx_rt_present_display)(\a)
    lui   \a, %hi(__psx_rt_present_head)
    sw    $zero, %lo(__psx_rt_present_head)(\a)
    lui   \a, %hi(__psx_rt_pending_gp1)
    sw    \b, %lo(__psx_rt_pending_gp1)(\a)
    lui   \a, %hi(\kicks)
    lw    \b, %lo(\kicks)(\a)
    nop
    addiu \b, \b, 1
    sw    \b, %lo(\kicks)(\a)
.Lpsx_kick_end\@:
    .endm
    .section .text.psx_rt_exception
    .globl __psx_rt_exception_handler
__psx_rt_exception_handler:
    # Console stop-panel builds: an exception taken with the cache isolated (the isolate bit of SR) means the
    # fault is inside an instruction-cache flush, where this handler's loads and stores would
    # reach the isolated cache and not RAM (every fault there was silent). Clear the bit first
    # and record that it was set. Interrupts are masked for the whole flush, so only a fault can
    # arrive here with it set.
    .if {diag}
    mfc0  $26, $12
    lui   $27, {isc_hi}
    and   $27, $26, $27
    beqz  $27, 10f
    nop
    xor   $26, $26, $27
    mtc0  $26, $12
    nop
    nop
    lui   $26, %hi(__psx_diag_isc_hit)
    addiu $27, $zero, 1
    sw    $27, %lo(__psx_diag_isc_hit)($26)
10:
    .endif
    lui   $26, {io_hi}
    lw    $27, {i_stat}($26)
    lw    $26, {i_mask}($26)
    nop
    and   $27, $27, $26
    # $27 keeps the pending, enabled sources for the no-VBlank path below, so
    # nothing reads the two registers twice.
    andi  $26, $27, {vblank_mask}
    beqz  $26, 9f
    nop

    lui   $26, %hi(__psx_rt_vblank_count)
    lw    $27, %lo(__psx_rt_vblank_count)($26)
    nop
    addiu $27, $27, 1
    sw    $27, %lo(__psx_rt_vblank_count)($26)

    # The flip: apply the one queued GP1 word (the flip word,
    # __psx_rt_pending_gp1) exactly at the blank edge. Its writers are the
    # present queue's kick (the display word of a frame's last part) and the
    # thread (`crate::present`: a frame drawn through the GP0 port, a movie
    # frame, display enable), the latter only while it is 0. Zero means no
    # request; a display-start word is never zero. Then the kick below, so a
    # frame flipped here lets the next one start in the same pass.
    # Only apply once GPUSTAT bit 24 is set: the frame's work ends with
    # GP0(1Fh), which sets it when the GPU reaches it, i.e. when everything
    # before it has been drawn, and the game acknowledged the flag with
    # GP1(02h) when it kicked that work. Until then the word stays queued for
    # a later edge, so a flip never exposes a partial buffer and the CPU never
    # blocks on the GPU. Bit 28 is not a drawing-complete test: on silicon it
    # rises when the DMA has pushed the last packet, about one large
    # primitive before the drawing ends (hardware-tests v1.24 cases 219-226);
    # the v1.24 present probe flipped on bit 24 with 120 of 120 frames right.
    lui   $26, %hi(__psx_rt_pending_gp1)
    lw    $27, %lo(__psx_rt_pending_gp1)($26)
    nop
    beqz  $27, 8f
    nop
    # A display-start word (GP1 05h) is a flip and waits out the presentation cap;
    # any other word (display enable, say) is applied as before.
    srl   $26, $27, 24
    addiu $26, $26, -5
    bnez  $26, 21f
    nop
    lui   $26, %hi(__psx_rt_flip_hold)
    lw    $26, %lo(__psx_rt_flip_hold)($26)
    nop
    bnez  $26, 8f
    nop
21:
    lui   $26, {io_hi}
    lw    $26, {gp1}($26)
    nop
    srl   $26, $26, {gpustat_irq1_shift}
    andi  $26, $26, 1
    bnez  $26, 44f
    nop
    # Bit 24 is down for a queued word: leave through the slot (a load and a jump). The slot holds
    # `__psx_rt_flip_resume` (below: leave the word queued for the next edge) until the presenter
    # points it at `__psx_rt_flip_confirm`. Only the presenter queues a word, so a program that
    # never calls it never takes this branch and links none of the confirmation code.
    lui   $26, %hi(__psx_rt_flip_miss)
    lw    $27, %lo(__psx_rt_flip_miss)($26)
    nop
    jr    $27
    nop
    .globl __psx_rt_flip_apply
__psx_rt_flip_apply:
44:
    lui   $26, %hi(__psx_rt_pending_gp1)
    sw    $zero, %lo(__psx_rt_pending_gp1)($26)
    lui   $26, {io_hi}
    sw    $27, {gp1}($26)
    srl   $26, $27, 24
    addiu $26, $26, -5
    bnez  $26, 8f
    nop
    PSX_RT_FLIP_RECORD

    b     8f
    nop
    # The slot of the branch above. It starts as the resume point and is written by the presenter.
    .pushsection .data.psx_rt_flip_miss,"aw",@progbits
    .align 2
    .globl __psx_rt_flip_miss
__psx_rt_flip_miss:
    .word __psx_rt_flip_resume
    .popsection

    # The kick. A part that waits (for the flip above, or for channel 2) is
    # counted as a skipped edge, out of line (`7:` below the stray path). With
    # the slot empty this costs one load and falls through.
    .globl __psx_rt_flip_resume
__psx_rt_flip_resume:
8:
    PSX_RT_PRESENT_KICK $26, $27, __psx_rt_present_kick_count, 7f

2:
.Lpsx_vblank_ack:
    lui   $26, {io_hi}
    addiu $27, $zero, {ack_vblank}
    sw    $27, {i_stat}($26)

    # The presentation cap counts one edge off the hold and ages the last flip.
    lui   $26, %hi(__psx_rt_flip_hold)
    lw    $27, %lo(__psx_rt_flip_hold)($26)
    nop
    beqz  $27, 22f
    nop
    addiu $27, $27, -1
    sw    $27, %lo(__psx_rt_flip_hold)($26)
22:
    lui   $26, %hi(__psx_rt_flip_age)
    lw    $27, %lo(__psx_rt_flip_age)($26)
    nop
    addiu $27, $27, 1
    sw    $27, %lo(__psx_rt_flip_age)($26)

    # Console stop-panel watchdog (`diag`, feature `console-diag` only): save every
    # register, run the watch on its own stack, put everything back.
    .if {diag}
    lui   $26, %hi(.Lpsx_diag_ret)
    addiu $26, $26, %lo(.Lpsx_diag_ret)
    j     __psx_diag_vblank_tramp
    nop
.Lpsx_diag_ret:
    .endif

    # Registered VBlank hooks: one context save for all of them, in the
    # dispatcher. With none this is a load and a branch: the word is the
    # dispatcher's address once a hook is registered, else 0. The delay slot
    # stays empty: a load into $27 there would be followed by the `mfc0 $27`
    # at `1:`, two delayed writes to one register back to back. The
    # dispatcher serves VBlank alone from here; a source that is pending too
    # takes the exception again at once and goes the other way.
    lui   $26, %hi(__psx_rt_irq)
    lw    $27, %lo(__psx_rt_irq+12)($26)
    nop
    beqz  $27, 1f
    nop
    addiu $27, $zero, 1
    sw    $27, %lo(__psx_rt_irq)($26)
    lw    $27, %lo(__psx_rt_irq+12)($26)
    lui   $26, %hi(.Lpsx_disp_vb)
    jr    $27
    addiu $26, $26, %lo(.Lpsx_disp_vb)
.Lpsx_disp_vb:

1:
    mfc0  $27, $13
    nop
    andi  $27, $27, 0x007c
    beqz  $27, 2f
    nop

    # Preserve a compact unexpected-exception signature before deciding
    # whether this fault is recoverable. Immediate-abort panics compile to
    # BREAK, so Cause + EPC are the only reliable shipping diagnostics.
    lui   $26, %hi(__psx_rt_fault_cause)
    mfc0  $27, $13
    nop
    sw    $27, %lo(__psx_rt_fault_cause)($26)
    lui   $26, %hi(__psx_rt_fault_epc)
    mfc0  $27, $14
    nop
    sw    $27, %lo(__psx_rt_fault_epc)($26)
    lui   $26, %hi(__psx_rt_fault_badvaddr)
    mfc0  $27, $8
    nop
    sw    $27, %lo(__psx_rt_fault_badvaddr)($26)

    lui   $26, %hi(__psx_rt_fault_count)
    lw    $27, %lo(__psx_rt_fault_count)($26)
    nop
    addiu $27, $27, 1
    sw    $27, %lo(__psx_rt_fault_count)($26)

    # Never advance EPC for fatal instruction-side faults. BREAK (ExcCode 9,
    # 0x24) marks panic=immediate-abort; IBE (ExcCode 6, 0x18) cannot become
    # executable by skipping one word. For AdEL (ExcCode 4, 0x10), halt only
    # when BadVAddr == EPC, which identifies a misaligned instruction fetch;
    # retain the historical skip-and-count policy for data-side AdEL.
    mfc0  $27, $13
    nop
    andi  $27, $27, 0x007c
    addiu $26, $zero, 0x0024
    beq   $27, $26, 3f
    nop
    addiu $26, $zero, 0x0018
    beq   $27, $26, 3f
    nop
    addiu $26, $zero, 0x0010
    bne   $27, $26, 4f
    nop
    mfc0  $26, $8
    mfc0  $27, $14
    nop
    beq   $26, $27, 3f
    nop

    # Step over the faulting instruction: resume at EPC + 4. Not with
    # Cause.BD set: then it sat in the delay slot of the branch at EPC, and
    # EPC + 4 would re-run it as if the branch had fallen through. Resuming
    # correctly means evaluating that branch, which costs every game code
    # for a path only a bug reaches, so halt on it like a fatal fault, with
    # Cause, EPC and BadVAddr recorded. With the `strict-faults` feature
    # nothing is stepped over: every fault halts here. `fault_resume_pc`
    # below is the same decision in Rust, unit-tested on host.
4:
    .if {strict}
    b     3f
    nop
    .endif
    mfc0  $27, $13
    mfc0  $26, $14
    nop
    bltz  $27, 3f
    nop
    addiu $26, $26, 4
    jr    $26
    .word {rfe}

    # Interrupt return: EPC, or EPC + 4 when the word at EPC is a GTE
    # command (top seven bits 0100101). An interrupt taken on a GTE command
    # lets the command run and still leaves EPC on it, so returning to EPC
    # runs it a second time (hardware-tests v1.24 on silicon: case 0xC9,
    # 38 of 38 such interrupts ran an RTPS twice; with this step, case 0xCB,
    # 61 skips, none doubled or lost). This is psx-spx's fix and the Sony
    # kernel's. With Cause.BD set EPC holds the branch, never a GTE command,
    # so a GTE command in a delay slot is not stepped over and does run twice:
    # psx-spx's answer is to keep GTE commands out of delay slots, and
    # hazard-scan warns about any it finds. `interrupt_resume_pc`
    # below is the same decision in Rust, unit-tested on host.
2:
.Lpsx_rt_iret:
    mfc0  $26, $14
    nop
    lw    $27, 0($26)
    nop
    srl   $27, $27, {gte_prefix_shift}
    xori  $27, $27, {gte_prefix}
    bnez  $27, 5f
    nop
    lui   $27, %hi(__psx_rt_gte_skip_count)
    lw    $26, %lo(__psx_rt_gte_skip_count)($27)
    nop
    addiu $26, $26, 1
    sw    $26, %lo(__psx_rt_gte_skip_count)($27)
    mfc0  $26, $14
    nop
    addiu $26, $26, 4
5:
    jr    $26
    .word {rfe}
3:
    .if {diag}
    j     __psx_diag_fault_tramp
    nop
    .else
    j     {fatal}
    nop
    .endif

    # No VBlank pending. An interrupt (ExcCode 0) with an enabled source
    # pending here is one nothing in this handler owns, and returning without
    # acknowledging it re-enters at once, forever. Record it, acknowledge it
    # (writing a 0 to an I_STAT bit clears it, a 1 leaves it) and count it,
    # then go on to the common return. Not done when VBlank is pending too:
    # a game's own handler chains here for VBlank, and a source it services
    # itself must stay in I_STAT until it does. `stray_interrupt_sources`
    # below is the same decision in Rust, unit-tested on host.
9:
    mfc0  $26, $13
    nop
    andi  $26, $26, 0x007c
    bnez  $26, 1b
    nop
    # $27 is still I_STAT & I_MASK from the entry.
    # A source registered with the dispatcher: one context save, in `dispatch`,
    # then the common return. Anything else pending goes on being a stray (or
    # re-enters at once).
    # The dispatcher returns straight to the GTE-aware return (`2:`): the
    # cause was checked above. The `lui` in the delay slot is harmless on the
    # way to `60:`, which sets $26 first.
    lui   $26, %hi(__psx_rt_irq)
    lw    $26, %lo(__psx_rt_irq+4)($26)
    nop
    and   $26, $26, $27
    beqz  $26, 60f
    lui   $26, %hi(__psx_rt_irq)
    sw    $27, %lo(__psx_rt_irq)($26)
    lw    $26, %lo(__psx_rt_irq+8)($26)
    lui   $27, %hi(.Lpsx_rt_iret)
    addiu $27, $27, %lo(.Lpsx_rt_iret)
    jr    $26
    move  $26, $27
60:
    # A source a wrapper in front of this handler has claimed is not a stray
    # even though it is pending here: it arrived while another wrapper's handler
    # ran, or while the claimant's own handler held interrupts off, and the
    # claimant will take it as soon as this returns. Leave it pending.
    lui   $26, %hi(__psx_rt_claimed_irq)
    lw    $26, %lo(__psx_rt_claimed_irq)($26)
    nop
    nor   $26, $26, $zero
    and   $27, $27, $26
    beqz  $27, 1b
    nop
    lui   $26, %hi(__psx_rt_stray_irq_last)
    sw    $27, %lo(__psx_rt_stray_irq_last)($26)
    nor   $27, $27, $zero
    lui   $26, {io_hi}
    sw    $27, {i_stat}($26)
    lui   $26, %hi(__psx_rt_stray_irq_count)
    lw    $27, %lo(__psx_rt_stray_irq_count)($26)
    nop
    addiu $27, $27, 1
    b     1b
    sw    $27, %lo(__psx_rt_stray_irq_count)($26)
    # A published part waited at this edge: count it, then the VBlank path
    # goes on as if it had kicked.
7:
    lui   $26, %hi(__psx_rt_present_skip_count)
    lw    $27, %lo(__psx_rt_present_skip_count)($26)
    nop
    addiu $27, $27, 1
    b     .Lpsx_vblank_ack
    sw    $27, %lo(__psx_rt_present_skip_count)($26)

    # The thread's kick (`crate::present`): the handler's, with $8 and $9, as a
    # leaf routine that masks CPU interrupts around it (IEc cleared as
    # `psx_io::irq::disable_cpu_interrupts` does, SR put back as found), so
    # the handler's kick and this one never run at once. Clobbers $8-$10.
    # In its own section, so a program that never publishes a part does not
    # link it.
    .section .text.psx_rt_present_kick,"ax",@progbits
    .globl __psx_rt_present_kick
__psx_rt_present_kick:
    mfc0  $10, $12
    nop
    srl   $9, $10, 1
    sll   $9, $9, 1
    mtc0  $9, $12
    nop
    nop
    PSX_RT_PRESENT_KICK $8, $9, __psx_rt_present_thread_kick_count, 1f
1:
    mtc0  $10, $12
    jr    $31
    nop
    .set reorder
    "#,
    strict = const STRICT_FAULTS as u32,
    diag = const CONSOLE_DIAG as u32,
    fatal = sym psx_rt_fatal_fault,
    isc_hi = const crate::cache::ISOLATE_CACHE_BIT >> 16,
    // Every register the handler touches is in the I/O window, so one `lui`
    // of the window's high half reaches them all and the offsets are the low
    // halves (checked by the assertions below the block).
    io_hi = const memory::io::BASE >> 16,
    i_stat = const psx_hw::irq::I_STAT & 0xFFFF,
    i_mask = const psx_hw::irq::I_MASK & 0xFFFF,
    vblank_mask = const 1u32 << psx_hw::irq::source::VBLANK,
    ack_vblank = const !(1u32 << psx_hw::irq::source::VBLANK) as i32,
    gp1 = const gpu::GP1 & 0xFFFF,
    gpustat_irq1_shift = const gpu::GpuStat::IRQ1.bits().trailing_zeros(),
    ack_irq_hi = const gpu::gp1::ACK_IRQ >> 16,
    dma_dir_hi = const gpu::gp1::dma_direction(gpu::DmaDirection::CpuToGp0 as u32) >> 16,
    dma_dir_lo = const gpu::gp1::dma_direction(gpu::DmaDirection::CpuToGp0 as u32) & 0xFFFF,
    gpu_madr = const (dma::CHANNEL_BASE + dma::CHANNEL_STRIDE * dma::channel::GPU + dma::MADR) & 0xFFFF,
    gpu_bcr = const (dma::CHANNEL_BASE + dma::CHANNEL_STRIDE * dma::channel::GPU + dma::BCR) & 0xFFFF,
    gpu_chcr = const (dma::CHANNEL_BASE + dma::CHANNEL_STRIDE * dma::channel::GPU + dma::CHCR) & 0xFFFF,
    chcr_start_shift = const dma::CHCR_START.trailing_zeros(),
    chcr_hi = const dma::CHCR_LINKED_LIST_TO_DEVICE >> 16,
    chcr_lo = const dma::CHCR_LINKED_LIST_TO_DEVICE & 0xFFFF,
    dpcr = const dma::DPCR & 0xFFFF,
    gpu_dpcr_enable = const dma::dpcr_enable(dma::channel::GPU),
    rfe = const cop0::RFE,
    gte_prefix_shift = const gte::PREFIX_SHIFT,
    gte_prefix = const gte::COMMAND >> gte::PREFIX_SHIFT,
);
// The handler's confirmation of a queued flip whose GPUSTAT bit 24 is down (the handler's slot,
// `__psx_rt_flip_miss`, jumps here once the presenter has pointed it here). Its own object and
// section: only `crate::present` refers to it, so a program that never presents does not link it.
// Out of line, past all other text (`.psx_cold`, farther than a branch reaches, so jumps). Enters
// with nothing live; leaves for `__psx_rt_flip_apply` (flip, `$27` the queued word) or
// `__psx_rt_flip_resume` (leave it queued).
#[cfg(target_arch = "mips")]
core::arch::global_asm!(
    r#"
    .set noreorder
    # GPUSTAT bit 24 is down for a queued GP1 word. DMA 2 idle and GPUSTAT bits
    # 26 and 28 up, held on {confirm_reads} reads in a row (the test OpenBIOS's GPU_sync and
    # PSn00bSDK's DrawSync use; bit 26 can pulse up between the primitives of a
    # chain, and bit 28 idles early on silicon, so neither is enough alone), means
    # the GPU has nothing left to draw. What that decides depends on the mode
    # (`__psx_rt_flip_conv`, set by the thread: `crate::present`'s trust).
    # Signal mode (the start, and always on a PS1, where the signal arrives): only
    # a second edge in a row that sees it flips, so a frame whose drawing spans a
    # VBlank is never flipped early and a lost GP0(1Fh) costs one VBlank more. A
    # flip by this test is counted. Conventional mode (a target that does not
    # raise bit 24 on most frames: an FPGA PSX core, PCSX-ReARMed): the first edge
    # that sees it flips. The loop counter lives in `__psx_rt_flip_reads`.
    .pushsection .psx_cold.psx_rt_flip_confirm,"ax",@progbits
    .globl __psx_rt_flip_confirm
__psx_rt_flip_confirm:
    lui   $26, %hi(__psx_rt_flip_reads)
    addiu $27, $zero, {confirm_reads}
    sw    $27, %lo(__psx_rt_flip_reads)($26)
45:
    lui   $26, {io_hi}
    lw    $27, {gp1}($26)
    lui   $26, 0x1400
    and   $27, $27, $26
    bne   $27, $26, 47f
    nop
    lui   $26, {io_hi}
    lw    $27, {gpu_chcr}($26)
    nop
    srl   $27, $27, {chcr_start_shift}
    andi  $27, $27, 1
    bnez  $27, 47f
    nop
    lui   $26, %hi(__psx_rt_flip_reads)
    lw    $27, %lo(__psx_rt_flip_reads)($26)
    nop
    addiu $27, $27, -1
    bnez  $27, 45b
    sw    $27, %lo(__psx_rt_flip_reads)($26)
    lui   $26, %hi(__psx_rt_flip_conv)
    lw    $27, %lo(__psx_rt_flip_conv)($26)
    nop
    bnez  $27, 43f
    nop
    lui   $26, %hi(__psx_rt_vblank_count)
    lw    $27, %lo(__psx_rt_vblank_count)($26)
    lui   $26, %hi(__psx_rt_flip_quiet)
    lw    $26, %lo(__psx_rt_flip_quiet)($26)
    nop
    addiu $26, $26, 1
    beq   $26, $27, 43f
    nop
    lui   $26, %hi(__psx_rt_flip_quiet)
    j     __psx_rt_flip_resume
    sw    $27, %lo(__psx_rt_flip_quiet)($26)
43:
    lui   $26, %hi(__psx_rt_draw_done_fallbacks)
    lw    $27, %lo(__psx_rt_draw_done_fallbacks)($26)
    nop
    addiu $27, $27, 1
    sw    $27, %lo(__psx_rt_draw_done_fallbacks)($26)
    lui   $26, %hi(__psx_rt_pending_gp1)
    lw    $27, %lo(__psx_rt_pending_gp1)($26)
    nop
    j     __psx_rt_flip_apply
    nop
47:
    j     __psx_rt_flip_resume
    nop
    .popsection
    .set reorder
    "#,
    confirm_reads = const CONFIRM_READS,
    io_hi = const memory::io::BASE >> 16,
    gp1 = const gpu::GP1 & 0xFFFF,
    gpu_chcr = const (dma::CHANNEL_BASE + dma::CHANNEL_STRIDE * dma::channel::GPU + dma::CHCR) & 0xFFFF,
    chcr_start_shift = const dma::CHCR_START.trailing_zeros(),
);

/// Reads of GPUSTAT and channel 2's CHCR the confirmation holds the idle test over.
#[cfg(target_arch = "mips")]
const CONFIRM_READS: u32 = 64;

// The handler reaches every register through one `lui` of the I/O window's
// high half plus a signed 16-bit offset, and builds its GP1 and CHCR words
// from immediates; check each the way the template spells them.
#[cfg(target_arch = "mips")]
const _: () = {
    let window = memory::io::BASE >> 16;
    assert!(psx_hw::irq::I_STAT >> 16 == window && psx_hw::irq::I_MASK >> 16 == window);
    assert!(gpu::GP1 >> 16 == window && dma::DPCR >> 16 == window);
    let gpu_block = dma::CHANNEL_BASE + dma::CHANNEL_STRIDE * dma::channel::GPU;
    assert!(gpu_block >> 16 == window && (gpu_block + dma::CHCR) & 0xffff < 0x8000);
    // `lui` of a GP1 word with an empty low half.
    assert!(gpu::gp1::ACK_IRQ & 0xffff == 0);
    // `ori` takes an unsigned 16-bit immediate.
    assert!(dma::dpcr_enable(dma::channel::GPU) <= 0xffff);
};

/// True when psx-rt was built with the `console-diag` feature: the VBlank handler
/// runs the stall watch and a fatal fault shows the stop-panel (see `diag`).
pub const CONSOLE_DIAG: bool = cfg!(feature = "console-diag");

/// Parts the present queue has kicked, by the handler and by the thread.
#[cfg(all(feature = "console-diag", target_arch = "mips"))]
pub(crate) fn present_kick_count() -> u32 {
    crate::present::stats().kick_count
}

/// Present-queue edges on which a published part had to wait.
#[cfg(all(feature = "console-diag", target_arch = "mips"))]
pub(crate) fn present_skip_count() -> u32 {
    crate::present::stats().skip_count
}

/// Always true: every build of psx-rt has the present queue ([`crate::present`]).
#[deprecated(note = "always true; the present queue is part of every build")]
pub const PRESENT_QUEUE: bool = true;

// The words the present queue shares between the thread and the VBlank handler.
// Each is one aligned word, so a load or store of it never tears; the thread
// never reads one, decides and writes it back with interrupts on unless the
// rule below makes the handler unable to change it in between. The protocol,
// and why a VBlank between any two thread instructions is harmless, is in
// `crate::present` ("Interrupt safety"); `present::model` is the same machine
// in Rust, tested against every interleaving.

/// The slot: the head of a published part not yet kicked, 0 when empty.
/// The thread writes it from 0 to a head (only the thread fills it, so it
/// stays 0 between the thread's check and its store); the kick writes it back
/// to 0, in the handler or on the thread with interrupts masked.
#[no_mangle]
pub(crate) static mut __psx_rt_present_head: u32 = 0;

/// The display word of the part in the slot: the GP1(05h) word that shows the
/// frame when the part is its last, 0 for a part that is not. Written by the
/// thread only while the slot is empty (the kick reads it only after it reads a
/// head), before the head; read by the kick, which moves it to the flip word.
#[no_mangle]
pub(crate) static mut __psx_rt_present_display: u32 = 0;

/// Parts the handler has kicked.
#[no_mangle]
pub(crate) static mut __psx_rt_present_kick_count: u32 = 0;

/// Parts the thread has kicked (always with interrupts masked).
#[no_mangle]
pub(crate) static mut __psx_rt_present_thread_kick_count: u32 = 0;

/// Edges on which a published part waited for the flip before it or for
/// DMA channel 2.
#[no_mangle]
pub(crate) static mut __psx_rt_present_skip_count: u32 = 0;

/// True when psx-rt was built with the `strict-faults` feature: the
/// exception handler halts on every fault instead of stepping over the
/// faulting instruction (see [`fault_resume_pc`]).
pub const STRICT_FAULTS: bool = cfg!(feature = "strict-faults");

/// Monotonic VBlank IRQ count.
#[no_mangle]
static mut __psx_rt_vblank_count: u32 = 0;

/// The presentation cap every program starts with: a flip at most every second
/// VBlank, 30 fps NTSC and 25 PAL (`psx_tick::PresentCap::HZ30`).
pub const DEFAULT_MIN_FLIP_VBLANKS: u32 = 2;

/// Buckets of the flip-interval histogram: flips 0 to 6 VBlanks after the
/// previous one, and the last bucket for 7 or more
/// (`psx_tick::FLIP_HISTOGRAM_BUCKETS`).
pub const FLIP_HISTOGRAM_BUCKETS: usize = 8;

/// The presentation cap: fewest VBlanks between two display flips
/// (`psx_tick::PresentCap`). 2 is 30 fps; 1 is the explicit opt-out.
#[no_mangle]
static mut __psx_rt_flip_min: u32 = DEFAULT_MIN_FLIP_VBLANKS;

/// VBlank edges a flip stays held back, set to the cap when a flip is applied
/// and counted down once per edge by the handler. A flip is applied only at 0.
#[no_mangle]
static mut __psx_rt_flip_hold: u32 = 0;

/// VBlank edges since the last applied flip, for the interval histogram. Starts
/// at the last bucket so the first flip is not counted as a fast one.
#[no_mangle]
static mut __psx_rt_flip_age: u32 = FLIP_AGE_UNKNOWN;

/// Flips by VBlanks since the previous one (see `psx_tick::FlipHistogram`).
#[no_mangle]
static mut __psx_rt_flip_hist: [u32; FLIP_HISTOGRAM_BUCKETS] = [0; FLIP_HISTOGRAM_BUCKETS];

/// The age of a flip with no predecessor: lands in the last histogram bucket.
const FLIP_AGE_UNKNOWN: u32 = FLIP_HISTOGRAM_BUCKETS as u32 - 1;

/// Count of exceptions that were NOT interrupts: bus errors, address
/// errors, reserved instructions.
///
/// The handler used to return straight to EPC for these, which
/// re-executes the faulting instruction and loops forever: a silent
/// freeze with no diagnostic, indistinguishable from a hung spin. It now
/// steps over the faulting instruction and counts it here, so a bad
/// access costs one wrong value instead of the whole program, and the
/// count says it happened. Fatal instruction-side faults are deliberately
/// different: BREAK is the shipping representation of
/// `panic=immediate-abort`, while IBE and instruction-side AdEL cannot be
/// repaired by skipping one word. The handler records Cause/EPC and halts for
/// all three instead of entering unreachable or non-executable code. It also
/// halts on any fault in a branch delay slot, where skipping one word would
/// drop the branch (see [`fault_resume_pc`]).
///
/// Stepping over hides bugs: a misaligned store that is skipped leaves the
/// program running on a wrong value, and only this count says so (one such
/// store in WipEout drew wrong geometry in one build and, landing in a delay
/// slot, hung another). Build development and test discs with the
/// `strict-faults` feature to halt on the first fault instead.
#[no_mangle]
static mut __psx_rt_fault_count: u32 = 0;

/// Interrupts the handler returned from at EPC + 4 because the word at EPC
/// was a GTE command (see [`interrupt_resume_pc`]).
#[no_mangle]
static mut __psx_rt_gte_skip_count: u32 = 0;

/// Raw COP0 Cause captured for the latest unexpected exception.
#[no_mangle]
static mut __psx_rt_fault_cause: u32 = 0;

/// COP0 EPC captured for the latest unexpected exception.
#[no_mangle]
static mut __psx_rt_fault_epc: u32 = 0;

/// COP0 BadVAddr captured for the latest unexpected exception. Only
/// meaningful for an address error; other faults leave a stale value in the
/// register.
#[no_mangle]
static mut __psx_rt_fault_badvaddr: u32 = 0;

/// Address of the program's fatal-fault hook, 0 for none. See [`set_fatal_hook`].
#[no_mangle]
static mut __psx_rt_fatal_hook: u32 = 0;

/// Register `hook` to run, with `(Cause, EPC, BadVAddr)`, when the exception handler halts on a
/// fault it cannot resume from (BREAK, which is what `panic=immediate-abort` and a failed
/// allocation compile to, an instruction bus error, a misaligned fetch). The hook runs inside the
/// handler with interrupts off, on the interrupted stack; it should print a line and return, and
/// the handler then spins as it always did. Without a hook the halt is silent.
pub fn set_fatal_hook(hook: extern "C" fn(u32, u32, u32)) {
    // SAFETY: one aligned word store, read only by the handler's halt path.
    unsafe { core::ptr::write_volatile(&raw mut __psx_rt_fatal_hook, hook as usize as u32) };
}

/// The handler's halt: run the registered hook, then spin.
#[cfg(target_arch = "mips")]
#[no_mangle]
#[inline(never)]
extern "C" fn psx_rt_fatal_fault() -> ! {
    // SAFETY: the statics are written only by the handler before it jumps here, and the hook word
    // only by `set_fatal_hook` with a function of this signature.
    unsafe {
        let hook = core::ptr::read_volatile(&raw const __psx_rt_fatal_hook);
        if hook != 0 {
            let hook: extern "C" fn(u32, u32, u32) = core::mem::transmute(hook as usize);
            hook(
                core::ptr::read_volatile(&raw const __psx_rt_fault_cause),
                core::ptr::read_volatile(&raw const __psx_rt_fault_epc),
                core::ptr::read_volatile(&raw const __psx_rt_fault_badvaddr),
            );
        }
    }
    loop {
        core::hint::spin_loop();
    }
}

/// The flip word: one GP1 word the VBlank handler writes to the GPU at the
/// first blank edge on which GPUSTAT bit 24 is set (a GP1(05h) word also
/// waits out the cap's hold), then clears. Zero = empty. Written nonzero by
/// the present queue's kick (the display word of a frame's last part) and by
/// the thread only while it is 0 (`crate::present`): neither the kick nor the
/// flip writes a nonzero value over another. Cleared by the handler's flip and
/// by `crate::present::cancel_flip`.
#[no_mangle]
pub(crate) static mut __psx_rt_pending_gp1: u32 = 0;

/// The VBlank count of the last edge at which the signal-mode timeout saw the GPU idle with
/// bit 24 down (the timeout fires on the next edge). Handler scratch, in `.data`.
#[cfg_attr(target_arch = "mips", link_section = ".data.psx_rt_flip_quiet")]
#[no_mangle]
static mut __psx_rt_flip_quiet: u32 = 0;

/// The conventional-mode confirmation loop's counter (the reads left before it fires).
/// Handler scratch, in `.data`.
#[cfg_attr(target_arch = "mips", link_section = ".data.psx_rt_flip_reads")]
#[no_mangle]
static mut __psx_rt_flip_reads: u32 = 0;

/// The presenter's mode (see `crate::present`'s trust): 0 = signal mode, where the draw-done
/// timeout needs two idle edges in a row, nonzero = conventional mode, where the first idle edge
/// flips. Written by the thread, read by the handler. In `.data`.
#[cfg_attr(target_arch = "mips", link_section = ".data.psx_rt_flip_conv")]
#[no_mangle]
pub(crate) static mut __psx_rt_flip_conv: u32 = 0;

/// Whether the presenter has stopped waiting for GPUSTAT bit 24 (see `crate::present`):
/// `true` in conventional mode. Stays `false` for the life of a program on a PS1.
#[must_use]
pub fn flip_signal_distrusted() -> bool {
    // SAFETY: a volatile aligned read of a word only the thread writes.
    unsafe { core::ptr::addr_of!(__psx_rt_flip_conv).read_volatile() != 0 }
}

/// Times the VBlank handler acted on a frame without seeing GPUSTAT bit 24:
/// DMA 2 idle and GPUSTAT bits 26 and 28 up on a run of reads at one edge, with a
/// queued flip waiting. A GPU that raises bit 24 for every
/// closing GP0(1Fh) (a PS1) leaves it at 0; an FPGA PSX core that loses some of
/// them counts them here.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".data.psx_rt_draw_done_fallbacks"
)]
#[no_mangle]
static mut __psx_rt_draw_done_fallbacks: u32 = 0;

/// How many frames the VBlank handler released without GPUSTAT bit 24 (see
/// `__psx_rt_draw_done_fallbacks`). Stays 0 on a PS1.
#[must_use]
pub fn draw_done_fallback_count() -> u32 {
    // SAFETY: a volatile aligned read of a counter only the handler writes.
    unsafe { core::ptr::addr_of!(__psx_rt_draw_done_fallbacks).read_volatile() }
}

/// Interrupts other than VBlank the handler acknowledged because nothing
/// owned them (see [`stray_interrupt_sources`]).
#[no_mangle]
static mut __psx_rt_stray_irq_count: u32 = 0;

/// The `I_STAT & I_MASK` sources of the latest stray interrupt.
#[no_mangle]
static mut __psx_rt_stray_irq_last: u32 = 0;

/// Sources that wrappers in front of this handler own (see
/// [`claim_interrupt_sources`]): never acknowledged as strays.
#[no_mangle]
static mut __psx_rt_claimed_irq: u32 = 0;

/// Declare that a handler in front of psx-rt's owns the `I_STAT` sources in
/// `bits` (a mask of [`psx_hw::irq::source`] positions).
///
/// psx-rt's handler acknowledges an enabled source that is pending when no
/// VBlank is, because nothing it knows owns it. A wrapper chained in front
/// (psx-cdstream's for the CD controller) does own its sources, but an interrupt can arrive
/// while another wrapper's handler runs, or while its own runs with interrupts
/// off, and so reach psx-rt's handler pending, where the acknowledge loses it:
/// a CD sector, a pad byte. A claimed source is left pending, and the exception
/// is taken again at once, into the owner. Call from foreground code when the
/// wrapper is installed; [`release_interrupt_sources`] undoes it.
pub fn claim_interrupt_sources(bits: u32) {
    // The CD wrapper's engine opens and closes its source, and so claims and
    // releases it, from its interrupt handler too; with interrupts on, that
    // could land between this read and write and be overwritten.
    psx_io::irq::without_interrupts(|| {
        // SAFETY: the read-modify-write runs with CPU interrupts off, so no
        // handler writes the word meanwhile; the exception handler only reads
        // it, and an aligned word store cannot tear.
        unsafe {
            let claimed = core::ptr::read_volatile(&raw const __psx_rt_claimed_irq);
            core::ptr::write_volatile(&raw mut __psx_rt_claimed_irq, claimed | bits);
        }
    });
}

/// Undo [`claim_interrupt_sources`] for `bits`.
pub fn release_interrupt_sources(bits: u32) {
    psx_io::irq::without_interrupts(|| {
        // SAFETY: as in `claim_interrupt_sources`.
        unsafe {
            let claimed = core::ptr::read_volatile(&raw const __psx_rt_claimed_irq);
            core::ptr::write_volatile(&raw mut __psx_rt_claimed_irq, claimed & !bits);
        }
    });
}

/// The sources currently claimed.
pub fn claimed_interrupt_sources() -> u32 {
    // SAFETY: a volatile aligned read.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_claimed_irq) }
}

/// Stray interrupts acknowledged so far. psx-rt's handler owns VBlank only;
/// any other source enabled in `I_MASK` that fires while no VBlank is
/// pending, and that no handler in front of this one claimed, is
/// acknowledged and counted here instead of re-entering forever. Non-zero
/// means something enabled a source nothing services.
#[inline]
pub fn stray_interrupt_count() -> u32 {
    // SAFETY: a volatile aligned u32 read through a raw pointer, so no reference is formed. Only
    // the asm exception handler writes it, and an aligned word load cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_stray_irq_count) }
}

/// The `I_STAT & I_MASK` bits of the latest stray interrupt
/// ([`stray_interrupt_count`]); zero before the first.
#[inline]
pub fn last_stray_interrupt_sources() -> u32 {
    // SAFETY: a volatile aligned u32 read through a raw pointer, so no reference is formed. Only
    // the asm exception handler writes it, and an aligned word load cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_stray_irq_last) }
}

/// The sources psx-rt's handler acknowledges as strays for one entry, given
/// `I_STAT`, `I_MASK` and COP0 Cause; zero when it leaves them alone.
///
/// It acts only on an interrupt (Cause.ExcCode 0) with no VBlank pending: a
/// pending VBlank means a game's own handler may have chained here with a
/// source of its own still waiting for it, which must stay in `I_STAT`. The
/// handler's assembly makes exactly this decision.
pub const fn stray_interrupt_sources(status: u32, mask: u32, cause: u32) -> u32 {
    stray_unclaimed(status, mask, cause, 0)
}

/// [`stray_interrupt_sources`] with the sources wrappers have claimed
/// ([`claim_interrupt_sources`]) left out.
pub const fn stray_unclaimed(status: u32, mask: u32, cause: u32, claimed: u32) -> u32 {
    let pending = status & mask & !claimed;
    let is_interrupt = (cause >> 2) & 0x1f == 0;
    if is_interrupt && pending & (1 << psx_hw::irq::source::VBLANK) == 0 {
        pending
    } else {
        0
    }
}

/// Set once [`install_vblank_counter`] has run, so [`wait_vblank`] can
/// install lazily without resetting a counter the game is already using.
#[cfg(target_arch = "mips")]
static mut INSTALLED: bool = false;

/// The first word of the exception vector as `_start` found it, before any
/// game code ran: the BIOS's own, or whatever a previous program left.
#[cfg(target_arch = "mips")]
static mut BOOT_VECTOR_WORD: u32 = 0;

/// Set once `_start` has stored [`BOOT_VECTOR_WORD`].
#[cfg(target_arch = "mips")]
static mut BOOT_VECTOR_RECORDED: bool = false;

/// Remember the vector word as the program found it. Called once from
/// `_start`, after `.bss` is zeroed and before `main`.
#[cfg(target_arch = "mips")]
pub(crate) fn record_boot_vector() {
    // SAFETY: two private statics written once at boot, before `main` and before any code that
    // reads them runs; volatile aligned stores through raw pointers.
    unsafe {
        core::ptr::write_volatile(&raw mut BOOT_VECTOR_WORD, vector_word());
        core::ptr::write_volatile(&raw mut BOOT_VECTOR_RECORDED, true);
    }
}

/// Whether [`wait_vblank`] may install psx-rt's handler on first use.
///
/// It may when the vector still holds what the program booted with (nobody
/// has taken it) or already jumps to psx-rt's handler. A different word
/// means the game put its own handler there (hk-psx and cs-psx wrap psx-rt's
/// to service CD interrupts), and a safe wait must not overwrite it. An
/// entry that never recorded the boot word keeps the old rule: install.
#[cfg(any(target_arch = "mips", test))]
const fn may_install_lazily(boot_word: Option<u32>, vector: u32, handler_jump: u32) -> bool {
    match boot_word {
        None => true,
        Some(boot) => vector == boot || vector == handler_jump,
    }
}

#[cfg(target_arch = "mips")]
extern "C" {
    fn __psx_rt_exception_handler();
}

/// Install and enable the VBlank counter interrupt path.
///
/// This writes a branch into the MIPS general exception vector,
/// enables the VBlank source in `I_MASK`, and sets the COP0 interrupt
/// enable bits used by the R3000A. The operation is idempotent for
/// the current runtime: reinstalling simply resets the software
/// counter and refreshes the vector.
///
/// The handler owns VBlank only. Another source enabled in `I_MASK` that
/// fires while no VBlank is pending is acknowledged and counted
/// ([`stray_interrupt_count`]) rather than re-entering forever, so a source a
/// game needs must be serviced by the game's own handler ahead of this one
/// (which then chains here), not left to this handler.
#[cfg(target_arch = "mips")]
// Out of line: boot and level-load code, and a game that calls it from several
// places (VoXide: three) carried a copy at each.
#[inline(never)]
pub fn install_vblank_counter() {
    const EXCEPTION_VECTOR: *mut u32 = 0x8000_0080 as *mut u32;
    const J_OPCODE: u32 = 0x0800_0000;

    // SAFETY: 0x8000_0080 is the R3000 general exception vector in KSEG0 kernel RAM, two aligned
    // words written here as `j handler` plus a nop delay slot, then the I-cache is flushed so the
    // CPU fetches them. The counter and INSTALLED are psx-rt-private statics written through raw
    // pointers, so no reference aliases them. `enable_cpu_interrupts` runs only after the vector
    // points at psx-rt's handler. Assumes nothing still depends on the vector this replaces (a game
    // wrapper installed earlier is overwritten).
    unsafe {
        let handler = __psx_rt_exception_handler as *const () as usize as u32;
        core::ptr::write_volatile(EXCEPTION_VECTOR, J_OPCODE | ((handler >> 2) & 0x03ff_ffff));
        core::ptr::write_volatile(EXCEPTION_VECTOR.add(1), 0);
        crate::cache::flush_instruction_cache();

        // Whatever wrapper was in front of the old handler is gone: a wrapper
        // that kept its own record of being installed can tell by the epoch,
        // and no source is claimed any more.
        core::ptr::write_volatile(
            &raw mut VECTOR_EPOCH,
            core::ptr::read_volatile(&raw const VECTOR_EPOCH).wrapping_add(1),
        );
        core::ptr::write_volatile(&raw mut __psx_rt_claimed_irq, 0);

        core::ptr::write_volatile(&raw mut __psx_rt_vblank_count, 0);
        core::ptr::write_volatile(&raw mut __psx_rt_flip_hold, 0);
        core::ptr::write_volatile(&raw mut __psx_rt_flip_age, FLIP_AGE_UNKNOWN);
        // The cap itself stays as the program set it. Direct flips (`DoubleBuffer::swap`) wait
        // on it through this pacer.
        psx_io::gpu::set_flip_pacer(Some(pace_direct_flip));
        irq::acknowledge(1 << psx_hw::irq::source::VBLANK);
        // This handler services VBlank only. After a BIOS disc boot, do not
        // preserve CD-ROM/DMA/etc. bits the BIOS may have left enabled; keep
        // only a source that is open and has a dispatcher handler (its owner
        // opened it, and the registration outlives this reinstall).
        irq::set_mask(
            1 << psx_hw::irq::source::VBLANK
                | (irq::mask() & crate::dispatch::registered_sources()),
        );
        enable_cpu_interrupts();
        core::ptr::write_volatile(&raw mut INSTALLED, true);
    }
}

/// Install and enable the VBlank counter interrupt path.
#[cfg(not(target_arch = "mips"))]
pub fn install_vblank_counter() {}

/// How many times [`install_vblank_counter`] has put psx-rt's handler in the
/// vector. That drops every wrapper chained in front of it, so a wrapper
/// (psx-cdstream's) that remembers installing itself is
/// still in the chain only while this reads what it read then.
#[cfg(target_arch = "mips")]
static mut VECTOR_EPOCH: u32 = 0;

/// See [`VECTOR_EPOCH`]; zero off-target.
pub fn vector_epoch() -> u32 {
    #[cfg(target_arch = "mips")]
    // SAFETY: a volatile aligned read of a word only this module writes.
    unsafe {
        core::ptr::read_volatile(&raw const VECTOR_EPOCH)
    }
    #[cfg(not(target_arch = "mips"))]
    0
}

/// Unexpected exceptions survived so far. Non-zero means some access
/// faulted and was stepped over; the value it read or wrote is garbage.
#[inline]
pub fn fault_count() -> u32 {
    // SAFETY: a volatile aligned u32 read through a raw pointer, so no reference is formed. Only
    // the asm exception handler writes it, and an aligned word load cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_fault_count) }
}

/// Interrupts that landed on a GTE command, whose return the handler moved
/// to EPC + 4 so the command did not run twice.
#[inline]
pub fn gte_skip_count() -> u32 {
    // SAFETY: a volatile aligned u32 read through a raw pointer, so no reference is formed. Only
    // the asm exception handler writes it, and an aligned word load cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_gte_skip_count) }
}

/// True when `word` is a GTE command (a COP2 `cofun`: opcode 0x12 with bit
/// 25 set, so the top seven bits are `0100101`). psx-spx's test is
/// `(word & 0xFE00_0000) == 0x4A00_0000`. GTE register moves (`mfc2`,
/// `mtc2`, `cfc2`, `ctc2`), `lwc2`/`swc2` and the `bc2` branches are not
/// commands: an interrupt on them is taken before they run.
#[inline]
pub const fn is_gte_command(word: u32) -> bool {
    psx_hw::gte::is_command(word)
}

/// Where psx-rt's exception handler resumes after an interrupt: `epc`, or
/// `epc + 4` when `word_at_epc` is a GTE command.
///
/// On silicon an interrupt taken on a GTE command lets the command run and
/// still reports EPC at it, so resuming at EPC runs it twice
/// (hardware-tests v1.24, case 0xC9: 38 of 38; with this rule, case 0xCB:
/// 61 skips, none doubled or lost). The handler's assembly makes exactly
/// this decision.
///
/// With Cause.BD set, EPC is the branch whose delay slot was interrupted,
/// so `word_at_epc` is a branch and the result is `epc`: the branch and a
/// GTE command in its delay slot both run again. psx-spx documents that
/// the fix cannot cover delay slots; keep GTE commands out of them
/// (`hazard-scan` warns about any in an image).
#[inline]
pub const fn interrupt_resume_pc(epc: u32, word_at_epc: u32) -> u32 {
    if is_gte_command(word_at_epc) {
        epc.wrapping_add(4)
    } else {
        epc
    }
}

/// Where psx-rt's exception handler resumes after a fault (any exception
/// but an interrupt), or `None` where it halts. `badvaddr` is COP0
/// BadVAddr.
///
/// BREAK (the shipping form of `panic=immediate-abort`), an instruction bus
/// error and a misaligned instruction fetch (AdEL with BadVAddr == EPC)
/// halt. So does any fault with [`psx_hw::cop0::CAUSE_BD`] set: the faulting instruction
/// sat in the delay slot of the branch at EPC, which has already run, so
/// `epc + 4` would run the faulting instruction again as if the branch had
/// fallen through, and resuming where the branch goes would take decoding
/// it, handler code every game carries for a path only a bug reaches.
/// Every other fault is stepped over (`epc + 4`) and counted, unless
/// [`STRICT_FAULTS`] is set, in which case every fault halts. The
/// handler's assembly makes exactly this decision; before halting it
/// records Cause, EPC and BadVAddr ([`fault_cause`], [`fault_pc`],
/// [`fault_bad_address`]).
pub const fn fault_resume_pc(cause: u32, epc: u32, badvaddr: u32) -> Option<u32> {
    resume_after_fault(STRICT_FAULTS, cause, epc, badvaddr)
}

/// [`fault_resume_pc`] for either policy, so host tests cover both.
const fn resume_after_fault(strict: bool, cause: u32, epc: u32, badvaddr: u32) -> Option<u32> {
    if strict {
        return None;
    }
    match (cause >> 2) & 0x1f {
        // Break, IBE
        9 | 6 => return None,
        // AdEL on the fetch itself
        4 if badvaddr == epc => return None,
        _ => {}
    }
    if cause & psx_hw::cop0::CAUSE_BD != 0 {
        None
    } else {
        Some(epc.wrapping_add(4))
    }
}

/// COP0 BadVAddr captured for the latest unexpected exception.
#[inline]
#[doc(alias = "BadVAddr")]
pub fn fault_bad_address() -> u32 {
    // SAFETY: a volatile aligned u32 read through a raw pointer, so no reference is formed. Only
    // the asm exception handler writes it, and an aligned word load cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_fault_badvaddr) }
}

/// Raw COP0 Cause captured for the latest unexpected exception.
#[inline]
pub fn fault_cause() -> u32 {
    // SAFETY: a volatile aligned u32 read through a raw pointer, so no reference is formed. Only
    // the asm exception handler writes it, and an aligned word load cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_fault_cause) }
}

/// COP0 EPC captured for the latest unexpected exception.
#[inline]
#[doc(alias = "EPC")]
pub fn fault_pc() -> u32 {
    // SAFETY: a volatile aligned u32 read through a raw pointer, so no reference is formed. Only
    // the asm exception handler writes it, and an aligned word load cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_fault_epc) }
}

/// Set the presentation cap: the fewest VBlanks between two display flips (0 is
/// treated as 1). The cap's one home is [`crate::present::set_cap`].
#[deprecated(note = "use `psx_rt::present::set_cap`")]
pub fn set_min_flip_vblanks(vblanks: u8) {
    crate::present::set_cap(psx_tick::PresentCap::every_vblanks(vblanks));
}

/// The presentation cap in force, in VBlanks.
#[deprecated(note = "use `psx_rt::present::cap`")]
#[must_use]
pub fn min_flip_vblanks() -> u8 {
    crate::present::cap().min_vblanks()
}

/// Store the cap the handler arms its hold with (`crate::present::set_cap`).
pub(crate) fn write_flip_min(vblanks: u8) {
    // SAFETY: an aligned volatile word store; the handler only reads it and the cap is a plain
    // value, so no ordering with the handler matters.
    unsafe { core::ptr::write_volatile(&raw mut __psx_rt_flip_min, u32::from(vblanks.max(1))) }
}

/// The cap the handler arms its hold with.
pub(crate) fn read_flip_min() -> u8 {
    // SAFETY: an aligned volatile word load of a value only `write_flip_min` writes.
    let min = unsafe { core::ptr::read_volatile(&raw const __psx_rt_flip_min) };
    min.min(u32::from(u8::MAX)) as u8
}

/// How many flips came 0, 1, 2 ... VBlanks after the one before, since boot or
/// [`reset_flip_histogram`]. With the cap on, no flip is counted below its
/// VBlanks (`psx_tick::FlipHistogram::from_buckets(flip_histogram())
/// .below(min_flip_vblanks()) == 0`); the first flip after a reset has no
/// predecessor and counts in the last bucket.
#[must_use]
pub fn flip_histogram() -> [u32; FLIP_HISTOGRAM_BUCKETS] {
    let mut histogram = [0u32; FLIP_HISTOGRAM_BUCKETS];
    let mut bucket = 0;
    while bucket < FLIP_HISTOGRAM_BUCKETS {
        // SAFETY: an aligned volatile word load of a counter only the handler and
        // `reset_flip_histogram` write; a torn view across buckets is harmless for a count.
        histogram[bucket] = unsafe {
            core::ptr::read_volatile((&raw const __psx_rt_flip_hist).cast::<u32>().add(bucket))
        };
        bucket += 1;
    }
    histogram
}

/// Zero the flip histogram and forget the last flip, so the next one is the
/// first of a new count. Call it at the start of a measured stretch.
pub fn reset_flip_histogram() {
    psx_io::irq::without_interrupts(|| {
        // SAFETY: with CPU interrupts masked the handler cannot run, so these volatile stores
        // are the only accesses.
        unsafe {
            let mut bucket = 0;
            while bucket < FLIP_HISTOGRAM_BUCKETS {
                core::ptr::write_volatile(
                    (&raw mut __psx_rt_flip_hist).cast::<u32>().add(bucket),
                    0,
                );
                bucket += 1;
            }
            core::ptr::write_volatile(&raw mut __psx_rt_flip_age, FLIP_AGE_UNKNOWN);
        }
    });
}

/// Whether CPU interrupts are enabled (COP0 SR.IEc).
#[cfg(target_arch = "mips")]
fn cpu_interrupts_enabled() -> bool {
    let sr: u32;
    // SAFETY: reads COP0 SR into $8 (the output); the nop covers MFC0's load delay. No memory or
    // other register is touched.
    unsafe { core::arch::asm!("mfc0 $8, $12", "nop", lateout("$8") sr) };
    sr & 1 != 0
}

/// The wait in front of a direct display flip (`Gpu::set_display_start`): until
/// the handler has counted the cap's VBlanks off since the last flip, then count
/// this flip like the handler counts a queued one.
///
/// Skipped without the counter running or with interrupts masked, where nothing
/// would ever release it; bounded either way ([`crate::wait::SPIN_LIMIT`]).
#[cfg(target_arch = "mips")]
fn pace_direct_flip() {
    // SAFETY: an aligned volatile word load of a static only `set_min_flip_vblanks` writes.
    let min = unsafe { core::ptr::read_volatile(&raw const __psx_rt_flip_min) };
    // SAFETY: an aligned volatile byte load of a flag only `install_vblank_counter` writes.
    let running = unsafe { core::ptr::read_volatile(&raw const INSTALLED) };
    if min > 1 && running && cpu_interrupts_enabled() {
        crate::wait::wait_while(
            // SAFETY: an aligned volatile word load; the handler is the only writer.
            || unsafe { core::ptr::read_volatile(&raw const __psx_rt_flip_hold) } != 0,
            || false,
            || {},
            crate::wait::SPIN_LIMIT,
        );
    }
    // SAFETY: with CPU interrupts masked the handler cannot run, so these aligned volatile
    // accesses to its statics are the only ones, and the histogram index is clamped in range.
    psx_io::irq::without_interrupts(|| unsafe {
        let age = core::ptr::read_volatile(&raw const __psx_rt_flip_age);
        let bucket = (age as usize).min(FLIP_HISTOGRAM_BUCKETS - 1);
        let slot = (&raw mut __psx_rt_flip_hist).cast::<u32>().add(bucket);
        core::ptr::write_volatile(slot, core::ptr::read_volatile(slot).wrapping_add(1));
        core::ptr::write_volatile(&raw mut __psx_rt_flip_age, 0);
        core::ptr::write_volatile(&raw mut __psx_rt_flip_hold, min);
    });
}

/// Current monotonic VBlank count.
#[inline]
#[doc(alias = "VSync")]
pub fn vblank_count() -> u32 {
    // SAFETY: a volatile aligned u32 read through a raw pointer, so no reference is formed. The
    // asm handler and `install_vblank_counter` are the only writers, and an aligned word load
    // cannot tear.
    unsafe { core::ptr::read_volatile(&raw const __psx_rt_vblank_count) }
}

/// Queue one GP1 word for the VBlank handler to apply at a blank edge,
/// overwriting any unapplied word. The flip word's one writer is now
/// `psx_rt::present`: [`crate::present::Presenter::present_drawn`] for a frame
/// drawn through the GP0 port, [`crate::present::show`] for a buffer filled
/// another way, [`crate::present::set_display_enabled`] for display enable.
/// Mixing this with them can overwrite a frame's display word.
#[deprecated(
    note = "use `psx_rt::present` (`Presenter::present_drawn`, `show`, `set_display_enabled`)"
)]
#[inline]
#[doc(alias = "GP1")]
pub fn queue_display_control_at_vblank(word: u32) {
    #[cfg(target_arch = "mips")]
    // SAFETY: a volatile aligned u32 store through a raw pointer, so no reference is formed; an
    // aligned word store cannot tear.
    unsafe {
        core::ptr::write_volatile(&raw mut __psx_rt_pending_gp1, word)
    }
    #[cfg(not(target_arch = "mips"))]
    let _ = word;
}

/// True while a queued GP1 word has not yet been applied by the VBlank handler.
#[deprecated(note = "use `psx_rt::present::is_flip_pending`")]
#[inline]
#[must_use]
#[doc(alias = "GP1")]
pub fn is_display_control_queued() -> bool {
    crate::present::is_flip_pending()
}

/// Empty the queue and hand back the word the handler has not applied (0 when
/// nothing was queued).
#[deprecated(note = "use `psx_rt::present::cancel_flip`")]
#[inline]
#[doc(alias = "GP1")]
pub fn take_queued_display_control() -> u32 {
    crate::present::cancel_flip()
}

/// Block until the next VBlank IRQ.
///
/// This is the display-sync primitive: a frame that finishes early sleeps
/// until the blank, and a slow frame snaps to the next one, so presentation
/// quantizes to whole display periods. (`psx_gpu::vsync()` cannot do this:
/// it reconfigures Timer 1 on every call, and a mode write resets the
/// counter, so it busy-waits a fixed 242 HBlanks from the call site
/// instead of syncing to the display.)
///
/// Installs the VBlank counter on first use if the game has not already
/// called [`install_vblank_counter`], but only while the exception vector is
/// still the one the program booted with. A game that has put its own
/// handler there keeps it: this function never overwrites it. Such a game
/// calls [`install_vblank_counter`] first and then wraps psx-rt's handler,
/// or its handler chains to psx-rt's, which is what advances the count this
/// waits on. The wait is bounded: after about four million reads
/// without the count moving it returns (and asserts in a debug build) instead
/// of hanging, as it would inside a critical section or without the handler.
/// [`try_wait_vblank`] takes the bound.
#[cfg(target_arch = "mips")]
#[doc(alias = "VSync")]
#[inline(always)]
pub fn wait_vblank() {
    // SAFETY: volatile reads of private flags through raw pointers; only `install_vblank_counter`
    // and `record_boot_vector` write them, on this same single thread.
    unsafe {
        if !core::ptr::read_volatile(&raw const INSTALLED) {
            let boot = core::ptr::read_volatile(&raw const BOOT_VECTOR_RECORDED)
                .then(|| core::ptr::read_volatile(&raw const BOOT_VECTOR_WORD));
            let handler = __psx_rt_exception_handler as *const () as usize as u32;
            if may_install_lazily(boot, vector_word(), jump_word(handler)) {
                install_vblank_counter();
            }
        }
    }
    if !try_wait_vblank(crate::wait::SPIN_LIMIT) {
        debug_assert!(
            false,
            "wait_vblank: the VBlank count never advanced; psx-rt's handler is not running"
        );
    }
}

/// [`wait_vblank`] with its own bound: `true` once the count has advanced,
/// `false` after `spins` reads of it without a change. A `false` means no
/// VBlank interrupt reached psx-rt's handler: interrupts are masked (inside a
/// [`critical_section`](crate::critical_section)), the counter was never
/// installed, or a game's handler does not chain to psx-rt's. Does not
/// install the counter; [`wait_vblank`] does that first.
#[cfg(target_arch = "mips")]
pub fn try_wait_vblank(spins: u32) -> bool {
    let start = vblank_count();
    crate::wait::wait_while(|| vblank_count() == start, || false, || {}, spins)
}

/// Block until the next VBlank IRQ. Host no-op: the counter never
/// advances off-target, so waiting would hang.
#[cfg(not(target_arch = "mips"))]
#[doc(alias = "VSync")]
pub fn wait_vblank() {}

/// Host no-op: there is no VBlank off-target, so the wait is over at once.
#[cfg(not(target_arch = "mips"))]
#[must_use]
pub fn try_wait_vblank(_spins: u32) -> bool {
    true
}

/// True when the general exception vector jumps to psx-rt's handler, the
/// one that never touches `$sp` (so interrupts are safe on any stack).
#[cfg(target_arch = "mips")]
pub fn is_handler_installed() -> bool {
    let handler = __psx_rt_exception_handler as *const () as usize as u32;
    vector_word() == jump_word(handler)
}

/// The vector word of a game's exception handler declared with
/// [`declare_stack_safe_handler`]; zero when none is.
#[cfg(target_arch = "mips")]
static mut STACK_SAFE_HANDLER: u32 = 0;

/// Declare that the game's own exception handler at `handler` is safe to
/// take an interrupt on any stack, including a
/// [`ScratchpadStack`](crate::scratchpad::ScratchpadStack).
///
/// With the `scratchpad-stack-check` feature, a stack switch traps when
/// interrupts are on and the general exception vector jumps anywhere but
/// psx-rt's handler, because a handler that pushes onto the interrupted
/// stack would write below the scratchpad stack's frames. A game that
/// installs its own vector (hk-psx wraps psx-rt's handler to service CD
/// interrupts, then jumps to it) calls this once with the address it puts
/// in the vector; the check then accepts exactly that vector word, and
/// still traps any other handler, such as a BIOS vector restored behind the
/// game's back. Declaring does not install anything.
///
/// ```no_run
/// unsafe extern "C" fn game_exception_wrapper() {}
/// // SAFETY: game_exception_wrapper switches to its own stack before it
/// // stores anything and restores $sp before it hands back.
/// unsafe { psx_rt::interrupts::declare_stack_safe_handler(game_exception_wrapper) };
/// ```
///
/// # Safety
///
/// `handler`, and everything it calls or jumps to, must leave `$sp` and the
/// memory below it alone: it uses only `$k0`/`$k1` or saves state to memory
/// of its own and runs on a stack of its own, and it returns (or chains to
/// psx-rt's handler) with `$sp` unchanged.
#[cfg(target_arch = "mips")]
pub unsafe fn declare_stack_safe_handler(handler: unsafe extern "C" fn()) {
    // SAFETY: a plain store; nothing reads it from an interrupt.
    unsafe {
        core::ptr::write_volatile(
            &raw mut STACK_SAFE_HANDLER,
            jump_word(handler as *const () as usize as u32),
        )
    }
}

/// Declare a stack-safe exception handler. Host no-op: there are no
/// exception vectors off-target.
///
/// # Safety
///
/// As on the target.
#[cfg(not(target_arch = "mips"))]
pub unsafe fn declare_stack_safe_handler(_handler: unsafe extern "C" fn()) {}

/// True when the general exception vector jumps to psx-rt's handler or to
/// the one declared with [`declare_stack_safe_handler`].
#[cfg(target_arch = "mips")]
pub fn is_stack_safe_handler_installed() -> bool {
    // SAFETY: a plain read of a word only this module writes.
    let declared = unsafe { core::ptr::read_volatile(&raw const STACK_SAFE_HANDLER) };
    is_handler_installed() || (declared != 0 && vector_word() == declared)
}

/// The `j handler` word psx-rt writes into the vector.
#[cfg(target_arch = "mips")]
fn jump_word(handler: u32) -> u32 {
    0x0800_0000 | ((handler >> 2) & 0x03ff_ffff)
}

/// The first word of the general exception vector.
#[cfg(target_arch = "mips")]
fn vector_word() -> u32 {
    const EXCEPTION_VECTOR: *const u32 = 0x8000_0080 as *const u32;
    // SAFETY: a read of the kernel's vector word.
    unsafe { core::ptr::read_volatile(EXCEPTION_VECTOR) }
}

/// True when COP0 SR has interrupts enabled (IEc).
#[cfg(target_arch = "mips")]
pub fn are_interrupts_enabled() -> bool {
    let sr: u32;
    // The nop covers MFC0's load delay.
    // SAFETY: reads COP0 SR into $8, declared as the output, and the nop covers MFC0's load delay.
    // No memory or stack is touched, as the options state.
    unsafe { core::arch::asm!("mfc0 $8, $12", "nop", lateout("$8") sr, options(nomem, nostack)) };
    sr & 1 != 0
}

#[cfg(target_arch = "mips")]
unsafe fn enable_cpu_interrupts() {
    const STATUS_IE: u32 = 1 << 0;
    const STATUS_IM2: u32 = 1 << 10;
    const STATUS_CU2: u32 = 1 << 30;

    let mut sr: u32;
    // MFC0 has a one-instruction load-delay hazard on the R3000: without the
    // nop the asm block hands back the STALE $8, and whatever garbage it held
    // gets OR'd into SR (seen in the wild as BEV set -> exceptions vectoring
    // into ROM -> pc walking off the end of the BIOS).
    // SAFETY: reads COP0 SR into $8, declared as the output, and the nop covers MFC0's load delay.
    // No other register or memory is touched.
    unsafe { core::arch::asm!("mfc0 $8, $12", "nop", lateout("$8") sr) };
    sr |= STATUS_IE | STATUS_IM2 | STATUS_CU2;
    // SAFETY: writes SR back with IEc, IM2 and CU2 set and every other bit as read above. The only
    // caller, `install_vblank_counter`, has already pointed the exception vector at psx-rt's
    // handler, so the interrupts this enables land there.
    unsafe { core::arch::asm!("mtc0 $8, $12", in("$8") sr) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPC: u32 = 0x8001_2340;

    /// GTE commands the SDK issues, as their encoded words.
    const RTPS: u32 = 0x4a18_0001;
    const RTPT: u32 = 0x4a28_0030;
    const NCLIP: u32 = 0x4b40_0006;
    const MVMVA: u32 = 0x4a48_6012;
    const AVSZ3: u32 = 0x4b58_002d;
    const GPF: u32 = 0x4b90_003d;

    #[test]
    fn an_interrupt_on_a_gte_command_resumes_after_it() {
        for word in [RTPS, RTPT, NCLIP, MVMVA, AVSZ3, GPF] {
            assert!(is_gte_command(word), "{word:#010x}");
            assert_eq!(interrupt_resume_pc(EPC, word), EPC + 4, "{word:#010x}");
        }
    }

    #[test]
    fn psx_spx_mask_and_seven_bit_test_agree() {
        // Every top byte, with the rest of the word set both ways.
        for top in 0u32..=0xff {
            for low in [0, 0x00ff_ffff] {
                let word = (top << 24) | low;
                assert_eq!(
                    is_gte_command(word),
                    word & 0xfe00_0000 == 0x4a00_0000,
                    "{word:#010x}"
                );
            }
        }
    }

    #[test]
    fn gte_register_moves_and_loads_resume_at_epc() {
        let not_commands = [
            0x480c_6000, // mfc2 $12, SXY0
            0x4889_6000, // mtc2 $9, SXY0
            0x4842_f800, // cfc2 $2, FLAG
            0x48c2_c000, // ctc2 $2, OFX
            0xc885_0000, // lwc2 $5, 0($4)
            0xe8ac_0000, // swc2 $12, 0($5)
            0x4900_0003, // bc2f
            0x4901_0003, // bc2t
            0x4080_6000, // mtc0 $0, SR
            0x0000_0000, // nop
            0x8c82_0000, // lw $2, 0($4)
            0x03e0_0008, // jr $ra
        ];
        for word in not_commands {
            assert!(!is_gte_command(word), "{word:#010x}");
            assert_eq!(interrupt_resume_pc(EPC, word), EPC, "{word:#010x}");
        }
    }

    #[test]
    fn a_gte_command_in_a_delay_slot_is_not_stepped_over() {
        // Cause.BD set: EPC names the branch, the RTPS sits at EPC + 4. The
        // handler reads the branch, so it resumes at EPC and the branch and
        // its RTPS both run again (psx-spx: the fix does not cover delay
        // slots). Stepping to EPC + 4 would drop the branch instead, and
        // EPC + 8 would drop the branch target; neither is safe, which is
        // why the answer is to keep GTE commands out of delay slots.
        let branches = [
            0x1509_fff0, // bne $8, $9, back
            0x1000_0004, // b forward
            0x0c00_4000, // jal
            0x0800_4000, // j
            0x0100_f809, // jalr $8
            0x03e0_0008, // jr $ra
        ];
        for branch in branches {
            assert_eq!(interrupt_resume_pc(EPC, branch), EPC, "{branch:#010x}");
        }
    }

    #[test]
    fn the_resume_address_wraps_like_the_hardware_add() {
        assert_eq!(interrupt_resume_pc(0xffff_fffc, RTPS), 0);
        assert_eq!(resume_after_fault(false, DBE, 0xffff_fffc, 0), Some(0));
    }

    // Fault path. Cause values are ExcCode << 2, plus CAUSE_BD.
    const ADEL: u32 = 4 << 2;
    const ADES: u32 = 5 << 2;
    const IBE: u32 = 6 << 2;
    const DBE: u32 = 7 << 2;
    const BREAK: u32 = 9 << 2;
    const RI: u32 = 10 << 2;
    const CPU: u32 = 11 << 2;
    const OV: u32 = 12 << 2;

    /// A misaligned data address: never equal to an (aligned) EPC.
    const BAD_DATA: u32 = 0x8001_0001;

    #[test]
    fn a_fault_outside_a_delay_slot_resumes_after_it() {
        for cause in [ADEL, ADES, DBE, RI, CPU, OV] {
            assert_eq!(
                resume_after_fault(false, cause, EPC, BAD_DATA),
                Some(EPC + 4),
                "{cause:#x}"
            );
        }
    }

    #[test]
    fn a_fault_in_a_delay_slot_halts() {
        // Cause.BD: the faulting word is at EPC + 4, behind the branch at
        // EPC. EPC + 4 would re-run it with the branch dropped (a taken
        // branch would fall through), so the handler halts instead.
        for cause in [ADEL, ADES, DBE, RI, CPU, OV] {
            assert_eq!(
                resume_after_fault(false, cause | psx_hw::cop0::CAUSE_BD, EPC, BAD_DATA),
                None,
                "{cause:#x}"
            );
        }
    }

    #[test]
    fn fatal_faults_halt_in_or_out_of_a_delay_slot() {
        for bd in [0, psx_hw::cop0::CAUSE_BD] {
            assert_eq!(resume_after_fault(false, BREAK | bd, EPC, 0), None);
            assert_eq!(resume_after_fault(false, IBE | bd, EPC, 0), None);
            assert_eq!(resume_after_fault(false, ADEL | bd, EPC, EPC), None);
        }
    }

    #[test]
    fn a_gte_command_in_a_delay_slot_interrupt_versus_fault() {
        // bne $8, $9, -4 at EPC with an RTPS in its slot. An interrupt there
        // resumes at the branch, so both run again (documented above); a
        // fault there (Coprocessor Unusable with SR.CU2 clear, say) halts.
        let bne = 0x1509_fffc;
        assert_eq!(interrupt_resume_pc(EPC, bne), EPC);
        assert_eq!(
            resume_after_fault(false, CPU | psx_hw::cop0::CAUSE_BD, EPC, 0),
            None
        );
        // Outside a delay slot the same fault steps over the RTPS.
        assert_eq!(resume_after_fault(false, CPU, EPC, 0), Some(EPC + 4));
    }

    #[test]
    fn strict_faults_halt_on_every_fault() {
        for bd in [0, psx_hw::cop0::CAUSE_BD] {
            for cause in [ADEL, ADES, IBE, DBE, BREAK, RI, CPU, OV] {
                assert_eq!(
                    resume_after_fault(true, cause | bd, EPC, BAD_DATA),
                    None,
                    "{cause:#x} {bd:#x}"
                );
            }
        }
    }

    // Vector words: a BIOS stub, psx-rt's jump, and a game wrapper's jump.
    const BIOS_STUB: u32 = 0x3c1a_0000;
    const RT_JUMP: u32 = 0x0800_4000;
    const GAME_JUMP: u32 = 0x0800_8000;

    #[test]
    fn a_safe_wait_installs_only_over_the_boot_vector_or_its_own() {
        // Untouched since boot, or already psx-rt's: install.
        assert!(may_install_lazily(Some(BIOS_STUB), BIOS_STUB, RT_JUMP));
        assert!(may_install_lazily(Some(BIOS_STUB), RT_JUMP, RT_JUMP));
        // A game's own handler is never overwritten.
        assert!(!may_install_lazily(Some(BIOS_STUB), GAME_JUMP, RT_JUMP));
        // The boot word was itself another program's handler: still "untouched".
        assert!(may_install_lazily(Some(GAME_JUMP), GAME_JUMP, RT_JUMP));
        // No recorded boot word: the entry predates the rule, keep installing.
        assert!(may_install_lazily(None, GAME_JUMP, RT_JUMP));
    }

    // I_STAT / I_MASK bits (psx-spx): VBlank 0, GPU 1, CDROM 2, DMA 3.
    const VBLANK_BIT: u32 = 1 << 0;
    const GPU_BIT: u32 = 1 << 1;
    const CDROM_BIT: u32 = 1 << 2;
    const INTERRUPT: u32 = 0;

    #[test]
    fn an_enabled_source_nothing_owns_is_acknowledged() {
        // CD enabled and firing with no VBlank: the case that re-entered forever.
        assert_eq!(
            stray_interrupt_sources(CDROM_BIT, VBLANK_BIT | CDROM_BIT, INTERRUPT),
            CDROM_BIT
        );
        // Only enabled sources count.
        assert_eq!(
            stray_interrupt_sources(CDROM_BIT | GPU_BIT, VBLANK_BIT | GPU_BIT, INTERRUPT),
            GPU_BIT
        );
        assert_eq!(stray_interrupt_sources(CDROM_BIT, VBLANK_BIT, INTERRUPT), 0);
    }

    #[test]
    fn claims_add_and_release_independently() {
        // Nothing else in the host tests touches the claim word.
        assert_eq!(claimed_interrupt_sources(), 0);
        claim_interrupt_sources(0x80 | 0x10);
        claim_interrupt_sources(0x01);
        assert_eq!(claimed_interrupt_sources(), 0x91);
        release_interrupt_sources(0x10);
        assert_eq!(claimed_interrupt_sources(), 0x81);
        release_interrupt_sources(0x81);
        assert_eq!(claimed_interrupt_sources(), 0);
    }

    #[test]
    fn a_claimed_source_is_left_pending_for_its_wrapper() {
        // A CD interrupt that arrived while the pad wrapper's handler ran, and
        // a pad interrupt that arrived while the CD handler held interrupts
        // off, are not strays: their wrappers take them on the retry.
        let mask = VBLANK_BIT | CDROM_BIT | GPU_BIT;
        assert_eq!(stray_unclaimed(CDROM_BIT, mask, INTERRUPT, CDROM_BIT), 0);
        // Only the claimed ones; an unowned source beside them is still one.
        assert_eq!(
            stray_unclaimed(CDROM_BIT | GPU_BIT, mask, INTERRUPT, CDROM_BIT),
            GPU_BIT
        );
        assert_eq!(
            stray_unclaimed(CDROM_BIT, mask, INTERRUPT, 0),
            stray_interrupt_sources(CDROM_BIT, mask, INTERRUPT)
        );
    }

    #[test]
    fn a_chained_vblank_leaves_other_sources_for_their_owner() {
        // A game's handler services CD itself and chains here for VBlank; a CD
        // flag that latched in between must stay in I_STAT for it.
        let mask = VBLANK_BIT | CDROM_BIT;
        assert_eq!(
            stray_interrupt_sources(VBLANK_BIT | CDROM_BIT, mask, INTERRUPT),
            0
        );
    }

    #[test]
    fn only_interrupts_are_acknowledged() {
        for cause in [ADEL, ADES, IBE, DBE, BREAK, RI, CPU, OV] {
            assert_eq!(
                stray_interrupt_sources(CDROM_BIT, CDROM_BIT, cause),
                0,
                "{cause:#x}"
            );
        }
        // Cause bits above ExcCode (BD, pending lines) do not hide an interrupt.
        let busy = psx_hw::cop0::CAUSE_BD | 0x0400;
        assert_eq!(
            stray_interrupt_sources(CDROM_BIT, CDROM_BIT, busy),
            CDROM_BIT
        );
    }

    #[test]
    fn the_public_decision_follows_the_feature() {
        for cause in [ADEL, ADES, DBE, RI, CPU, OV] {
            assert_eq!(
                fault_resume_pc(cause, EPC, BAD_DATA),
                resume_after_fault(STRICT_FAULTS, cause, EPC, BAD_DATA),
                "{cause:#x}"
            );
        }
    }
}
