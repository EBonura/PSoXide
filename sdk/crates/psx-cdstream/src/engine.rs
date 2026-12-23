//! The transport state machine ([`Engine`]) and its configuration and counters.

use crate::hw::CdHw;
use crate::request::{
    Completion, Failure, Outcome, Priority, Request, RequestState, SubmitError, Ticket,
    SECTOR_WORDS,
};
use psx_hw::cd::{
    irq as flag, CMD_PAUSE, CMD_READN, CMD_SEEKL, CMD_SETLOC, CMD_SETMODE, MODE_DOUBLE_SPEED,
};

/// Requests that can wait behind the active one.
pub const QUEUE_DEPTH: usize = 4;
/// Finished requests whose results [`Engine::state`] still remembers.
pub const RECENT_RESULTS: usize = 8;

/// VBlanks the drive gets for an answer it always gives at once: a command's acknowledge
/// (INT3) and the completion of a Pause (INT2). Past it the answer is taken as lost and the
/// transfer is recovered ([`Engine::service`]), instead of waiting out
/// [`Config::timeout_vblanks`].
///
/// On the console a first answer comes in well under a millisecond (hardware tests `0x40`:
/// 2,519 to about 30,100 clocks) and the slowest Pause completion recorded is 123 ms, after
/// CD-DA (hardware tests v1.28). 30 VBlanks is half a second at 60 Hz, four times that.
/// Never longer than [`Config::timeout_vblanks`].
pub const ANSWER_VBLANKS: u32 = 30;

/// VBlanks with no event after which a flag the controller holds is handled from the
/// foreground ([`Engine::service`]). The CPU latches the CD source on an edge, and an edge that
/// falls between the controller's acknowledge and the `I_STAT` acknowledge is never seen, so the
/// drive would wait for an acknowledge nobody sends. The flag can also just have risen while the
/// foreground has the source masked: it is handled the same way, but its `I_STAT` bit is set, so
/// it is not counted as lost.
pub const LOST_INTERRUPT_VBLANKS: u32 = 2;

/// Where the controller is in a transfer. The numbers are published in
/// `PSX_CD_STATS` and match the earlier game-local transports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Phase {
    /// Nothing has run since the engine was created.
    Idle = 0,
    /// Setloc sent, waiting for its acknowledge.
    SettingTarget = 1,
    /// SeekL sent, waiting for its acknowledge.
    StartingSeek = 2,
    /// Seek acknowledged, waiting for it to complete.
    Seeking = 3,
    /// Setmode sent, waiting for its acknowledge.
    SettingMode = 4,
    /// ReadN sent, waiting for its acknowledge. Sectors may already arrive.
    StartingRead = 5,
    /// Sectors are arriving.
    Reading = 6,
    /// Pause sent, waiting for its acknowledge.
    Stopping = 7,
    /// Pause acknowledged, waiting for the drive to stop.
    WaitingForStop = 8,
    /// The drive is stopped and the last transfer ended cleanly.
    Done = 9,
    /// A transfer failed; the drive's state is unknown. The next transfer
    /// starts with a recovery Pause.
    Failed = 10,
    /// The recovery Pause was refused (INT5) because the drive is still
    /// seeking: waiting for the seek to end (its completion or a first
    /// sector) to send it again.
    PauseRefused = 11,
}

impl Phase {
    const fn is_terminal(self) -> bool {
        matches!(self, Phase::Idle | Phase::Done | Phase::Failed)
    }

    /// Whether the drive owes an answer it always gives at once (see [`ANSWER_VBLANKS`]): a
    /// command's acknowledge, or a Pause's completion. A seek, a read and a refused Pause
    /// waiting for its seek can take seconds and keep [`Config::timeout_vblanks`].
    const fn owes_prompt_answer(self) -> bool {
        matches!(
            self,
            Phase::SettingTarget
                | Phase::StartingSeek
                | Phase::SettingMode
                | Phase::StartingRead
                | Phase::Stopping
                | Phase::WaitingForStop
        )
    }
}

/// Who may program the controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// Nobody has attached the transport yet, or it was detached: the
    /// program uses the blocking `SectorReader` or drives the controller
    /// itself, and no request starts.
    Boot,
    /// The transport reads. Requests run.
    Data,
    /// CD-DA or XA playback holds the drive. Requests queue but do not start.
    Audio,
}

/// Where an audio lease request stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseState {
    /// No lease is held or wanted.
    None,
    /// Asked for; the in-flight request is being stopped.
    Pending,
    /// The drive is the audio code's. The transport masks its interrupt
    /// source and starts nothing until the lease is released.
    Granted,
}

/// Whether the CD interrupt source stays open between transfers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqMaskPolicy {
    /// Open from attach until detach or an audio lease.
    AlwaysOn,
    /// Open only while a request is queued or active, so polled code
    /// (the SDK's `SectorReader`) never shares the controller with the
    /// handler between transfers.
    OnlyWhileBusy,
}

/// How the engine behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// A transfer with no sector, response or phase change for this many
    /// VBlanks fails with [`FailureKind::Watchdog`](crate::FailureKind).
    pub timeout_vblanks: u32,
    /// See [`IrqMaskPolicy`].
    pub irq_mask_policy: IrqMaskPolicy,
    /// Start the first transfer after an audio lease with a recovery Pause,
    /// so a drive that was playing or parked at an audio position is stopped
    /// before the seek. Costs one command; skip it only if the audio code
    /// always ends with its own Pause.
    pub pause_after_audio: bool,
    /// Measure how long each handler call takes, with Timer 2, which the
    /// transport then owns. The longest call is `max_irq_ticks`, in
    /// system-clock / 8 ticks that wrap after about 15.5 ms.
    pub time_handler: bool,
    /// Read at double speed (150 sectors per second, the default and the
    /// only rate a streamer wants). Clear it for single speed (75 sectors
    /// per second), which halves the CPU the sector pops cost per second of
    /// reading; it applies from the next transfer.
    pub double_speed: bool,
}

impl Config {
    /// The defaults: 600 VBlanks, interrupt source always on, recovery pause
    /// after audio, no handler timing, double speed.
    pub const DEFAULT: Config = Config {
        timeout_vblanks: 600,
        irq_mask_policy: IrqMaskPolicy::AlwaysOn,
        pause_after_audio: true,
        time_handler: false,
        double_speed: true,
    };
}

impl Config {
    /// The all-zero configuration: a zero watchdog, no recovery pause, single speed. Only a
    /// placeholder for an engine whose static is zero-initialised ([`CountedEngine::zeroed`]);
    /// every program installs its own before the engine runs.
    pub const UNSET: Config = Config {
        timeout_vblanks: 0,
        irq_mask_policy: IrqMaskPolicy::AlwaysOn,
        pause_after_audio: false,
        time_handler: false,
        double_speed: false,
    };
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Counters, published as one block (`PSX_CD_STATS`) for tools that read
/// guest memory. All wrap at 2^32.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct StreamStats {
    /// Interrupts handled.
    pub irq_count: u32,
    /// Sectors stored at a destination.
    pub sectors: u32,
    /// Sectors popped and dropped: after a cancel, after the last sector of
    /// a request while the Pause was on its way, or with nothing to store to.
    pub discarded_sectors: u32,
    /// The longest handler call, in Timer 2 ticks (needs
    /// [`Config::time_handler`]).
    pub max_irq_ticks: u32,
    /// The current [`Phase`], as its number.
    pub phase: u32,
    /// The code of the latest failure ([`Failure::code`]); 0 after a start.
    pub error: u32,
    /// Requests that ended [`Outcome::Done`].
    pub requests_done: u32,
    /// Requests that ended [`Outcome::Cancelled`].
    pub requests_cancelled: u32,
    /// Requests that ended [`Outcome::Failed`].
    pub requests_failed: u32,
    /// Requests started by chaining onto the previous one, without a seek.
    pub chained: u32,
    /// Requests put back in the queue to resume after an error.
    pub resumed: u32,
    /// Submissions refused because the queue was full.
    pub rejected: u32,
    /// Answers the controller held but whose interrupt never reached the CPU, handled by
    /// [`Engine::service`] instead (see [`LOST_INTERRUPT_VBLANKS`]). The transfer carried on.
    pub lost_interrupts: u32,
    /// Answers the drive never gave within [`ANSWER_VBLANKS`] (see [`Engine::service`]),
    /// whether or not a request was active. Each one restarted the transfer from a Pause, or
    /// ended it when it had already been restarted once.
    pub lost_answers: u32,
    /// Transfers ended by the no-progress watchdog ([`Config::timeout_vblanks`]), whether or
    /// not a request was active: a request that resumed or failed by it is also counted in
    /// `resumed` or `requests_failed`, a stall after the last sector of a request only here.
    pub watchdogs: u32,
}

/// The one counter a [`CountedEngine`] keeps: sectors stored at a destination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
#[doc(hidden)]
#[non_exhaustive]
pub struct SectorCount {
    sectors: u32,
}

/// Picks what an [`Engine`] keeps of the counters from its `STATS` and `COUNT` parameters, so an
/// engine that keeps no statistics has no statistics block in its static (the 60 bytes of
/// [`StreamStats`] it never reads), and one that only counts sectors has one word. Type-level, no
/// cargo feature.
#[doc(hidden)]
#[non_exhaustive]
pub struct Select<const STATS: bool, const COUNT: bool>;

/// What [`Select`] chose: the block type an engine holds.
#[doc(hidden)]
pub trait Counters {
    /// The counters kept.
    type Block: Block;
}

impl Counters for Select<true, true> {
    type Block = StreamStats;
}
impl Counters for Select<true, false> {
    type Block = StreamStats;
}
impl Counters for Select<false, true> {
    type Block = SectorCount;
}
impl Counters for Select<false, false> {
    type Block = NoCounters;
}

/// The counters of an engine with `STATS` and `COUNT` off: nothing, and zero bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[doc(hidden)]
#[non_exhaustive]
pub struct NoCounters;

/// What the engine does with its counters block, resolved at compile time.
#[doc(hidden)]
pub trait Block: Copy + Default {
    /// The block with every counter zero: all-zero bytes.
    const ZERO: Self;
    /// The whole block, for an engine that keeps every counter.
    fn full(&mut self) -> Option<&mut StreamStats>;
    /// The stored-sectors counter, for an engine that keeps it.
    fn sectors_mut(&mut self) -> Option<&mut u32>;
    /// The counters as a [`StreamStats`] (zero for what the block does not keep).
    fn snapshot(&self) -> StreamStats;
    /// The stored-sectors counter read with one volatile load, 0 if not kept.
    ///
    /// # Safety
    ///
    /// `this` must point to a live block.
    unsafe fn read_sectors(this: *const Self) -> u32;
}

impl Block for StreamStats {
    const ZERO: Self = StreamStats {
        irq_count: 0,
        sectors: 0,
        discarded_sectors: 0,
        max_irq_ticks: 0,
        phase: 0,
        error: 0,
        requests_done: 0,
        requests_cancelled: 0,
        requests_failed: 0,
        chained: 0,
        resumed: 0,
        rejected: 0,
        lost_interrupts: 0,
        lost_answers: 0,
        watchdogs: 0,
    };
    #[inline(always)]
    fn full(&mut self) -> Option<&mut StreamStats> {
        Some(self)
    }
    #[inline(always)]
    fn sectors_mut(&mut self) -> Option<&mut u32> {
        Some(&mut self.sectors)
    }
    #[inline(always)]
    fn snapshot(&self) -> StreamStats {
        *self
    }
    #[inline(always)]
    unsafe fn read_sectors(this: *const Self) -> u32 {
        // SAFETY: the caller's contract; a field address, no reference.
        unsafe { (&raw const (*this).sectors).read_volatile() }
    }
}

impl Block for SectorCount {
    const ZERO: Self = SectorCount { sectors: 0 };
    #[inline(always)]
    fn full(&mut self) -> Option<&mut StreamStats> {
        None
    }
    #[inline(always)]
    fn sectors_mut(&mut self) -> Option<&mut u32> {
        Some(&mut self.sectors)
    }
    #[inline(always)]
    fn snapshot(&self) -> StreamStats {
        StreamStats {
            sectors: self.sectors,
            ..StreamStats::default()
        }
    }
    #[inline(always)]
    unsafe fn read_sectors(this: *const Self) -> u32 {
        // SAFETY: the caller's contract; a field address, no reference.
        unsafe { (&raw const (*this).sectors).read_volatile() }
    }
}

impl Block for NoCounters {
    const ZERO: Self = NoCounters;
    #[inline(always)]
    fn full(&mut self) -> Option<&mut StreamStats> {
        None
    }
    #[inline(always)]
    fn sectors_mut(&mut self) -> Option<&mut u32> {
        None
    }
    #[inline(always)]
    fn snapshot(&self) -> StreamStats {
        StreamStats::default()
    }
    #[inline(always)]
    unsafe fn read_sectors(_this: *const Self) -> u32 {
        0
    }
}

/// `results_written` of an engine without results: the latest request read every sector.
const ENDED_DONE: u32 = 1;
/// `results_written` of an engine without results: the latest request failed or was cancelled.
const ENDED_FAILED: u32 = 2;

/// Where the transfer of a [`LeanEngine`] is. Match with a wildcard arm: more states may come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// Nothing has been started.
    Idle,
    /// A transfer is running, or the drive is still stopping after one.
    Busy,
    /// The latest request read every sector and the drive has stopped.
    Done,
    /// The latest request failed or was cancelled, and the drive has stopped.
    Failed,
}

#[derive(Clone, Copy)]
struct Active {
    ticket: Ticket,
    request: Request,
    /// Sectors a request resumed from an error had stored before this
    /// activation; `request` is only the rest.
    base: u32,
    received: u32,
    /// 1 once cancelled, else 0: a `u8`, not a `bool`, so that `Option<Active>` has no niche to use
    /// and its `None` is the zero tag.
    cancelled: u8,
    resumes_left: u8,
    /// 1 once a lost answer restarted this activation in place, else 0 (a `u8` for the same
    /// reason as `cancelled`). A second lost answer ends it like the watchdog does.
    retried: u8,
}

#[derive(Clone, Copy)]
struct Queued {
    ticket: Ticket,
    request: Request,
    /// Sectors already stored by earlier activations (see `Active::base`).
    base: u32,
    /// Submission order; resumed requests carry 0 so they go first within
    /// their priority.
    seq: u32,
    resumes_left: u8,
}

/// The CD transport.
///
/// One engine owns the drive. Foreground code submits [`Request`]s; the CD
/// interrupt handler calls [`Engine::on_interrupt`] once per interrupt, and
/// each call advances the machine by one controller event. Nothing in the
/// machine waits for the drive: a command is written and the machine returns,
/// and the response arrives as the next interrupt.
///
/// # A transfer
///
/// ```text
/// Setloc ──INT3──▶ SeekL ──INT3──▶ (seek) ──INT2──▶ Setmode(double speed)
///   ──INT3──▶ ReadN ──INT3──▶ INT1 × n (one sector each) ──▶ Pause
///   ──INT3──▶ (stop) ──INT2──▶ stopped
/// ```
///
/// The read is seek-first (Setloc, SeekL, then Setmode and ReadN), the form
/// the BIOS uses and the only one proven to stream byte-perfect on a console:
/// a bare Setloc plus ReadN starts delivering while the mechanism is still
/// settling. Each INT1 pops one sector into the request's destination. After
/// a failure the drive's state is unknown, so the next transfer opens with a
/// recovery Pause.
///
/// # Chaining
///
/// When the last sector of a request lands and the best queued request starts
/// at the next sector, the machine swaps the destination inside that same
/// interrupt and keeps reading: no Pause, no seek. A request is `Done` the
/// moment its last sector lands, even though the drive is still running on
/// to the Pause; [`Engine::is_idle`] says when it has stopped.
///
/// # Abort
///
/// [`Engine::cancel`] only sets a flag. The handler drops the next sector it
/// pops and issues Pause itself. Pausing from the foreground while sectors
/// keep arriving lost the Pause acknowledge on silicon (no interrupt for 600
/// VBlanks), so the foreground never does it.
///
/// # Generic over the drive
///
/// On the console the one instance lives in the crate's global and is reached
/// through the free functions at the crate root; on the host a scripted drive
/// stands in.
pub struct Engine<
    H: CdHw,
    const SLOTS: usize = { QUEUE_DEPTH + 1 },
    const RESULTS: usize = RECENT_RESULTS,
    const LEASE: bool = true,
    const STATS: bool = true,
    const COUNT: bool = false,
> where
    Select<STATS, COUNT>: Counters,
{
    hw: H,
    config: Config,
    owner: Owner,
    lease_pending: bool,
    /// Whether the CPU-side CD source is currently open, as last written.
    source_open: bool,
    /// The first transfer starts with a recovery Pause.
    recover_next: bool,
    phase: Phase,
    /// Set while the Pause that opens a transfer after a failure is running.
    recovering: bool,
    error: u32,
    /// VBlank count at the last sign of life.
    stamp: u32,
    /// VBlank count when the phase last changed: when the answer the phase waits for was
    /// asked for. Sectors that keep arriving after a Pause move `stamp`, not this, so a
    /// drive that ignores the Pause cannot hold the transfer open by reading on.
    asked: u32,
    /// Absolute BCD Setloc parameters of the active request.
    location: [u8; 3],
    /// Its `None` is a zero tag byte, which keeps the engine's initial bytes zero: `Active` holds no
    /// field with a niche (hence the `u8` flag), so `Option` stores the variant in a tag of its own.
    active: Option<Active>,
    /// One spare slot beyond [`QUEUE_DEPTH`]: a failing request that resumes
    /// goes back in the queue even when it is full.
    queue: [Option<Queued>; SLOTS],
    results: [Option<Completion>; RESULTS],
    /// Results recorded so far; for an engine that keeps none (`RESULTS` 0) how the latest
    /// request ended instead: [`ENDED_DONE`] or [`ENDED_FAILED`], 0 before any.
    results_written: u32,
    /// Requests accepted so far, which is also the number of the latest ticket (tickets start
    /// at 1). Counting from zero keeps the engine's initial bytes zero.
    submitted: u32,
    /// Queued requests numbered so far, which is also the latest `Queued::seq` (they start at 1).
    queued_seq: u32,
    stats: <Select<STATS, COUNT> as Counters>::Block,
}

/// The engine for a program that reads one request at a time: the transfer state machine
/// and the interrupt handler, with nothing else compiled in.
///
/// It is [`Engine`] with `SLOTS` 0, `RESULTS` 1 and `LEASE` off, so the compiler removes by
/// construction what such a program cannot use (no cargo feature selects it):
///
/// - no queue, priorities, chaining or resumes: [`Engine::submit`] starts the request now
///   or returns [`SubmitError::QueueFull`], whether a transfer is running, the drive is
///   still stopping after the last one (poll [`Engine::is_idle`]), or the transport is
///   not attached. [`Request::with_priority`] and [`Request::with_resumes`] have no effect;
/// - no audio lease: the lease calls do not compile for it. A program that plays music
///   through polled commands stops the read ([`Engine::cancel_all`], wait for
///   [`Engine::is_idle`]) and closes the source itself ([`Engine::detach`]);
/// - one remembered result: [`Engine::state`] knows the latest finished request only.
///
/// Everything else behaves as in [`Engine`]: the seek-first bracket, one sector per
/// interrupt, cancel at the next sector, [`Request::park`], the exact byte bound, the
/// watchdog, the CD source open only while busy.
pub type SingleEngine<H> = Engine<H, 0, 1, false>;

/// [`SingleEngine`] for a program that also reads no counters and holds no tickets: the
/// smallest engine. It is [`Engine`] with `SLOTS` 0, `RESULTS` 0, `LEASE` off and `STATS` off,
/// so the compiler removes by construction what such a program cannot use (no cargo feature
/// selects it), on top of what [`SingleEngine`] already drops:
///
/// - no counters: nothing counts interrupts, sectors or requests, nothing is published to
///   `PSX_CD_STATS`, and `Config::time_handler` has no effect ([`Engine::stats`] returns zeros
///   but the phase and the error code);
/// - no results: [`Engine::state`] returns [`RequestState::Unknown`] for everything that has
///   finished; the answer is [`Engine::status`], which says how the latest request ended once
///   the drive has stopped, as a one-transfer-at-a-time caller wants it.
///
/// Its console front is the [`lean`](crate::lean) module.
pub type LeanEngine<H> = Engine<H, 0, 0, false, false>;

/// [`LeanEngine`] plus one counter: the sectors the handler has stored at a destination. It is
/// [`Engine`] with `SLOTS` 0, `RESULTS` 0, `LEASE` off, `STATS` off and `COUNT` on, so the
/// interrupt handler does one load, add and store per stored sector and nothing else is
/// counted, published or timed. A program that does not want the counter uses [`LeanEngine`],
/// which carries none of that code.
///
/// The count is for a program that decodes a request chunk by chunk while its sectors land:
/// [`Engine::counted_sectors`] reads it with one volatile load, no masking and no lookup, from
/// the foreground at any time. Its console front is the [`counted`](crate::counted) module.
pub type CountedEngine<H> = Engine<H, 0, 0, false, false, true>;

/// The Setloc parameters (BCD minute, second, frame) of program-relative sector `lba`, shifted by
/// the loader's disc base. The same as `psx_io::cd::lba_to_bcd_msf` of the shifted sector, with
/// the divisions left to the CPU's divider: this runs once per transfer, and the compiler's
/// multiply-and-shift expansion of five constant divisions is four times the code.
#[inline(never)]
#[optimize(size)]
fn location(lba: u32) -> [u8; 3] {
    // The divisor values are hidden from the optimiser, so two hardware divides stand in for the
    // multiply-and-shift expansions of the constant divisions, and each is known not to be zero,
    // so there is no check for it. The tens of a value below 100 are `(value * 103) >> 10`, so
    // `value + 6 * tens` is its BCD.
    let frames = core::hint::black_box(75);
    let minute_length = core::hint::black_box(60);
    // SAFETY: the values are the constants above.
    unsafe { core::hint::assert_unchecked(frames != 0 && minute_length != 0) };
    let bcd = |value: u32| (value + 6 * ((value * 103) >> 10)) as u8;
    let absolute = psx_io::disc_base::shift_lba(lba).saturating_add(150);
    let seconds = absolute / frames;
    let frame = absolute - seconds * frames;
    let minutes = seconds / minute_length;
    let second = seconds - minutes * minute_length;
    [bcd(minutes.min(99)), bcd(second), bcd(frame)]
}

#[cfg(test)]
pub(crate) fn location_for_test(lba: u32) -> [u8; 3] {
    location(lba)
}

impl<H: CdHw> Engine<H> {
    /// The full engine in the [`Owner::Boot`] state: nothing runs until
    /// [`attach`](Self::attach). It queues [`QUEUE_DEPTH`] requests behind the active one,
    /// chains contiguous ones, resumes after drive errors and arbitrates audio leases.
    pub const fn new(hw: H, config: Config) -> Self {
        Self::with_hw(hw, config)
    }
}

impl<H: CdHw> SingleEngine<H> {
    /// The single-transfer engine in the [`Owner::Boot`] state: one request at a time, no
    /// queue, no priorities, no chaining, no resumes, no audio lease. It is the transfer
    /// state machine and nothing else, so a program that reads one chunk at a time links no
    /// code for the rest. See [`SingleEngine`].
    #[must_use]
    pub const fn single(hw: H, config: Config) -> Self {
        Self::with_hw(hw, config)
    }
}

impl<H: CdHw> LeanEngine<H> {
    /// The lean engine in the [`Owner::Boot`] state: one request at a time, no counters, no
    /// tickets, nothing else. See [`LeanEngine`].
    #[must_use]
    pub const fn lean(hw: H, config: Config) -> Self {
        Self::with_hw(hw, config)
    }
}

impl<H: CdHw, const COUNT: bool> Engine<H, 0, 0, false, false, COUNT>
where
    Select<false, COUNT>: Counters,
{
    /// A [`LeanEngine`] or [`CountedEngine`] whose every byte is zero: [`Owner::Boot`], nothing
    /// active, counters 0 and the all-zero configuration ([`Config::UNSET`]), which
    /// [`configure`](Self::configure) replaces before the engine runs. A static of it is emitted
    /// as zero-initialised data and lives in `.bss`; one built with [`lean`](LeanEngine::lean) or
    /// [`counted`](CountedEngine::counted) carries a non-zero configuration and lives in `.data`,
    /// which costs its bytes in the executable and padding in a section aligned for other input.
    ///
    /// Only these two engines have it: with a queue or result slots the initial `Option`s are
    /// not all zero bytes (a result slot's `None` is a niche value), and making them so costs
    /// the full and single engines more code than the `.bss` placement saves.
    ///
    /// # Safety
    ///
    /// All-zero bytes must be a valid `H`.
    #[must_use]
    pub const unsafe fn zeroed() -> Self {
        // SAFETY: the caller's contract for `H`. Every other field is valid at zero and means
        // what `with_hw` gives it: `Owner::Boot` and `Phase::Idle` are 0, `active` is an
        // `Option` of a type with no niche, so `None` is the zero tag (a host test proves it),
        // there are no queue or result slots, and the rest are numbers and bools.
        unsafe { core::mem::zeroed() }
    }
}

impl<H: CdHw> CountedEngine<H> {
    /// The lean engine with the sector counter, in the [`Owner::Boot`] state. See
    /// [`CountedEngine`].
    #[must_use]
    pub const fn counted(hw: H, config: Config) -> Self {
        Self::with_hw(hw, config)
    }
}

impl<
        H: CdHw,
        const SLOTS: usize,
        const RESULTS: usize,
        const LEASE: bool,
        const STATS: bool,
        const COUNT: bool,
    > Engine<H, SLOTS, RESULTS, LEASE, STATS, COUNT>
where
    Select<STATS, COUNT>: Counters,
{
    /// Requests that can wait behind the active one: the slots, less the spare a resumed
    /// request needs when the queue is full.
    const DEPTH: usize = if SLOTS == 0 { 0 } else { SLOTS - 1 };

    /// Rejected at compile time unless the configuration makes sense.
    const VALID: () = {
        assert!(
            SLOTS != 1,
            "a queue has no slot beyond its spare: use 0 or at least 2"
        );
        assert!(
            RESULTS >= 1 || SLOTS == 0,
            "an engine with a queue remembers at least the latest result"
        );
    };

    const fn with_hw(hw: H, config: Config) -> Self {
        let () = Self::VALID;
        Engine {
            hw,
            config,
            owner: Owner::Boot,
            lease_pending: false,
            source_open: false,
            recover_next: false,
            phase: Phase::Idle,
            recovering: false,
            error: 0,
            stamp: 0,
            asked: 0,
            location: [0; 3],
            active: None,
            queue: [None; SLOTS],
            results: [None; RESULTS],
            results_written: 0,
            submitted: 0,
            queued_seq: 0,
            stats: <<Select<STATS, COUNT> as Counters>::Block as Block>::ZERO,
        }
    }

    /// Replace the configuration. It applies from the next event.
    pub fn configure(&mut self, config: Config) {
        self.config = config;
    }

    /// Change [`Config::double_speed`] alone. It applies from the next transfer.
    pub fn set_double_speed(&mut self, on: bool) {
        self.config.double_speed = on;
    }

    /// The drive layer.
    pub fn hw(&self) -> &H {
        &self.hw
    }

    /// The drive layer, mutably.
    pub fn hw_mut(&mut self) -> &mut H {
        &mut self.hw
    }

    /// Who may program the controller.
    pub fn owner(&self) -> Owner {
        self.owner
    }

    /// The controller phase.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Write the counters, with the current phase and error filled in, to `out`, one volatile
    /// store per field.
    ///
    /// # Safety
    ///
    /// `out` must be valid for writes of a [`StreamStats`].
    pub unsafe fn publish_to(&self, out: *mut StreamStats) {
        let s = self.stats.snapshot();
        // SAFETY: the caller vouches for `out`; the stores go through the field addresses.
        unsafe {
            (&raw mut (*out).irq_count).write_volatile(s.irq_count);
            (&raw mut (*out).sectors).write_volatile(s.sectors);
            (&raw mut (*out).discarded_sectors).write_volatile(s.discarded_sectors);
            (&raw mut (*out).max_irq_ticks).write_volatile(s.max_irq_ticks);
            (&raw mut (*out).phase).write_volatile(self.phase as u32);
            (&raw mut (*out).error).write_volatile(self.error);
            (&raw mut (*out).requests_done).write_volatile(s.requests_done);
            (&raw mut (*out).requests_cancelled).write_volatile(s.requests_cancelled);
            (&raw mut (*out).requests_failed).write_volatile(s.requests_failed);
            (&raw mut (*out).chained).write_volatile(s.chained);
            (&raw mut (*out).resumed).write_volatile(s.resumed);
            (&raw mut (*out).rejected).write_volatile(s.rejected);
            (&raw mut (*out).lost_interrupts).write_volatile(s.lost_interrupts);
            (&raw mut (*out).lost_answers).write_volatile(s.lost_answers);
            (&raw mut (*out).watchdogs).write_volatile(s.watchdogs);
        }
    }

    /// Sectors stored at a destination since the engine started, wrapping at 2^32, read with
    /// one volatile load from `this` and no reference to the engine, so it is safe while the
    /// interrupt handler is writing it. Counted by an engine with `STATS` or `COUNT` on (0
    /// always otherwise).
    ///
    /// # Safety
    ///
    /// `this` must point to a live engine.
    #[must_use]
    pub unsafe fn counted_sectors(this: *const Self) -> u32 {
        // SAFETY: the caller vouches for `this`; a field address, no reference, one aligned
        // word that the handler stores whole.
        unsafe { Block::read_sectors(&raw const (*this).stats) }
    }

    /// [`submissions`](Self::submissions) read like [`counted_sectors`](Self::counted_sectors):
    /// one volatile load from `this`, no reference to the engine.
    ///
    /// # Safety
    ///
    /// `this` must point to a live engine.
    #[must_use]
    pub unsafe fn submissions_of(this: *const Self) -> u32 {
        // SAFETY: as `counted_sectors`.
        unsafe { (&raw const (*this).submitted).read_volatile() }
    }

    /// The code of the latest failure ([`Failure::code`]), 0 after a request started and when
    /// nothing has failed, read like [`counted_sectors`](Self::counted_sectors). Kept by an
    /// engine with `STATS` or `COUNT` on (0 always otherwise). A request that was cancelled
    /// leaves it 0: with [`Status::Failed`] that is how a caller tells a cancel from a failure.
    ///
    /// # Safety
    ///
    /// `this` must point to a live engine.
    #[must_use]
    pub unsafe fn error_code(this: *const Self) -> u32 {
        // SAFETY: as `counted_sectors`.
        unsafe { (&raw const (*this).error).read_volatile() }
    }

    /// A copy of the counters, with the current phase and error filled in.
    pub fn stats(&self) -> StreamStats {
        StreamStats {
            phase: self.phase as u32,
            error: self.error,
            ..self.stats.snapshot()
        }
    }

    /// Where the transfer is, for a caller that has one request at a time and wants no ticket:
    /// [`Status::Busy`] while a transfer runs and until the drive has stopped after it, then how
    /// the latest request ended. Also runs the no-progress check
    /// ([`service`](Self::service)). A [`LeanEngine`] keeps no other record of results.
    pub fn status(&mut self) -> Status {
        self.service();
        let status = if !self.is_idle() {
            Status::Busy
        } else {
            match self.results_written {
                0 => Status::Idle,
                ENDED_DONE => Status::Done,
                _ => Status::Failed,
            }
        };
        self.sync_source();
        status
    }

    /// Start the longest-handler measurement over
    /// ([`StreamStats::max_irq_ticks`] to 0), to attribute the peak to the
    /// next stretch of work.
    pub fn reset_max_irq_ticks(&mut self) {
        if let Some(stats) = self.stats.full() {
            stats.max_irq_ticks = 0;
        }
    }

    /// Requests accepted so far (a refused one is not counted), parks included, wrapping at
    /// 2^32: the transfers that may have moved the drive's head. A head parked next to a
    /// sector (see [`Request::park`]) is still there while this equals its value at the
    /// park's submission.
    #[must_use]
    pub fn submissions(&self) -> u32 {
        self.submitted
    }

    /// Requests waiting behind the active one.
    pub fn queued_count(&self) -> usize {
        self.queue.iter().flatten().count()
    }

    /// Whether the drive is stopped and no request holds it. Queued requests
    /// may still be waiting for their turn (while the owner is not `Data`).
    pub fn is_idle(&self) -> bool {
        self.phase.is_terminal() && self.active.is_none()
    }

    // ----------------------------------------------------------------- owner

    /// Take the drive: [`Owner::Boot`] becomes [`Owner::Data`] and queued
    /// requests start.
    ///
    /// The controller must be in a clean state: the polled reader released,
    /// no command in flight. A no-op in any other state.
    pub fn attach(&mut self) {
        if self.owner != Owner::Boot {
            return;
        }
        self.owner = Owner::Data;
        self.recover_next = false;
        self.hw.finish_response(flag::ACK_ALL);
        self.settle();
        self.sync_source();
    }

    /// Hand the drive back to polled code. Succeeds only when it is idle and
    /// nothing is queued or wanted; [`cancel_all`](Self::cancel_all) and wait
    /// for [`is_idle`](Self::is_idle) first.
    pub fn detach(&mut self) -> bool {
        if self.owner != Owner::Data
            || !self.is_idle()
            || self.queued_count() != 0
            || self.lease_pending
        {
            return false;
        }
        self.owner = Owner::Boot;
        self.sync_source();
        true
    }

    /// Where an audio lease stands.
    pub fn lease_state(&self) -> LeaseState {
        if self.owner == Owner::Audio {
            LeaseState::Granted
        } else if self.lease_pending {
            LeaseState::Pending
        } else {
            LeaseState::None
        }
    }

    /// Ask for the drive on behalf of CD-DA or XA playback.
    ///
    /// New requests are still accepted but queue. A request in flight is
    /// aborted at its next sector (it ends [`Outcome::Cancelled`] with what
    /// landed; resume it with [`Request::remaining_after`] after the lease).
    /// When the drive has stopped the lease is granted: the CD interrupt
    /// source is masked, and the audio code may program the controller
    /// directly. Poll [`lease_state`](Self::lease_state) until it reads
    /// [`LeaseState::Granted`] if this returns `Pending`.
    ///
    /// Before [`attach`](Self::attach) the program already holds the drive
    /// and this returns `Granted` without changing anything.
    pub fn request_audio_lease(&mut self) -> LeaseState {
        const { assert!(LEASE, "this engine was built without audio leases") };
        match self.owner {
            Owner::Boot => return LeaseState::Granted,
            Owner::Audio => return LeaseState::Granted,
            Owner::Data => {}
        }
        self.lease_pending = true;
        if let Some(active) = self.active.as_mut() {
            active.cancelled = 1;
        }
        if self.is_idle() {
            self.grant_lease();
        }
        self.sync_source();
        self.lease_state()
    }

    /// Take the drive for audio only if it can be had right now, without
    /// waiting and without leaving anything behind.
    ///
    /// Returns `true` when the lease is granted (the drive was idle, or the
    /// program still holds it before [`attach`](Self::attach)). Returns
    /// `false` when a request is in flight: nothing changes, no lease is left
    /// pending and the request is not aborted, so a read submitted afterwards
    /// cannot end up queued behind a lease that is granted later. Ask again
    /// when the drive is idle.
    ///
    /// [`request_audio_lease`](Self::request_audio_lease) is for audio that
    /// must displace a read; this is for audio that only wants the drive
    /// while nobody else is using it.
    pub fn try_audio_lease(&mut self) -> bool {
        const { assert!(LEASE, "this engine was built without audio leases") };
        match self.owner {
            Owner::Boot | Owner::Audio => true,
            Owner::Data => {
                if self.lease_pending || !self.is_idle() {
                    return false;
                }
                self.grant_lease();
                self.sync_source();
                true
            }
        }
    }

    /// Withdraw a lease that was asked for and not yet granted. Returns
    /// whether one was pending.
    ///
    /// Call it before submitting a read that must not wait for audio: a
    /// pending lease is granted the moment the drive stops, which parks every
    /// read queued behind it until the audio code gives the drive back. The
    /// request that was aborted for the lease still ends
    /// [`Outcome::Cancelled`] (resume it with [`Request::remaining_after`]).
    /// A lease that is already granted is ended with
    /// [`release_audio_lease`](Self::release_audio_lease).
    pub fn withdraw_audio_lease(&mut self) -> bool {
        const { assert!(LEASE, "this engine was built without audio leases") };
        if self.owner == Owner::Data && self.lease_pending {
            self.lease_pending = false;
            return true;
        }
        false
    }

    /// Give the drive back after audio playback, or withdraw a lease that is
    /// still pending. Returns whether there was a lease to end.
    ///
    /// The audio code must have ended playback with Pause (never Stop: the
    /// motor then spins down, reports status 0 for a second or two, and reads
    /// started in that window failed on a console). The next transfer starts
    /// with a recovery Pause if [`Config::pause_after_audio`] is set.
    pub fn release_audio_lease(&mut self) -> bool {
        const { assert!(LEASE, "this engine was built without audio leases") };
        if self.withdraw_audio_lease() {
            return true;
        }
        if self.owner != Owner::Audio {
            return false;
        }
        self.hw.finish_response(flag::ACK_ALL);
        self.owner = Owner::Data;
        self.recover_next = self.config.pause_after_audio;
        self.settle();
        self.sync_source();
        true
    }

    fn grant_lease(&mut self) {
        self.owner = Owner::Audio;
        self.lease_pending = false;
    }

    // -------------------------------------------------------------- requests

    /// Queue a request. It starts at once when the drive is free.
    ///
    /// Higher priority (lower number) goes first; equal priorities go in
    /// submission order, except that one starting at the sector after the
    /// active request's last is picked ahead of its peers so it chains
    /// without a seek.
    pub fn submit(&mut self, request: Request) -> Result<Ticket, SubmitError> {
        if request.destination.is_null() {
            return Err(SubmitError::NullDestination);
        }
        if request.destination as usize & 3 != 0 {
            return Err(SubmitError::MisalignedDestination);
        }
        if request.sectors == 0 {
            return Err(SubmitError::Empty);
        }
        if SLOTS == 0 {
            return self.submit_unqueued(request);
        }
        if self.queued_count() >= Self::DEPTH {
            if let Some(stats) = self.stats.full() {
                stats.rejected = stats.rejected.wrapping_add(1);
            }
            return Err(SubmitError::QueueFull);
        }
        let ticket = self.new_ticket();
        self.queued_seq = self.queued_seq.wrapping_add(1);
        let seq = self.queued_seq;
        self.enqueue(Queued {
            ticket,
            request,
            base: 0,
            seq,
            resumes_left: request.resumes,
        });
        self.service();
        // A free drive picks the request up now; a busy one keeps it queued
        // and `settle` runs when it frees up.
        self.settle();
        self.sync_source();
        Ok(ticket)
    }

    /// [`submit`](Self::submit) for an engine without a queue: the request starts now or is
    /// refused with [`SubmitError::QueueFull`], because a transfer is running, the drive is
    /// still stopping after the last one, or the transport is not attached.
    fn submit_unqueued(&mut self, request: Request) -> Result<Ticket, SubmitError> {
        if self.owner != Owner::Data || !self.is_ready_to_start() {
            if let Some(stats) = self.stats.full() {
                stats.rejected = stats.rejected.wrapping_add(1);
            }
            return Err(SubmitError::QueueFull);
        }
        let ticket = self.new_ticket();
        self.begin(Queued {
            ticket,
            request,
            base: 0,
            seq: 0,
            resumes_left: 0,
        });
        self.sync_source();
        Ok(ticket)
    }

    /// Stop a request. Returns whether `ticket` was queued or active.
    ///
    /// A queued request is dropped at once ([`Outcome::Cancelled`], 0
    /// sectors). The active one is flagged: the handler drops the next
    /// sector, pauses the drive, and the request ends `Cancelled` with the
    /// sectors that had landed.
    pub fn cancel(&mut self, ticket: Ticket) -> bool {
        if self.active.is_some_and(|active| active.ticket == ticket) {
            self.cancel_active();
            return true;
        }
        for index in 0..self.queue.len() {
            if self.queue[index].is_some_and(|queued| queued.ticket == ticket) {
                self.drop_queued(index);
                return true;
            }
        }
        false
    }

    /// [`cancel`](Self::cancel) everything: the queue and the active request.
    pub fn cancel_all(&mut self) {
        for index in 0..self.queue.len() {
            self.drop_queued(index);
        }
        if self.active.is_some() {
            self.cancel_active();
        }
    }

    fn cancel_active(&mut self) {
        self.trace(2, 0);
        if let Some(active) = self.active.as_mut() {
            active.cancelled = 1;
        }
    }

    fn drop_queued(&mut self, index: usize) {
        if let Some(queued) = self.queue[index].take() {
            self.record(Completion {
                ticket: queued.ticket,
                outcome: Outcome::Cancelled,
                received: queued.base,
            });
        }
    }

    /// Where `ticket` is. Also runs the no-progress check ([`service`](Self::service)).
    ///
    /// The CD source is reopened only after the lookup. The console handler
    /// closes the source before it hands the engine to foreground code, so the
    /// handler cannot run meanwhile; reopening it first lets a pending
    /// interrupt run the handler between the checks below, and a request that
    /// the handler moves from the queue to the active slot in that gap is
    /// found in neither and reported as [`RequestState::Unknown`].
    pub fn state(&mut self, ticket: Ticket) -> RequestState {
        self.service();
        let state = self.lookup(ticket);
        self.sync_source();
        state
    }

    fn lookup(&self, ticket: Ticket) -> RequestState {
        if let Some(active) = &self.active {
            if active.ticket == ticket {
                return RequestState::Active {
                    received: active.base + active.received,
                };
            }
        }
        if self.queue.iter().flatten().any(|q| q.ticket == ticket) {
            return RequestState::Queued;
        }
        if let Some(done) = self.results.iter().flatten().find(|c| c.ticket == ticket) {
            return RequestState::Finished(*done);
        }
        RequestState::Unknown
    }

    /// Foreground upkeep, the transport's only clock. [`state`](Self::state) and
    /// [`status`](Self::status) call it, and so do the console's `is_idle` and the waits of
    /// `stop_and_wait`; a main loop that never asks about a ticket should call it once per
    /// frame. With nothing in flight it costs a compare.
    ///
    /// In order, after [`LOST_INTERRUPT_VBLANKS`] without an event:
    ///
    /// 1. **A lost interrupt.** If the controller holds a flag the handler never took, it is
    ///    handled here as the handler would have, and counted in
    ///    [`StreamStats::lost_interrupts`] if the CPU has no interrupt pending for it. The
    ///    transfer carries on; nothing is restarted.
    /// 2. **A lost answer.** In a phase where the drive answers at once (a command's
    ///    acknowledge, a Pause's completion) and nothing came for [`ANSWER_VBLANKS`], the
    ///    answer is taken as lost and counted in [`StreamStats::lost_answers`]. An active
    ///    request is restarted in place from a recovery Pause at its first missing sector,
    ///    once per activation and without spending a resume
    ///    ([`Request::with_resumes`]); a second loss ends it as the watchdog does. With no
    ///    request active (the Pause after a request's last sector) the transfer ends
    ///    [`Phase::Failed`] at once and the next request opens with a recovery Pause; before,
    ///    a request queued behind such a Pause waited out the whole watchdog, uncounted.
    /// 3. **No progress** for [`Config::timeout_vblanks`] in a seek, a read or a refused
    ///    Pause fails the transfer ([`FailureKind::Watchdog`](crate::FailureKind)), counted in
    ///    [`StreamStats::watchdogs`]; the active request resumes or fails as before.
    pub fn service(&mut self) {
        if self.owner != Owner::Data || self.phase.is_terminal() {
            return;
        }
        self.service_transfer();
    }

    #[inline(never)]
    #[optimize(size)]
    fn service_transfer(&mut self) {
        let now = self.hw.vblank_count();
        // `stamp` moves with every event, `asked` only with the phase (see `asked`).
        let quiet = now.wrapping_sub(self.stamp);
        let waited = now.wrapping_sub(self.asked);
        if quiet >= LOST_INTERRUPT_VBLANKS {
            let code = self.hw.interrupt_code();
            if code != 0 {
                // With its I_STAT bit set the interrupt is only masked by this very call.
                if !self.hw.interrupt_pending() {
                    if let Some(stats) = self.stats.full() {
                        stats.lost_interrupts = stats.lost_interrupts.wrapping_add(1);
                    }
                }
                self.trace(7, code);
                self.dispatch(code);
                self.sync_source();
                return;
            }
        }
        if self.phase.owes_prompt_answer()
            && waited > ANSWER_VBLANKS.min(self.config.timeout_vblanks)
        {
            self.lost_answer();
        } else if quiet > self.config.timeout_vblanks {
            if let Some(stats) = self.stats.full() {
                stats.watchdogs = stats.watchdogs.wrapping_add(1);
            }
            self.fail(Failure::watchdog(self.phase as u32));
        } else {
            return;
        }
        self.sync_source();
    }

    /// The drive never gave an answer it always gives at once: restart the active request in
    /// place from a recovery Pause (once per activation), or end the transfer.
    #[inline(never)]
    #[optimize(size)]
    fn lost_answer(&mut self) {
        if let Some(stats) = self.stats.full() {
            stats.lost_answers = stats.lost_answers.wrapping_add(1);
        }
        let failure = Failure::watchdog(self.phase as u32);
        let Some(active) = self.active else {
            // The Pause after a request's last sector: nothing to restart. The next transfer
            // opens with a recovery Pause because the phase is `Failed`.
            self.fail(failure);
            return;
        };
        if active.cancelled != 0 || active.retried != 0 {
            self.fail(failure);
            return;
        }
        // SAFETY: `received` is what this activation stored, so the rest begins inside the
        // request's destination (`Request::new_raw`).
        let Some(rest) = (unsafe { active.request.remaining_after(active.received) }) else {
            self.fail(failure);
            return;
        };
        if STATS || COUNT {
            self.error = failure.0;
        }
        self.active = Some(Active {
            request: rest,
            base: active.base + active.received,
            received: 0,
            retried: 1,
            ..active
        });
        self.location = location(rest.lba);
        self.trace(8, 0);
        self.recovering = true;
        self.pause();
    }

    // ------------------------------------------------------------- interrupt

    /// Handle one CD interrupt. Called by the interrupt handler (the crate's
    /// dispatcher handler on the console, the test harness on the host).
    pub fn on_interrupt(&mut self) {
        let started = if STATS { self.hw.clock() } else { 0 };
        if let Some(stats) = self.stats.full() {
            stats.irq_count = stats.irq_count.wrapping_add(1);
        }
        if self.owner == Owner::Data {
            let code = self.hw.interrupt_code();
            self.trace(1, code);
            self.dispatch(code);
            self.sync_source();
        }
        if let Some(stats) = self.stats.full() {
            let ticks = u32::from(self.hw.clock().wrapping_sub(started));
            stats.max_irq_ticks = stats.max_irq_ticks.max(ticks);
        }
    }

    fn dispatch(&mut self, code: u8) {
        if code == flag::DATA_READY {
            match self.take_sector() {
                Ok(()) => {
                    self.hw.finish_response(code);
                    self.after_sector();
                }
                Err(failure) => {
                    self.hw.finish_response(flag::ACK_ALL);
                    self.fail(failure);
                }
            }
            return;
        }
        if code == flag::ERROR {
            let (status, detail) = self.hw.error_response();
            self.hw.finish_response(flag::ACK_ALL);
            if self.phase == Phase::Stopping && self.recovering {
                // The console refuses a Pause while the drive seeks (hardware-tests
                // `0xA53`, 8 of 8) and the seek carries on; the recovery Pause is the
                // only one that can meet a seek (after a failure in `Seeking`). Send it
                // again when the seek ends. No stamp: the watchdog bounds the wait.
                self.phase = Phase::PauseRefused;
                return;
            }
            self.fail(Failure::drive(status, self.phase as u32, detail));
            return;
        }
        self.hw.finish_response(code);
        match (self.phase, code) {
            (Phase::SettingTarget, flag::ACKNOWLEDGE) => {
                self.command(CMD_SEEKL, &[], Phase::StartingSeek)
            }
            (Phase::StartingSeek, flag::ACKNOWLEDGE) => self.change(Phase::Seeking),
            (Phase::Seeking, flag::COMPLETE) => {
                let mode = if self.config.double_speed {
                    MODE_DOUBLE_SPEED
                } else {
                    0
                };
                self.command(CMD_SETMODE, &[mode], Phase::SettingMode)
            }
            (Phase::SettingMode, flag::ACKNOWLEDGE) => {
                self.command(CMD_READN, &[], Phase::StartingRead)
            }
            (Phase::StartingRead, flag::ACKNOWLEDGE) => {
                self.change(Phase::Reading);
                if self.active.is_some_and(|a| a.cancelled != 0) {
                    self.pause();
                }
            }
            (Phase::Stopping, flag::ACKNOWLEDGE) => self.change(Phase::WaitingForStop),
            (Phase::WaitingForStop, flag::COMPLETE) => self.pause_complete(),
            // The refused seek has completed.
            (Phase::PauseRefused, flag::COMPLETE) => self.pause(),
            (_, 0) => {}
            _ => self.fail(Failure::unexpected(self.phase as u32, code)),
        }
    }

    /// Pop the sector the interrupt announced; store it when a request wants
    /// it. Fails when the data FIFO never filled.
    fn take_sector(&mut self) -> Result<(), Failure> {
        let reading = matches!(self.phase, Phase::Reading | Phase::StartingRead);
        let (destination, words) = match self.active {
            Some(a) if reading && a.cancelled == 0 && a.received < a.request.sectors => {
                // SAFETY: `received < sectors`, so this stays inside the
                // `sectors * 2048` bytes `Request::new_raw` vouched for.
                let at = unsafe {
                    a.request
                        .destination
                        .add(a.received as usize * SECTOR_WORDS as usize)
                };
                (at, a.request.store_words(a.received))
            }
            _ => (core::ptr::null_mut(), 0),
        };
        // SAFETY: `destination` is the sector's slot inside the active
        // request's buffer, valid for `words` words by the contract of
        // `Request::new_raw` (and unused when `words` is 0).
        if !unsafe { self.hw.pop_sector(destination, words) } {
            return Err(Failure::data_not_ready(self.phase as u32));
        }
        if words != 0 {
            if let Some(a) = self.active.as_mut() {
                a.received += 1;
            }
            if let Some(sectors) = self.stats.sectors_mut() {
                *sectors = sectors.wrapping_add(1);
            }
        } else if let Some(stats) = self.stats.full() {
            stats.discarded_sectors = stats.discarded_sectors.wrapping_add(1);
        }
        self.stamp = self.hw.vblank_count();
        Ok(())
    }

    /// After a sector was popped and acknowledged: finish the request, chain
    /// onto the next, or pause for a cancel.
    fn after_sector(&mut self) {
        if !matches!(self.phase, Phase::Reading | Phase::StartingRead) {
            if self.phase == Phase::PauseRefused {
                // A read's seek ends with its first sector (dropped above).
                self.pause();
            }
            return;
        }
        let Some(active) = self.active else {
            return;
        };
        if active.cancelled != 0 {
            self.pause();
            return;
        }
        if active.received < active.request.sectors {
            return;
        }
        self.active = None;
        self.finish(active, Outcome::Done);
        match self.take_chain(active.request.end_lba()) {
            Some(next) => {
                self.start_chained(next);
                if let Some(stats) = self.stats.full() {
                    stats.chained = stats.chained.wrapping_add(1);
                }
            }
            None => self.pause(),
        }
    }

    #[inline(never)]
    #[optimize(size)]
    fn pause_complete(&mut self) {
        if self.recovering && self.active.is_some_and(|a| a.cancelled == 0) {
            // The recovery Pause is done: start the seek it was clearing the
            // way for.
            self.recovering = false;
            self.seek();
            return;
        }
        self.stopped(Phase::Done, None);
    }

    /// The first command of every seek: the Setloc of [`location`](Self::location), with the
    /// data request dropped first. Shared by a transfer's start and the end of a recovery Pause.
    #[inline(never)]
    #[optimize(size)]
    fn seek(&mut self) {
        self.hw.drop_data_request();
        let location = self.location;
        self.command(CMD_SETLOC, &location, Phase::SettingTarget);
    }

    /// The transfer's end, shared by a completed Pause (`Done`, no failure) and a failure
    /// (`Failed`): the drive's output silenced, the active request ended (`Cancelled` after a
    /// Pause or a cancel, resumed or `Failed` after a failure), then the next start.
    #[inline(never)]
    #[optimize(size)]
    fn stopped(&mut self, phase: Phase, failure: Option<Failure>) {
        self.recovering = false;
        self.change(phase);
        self.hw.silence_output();
        if failure.is_some() {
            self.hw.acknowledge(0);
        }
        if let Some(active) = self.active.take() {
            match failure {
                Some(failure) if active.cancelled == 0 => {
                    if active.resumes_left > 0 && active.received < active.request.sectors {
                        self.requeue_remainder(active);
                    } else {
                        self.finish(active, Outcome::Failed(failure));
                    }
                }
                _ => self.finish(active, Outcome::Cancelled),
            }
        }
        self.settle();
    }

    // -------------------------------------------------------------- stepping

    fn change(&mut self, phase: Phase) {
        self.phase = phase;
        self.stamp = self.hw.vblank_count();
        self.asked = self.stamp;
    }

    /// Send a command; its acknowledge and completion arrive as interrupts.
    #[inline(never)]
    #[optimize(size)]
    fn command(&mut self, command: u8, params: &[u8], next: Phase) {
        self.trace(6, command);
        if !self.hw.issue(command, params) {
            self.fail(Failure::command_refused(command));
            return;
        }
        self.change(next);
    }

    #[inline(never)]
    #[optimize(size)]
    fn pause(&mut self) {
        self.command(CMD_PAUSE, &[], Phase::Stopping);
    }

    /// End the transfer in the failed state. The active request resumes from
    /// where it stopped if it has resumes left, else it ends `Failed`.
    #[inline(never)]
    #[optimize(size)]
    fn fail(&mut self, failure: Failure) {
        self.trace(4, (failure.0 >> 24) as u8);
        self.trace(5, (failure.0 >> 8) as u8);
        if STATS || COUNT {
            self.error = failure.0;
        }
        self.stopped(Phase::Failed, Some(failure));
    }

    fn requeue_remainder(&mut self, active: Active) {
        // SAFETY: `received` is what this transfer stored, so the tail
        // begins inside the request's destination (`Request::new_raw`).
        let rest = unsafe { active.request.remaining_after(active.received) };
        if let Some(request) = rest {
            if let Some(stats) = self.stats.full() {
                stats.resumed = stats.resumed.wrapping_add(1);
            }
            self.enqueue(Queued {
                ticket: active.ticket,
                request,
                base: active.base + active.received,
                seq: 0,
                resumes_left: active.resumes_left - 1,
            });
        }
    }

    /// The drive has stopped (or is in an unknown state after a failure) and
    /// no request holds it: grant a waiting lease, start the next request, or
    /// stay idle.
    #[inline(always)]
    fn settle(&mut self) {
        // An engine with no queue and no lease has nothing to hand the drive to.
        if SLOTS > 0 || LEASE {
            self.settle_drive();
        }
    }

    #[inline(never)]
    fn settle_drive(&mut self) {
        if self.owner != Owner::Data || !self.is_ready_to_start() {
            return;
        }
        if LEASE && self.lease_pending {
            self.grant_lease();
            return;
        }
        if let Some(index) = self.select(None) {
            if let Some(queued) = self.queue[index].take() {
                self.begin(queued);
            }
        }
    }

    fn is_ready_to_start(&self) -> bool {
        self.active.is_none() && matches!(self.phase, Phase::Idle | Phase::Done | Phase::Failed)
    }

    /// Start a transfer from a stopped drive.
    fn begin(&mut self, queued: Queued) {
        let recover = self.phase == Phase::Failed || self.recover_next;
        self.recover_next = false;
        if STATS || COUNT {
            self.error = 0;
        }
        self.active = Some(Active {
            ticket: queued.ticket,
            request: queued.request,
            base: queued.base,
            received: 0,
            cancelled: 0,
            resumes_left: queued.resumes_left,
            retried: 0,
        });
        self.location = location(queued.request.lba);
        self.trace(3, 0);
        if recover {
            // The drive may still be reading or playing: stop it, then seek.
            self.recovering = true;
            self.pause();
        } else {
            self.recovering = false;
            self.seek();
        }
    }

    /// Continue reading into the next request with no command in between.
    fn start_chained(&mut self, queued: Queued) {
        self.active = Some(Active {
            ticket: queued.ticket,
            request: queued.request,
            base: queued.base,
            received: 0,
            cancelled: 0,
            resumes_left: queued.resumes_left,
            retried: 0,
        });
        self.stamp = self.hw.vblank_count();
    }

    /// The queued request to chain onto a request that ended just before
    /// `end_lba`: the best-ranked one, if it starts exactly there.
    fn take_chain(&mut self, end_lba: u32) -> Option<Queued> {
        // No owner or lease check: the handler only runs for the data owner,
        // and a lease request aborts the active request before it can end.
        let index = self.select(Some(end_lba))?;
        if self.queue[index]?.request.lba != end_lba {
            return None;
        }
        self.queue[index].take()
    }

    /// Index of the best queued request: most urgent priority first, then
    /// one that continues from `contiguous_with`, then submission order.
    fn select(&self, contiguous_with: Option<u32>) -> Option<usize> {
        let rank = |q: &Queued| -> (Priority, bool, u32) {
            (
                q.request.priority,
                contiguous_with != Some(q.request.lba),
                q.seq,
            )
        };
        let mut best: Option<usize> = None;
        for (index, slot) in self.queue.iter().enumerate() {
            let Some(candidate) = slot else {
                continue;
            };
            let better = match best.and_then(|b| self.queue[b].as_ref()) {
                None => true,
                Some(current) => rank(candidate) < rank(current),
            };
            if better {
                best = Some(index);
            }
        }
        best
    }

    fn enqueue(&mut self, queued: Queued) {
        if let Some(slot) = self.queue.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(queued);
        }
    }

    fn new_ticket(&mut self) -> Ticket {
        self.submitted = self.submitted.wrapping_add(1);
        Ticket(self.submitted)
    }

    fn finish(&mut self, active: Active, outcome: Outcome) {
        if let Some(stats) = self.stats.full() {
            match outcome {
                Outcome::Done => {
                    stats.requests_done = stats.requests_done.wrapping_add(1);
                }
                Outcome::Cancelled => {
                    stats.requests_cancelled = stats.requests_cancelled.wrapping_add(1);
                }
                Outcome::Failed(_) => {
                    stats.requests_failed = stats.requests_failed.wrapping_add(1);
                }
            }
        }
        if RESULTS == 0 {
            self.results_written = if outcome == Outcome::Done {
                ENDED_DONE
            } else {
                ENDED_FAILED
            };
            return;
        }
        self.record(Completion {
            ticket: active.ticket,
            outcome,
            received: active.base + active.received,
        });
    }

    fn record(&mut self, completion: Completion) {
        if RESULTS == 0 {
            return;
        }
        let slot = self.results_written as usize % RESULTS;
        self.results[slot] = Some(completion);
        self.results_written = self.results_written.wrapping_add(1);
    }

    // ------------------------------------------------------------ the source

    /// Whether the CD interrupt source should reach the CPU right now.
    pub fn source_wanted(&self) -> bool {
        match self.owner {
            Owner::Boot | Owner::Audio => false,
            Owner::Data => match self.config.irq_mask_policy {
                IrqMaskPolicy::AlwaysOn => true,
                IrqMaskPolicy::OnlyWhileBusy => {
                    !self.is_idle() || self.queue.iter().any(Option::is_some)
                }
            },
        }
    }

    /// Close the CPU-side CD source. The console handler calls this before it
    /// touches the engine from the foreground, so the handler cannot run
    /// meanwhile; every foreground method ends by opening it again if
    /// [`source_wanted`](Self::source_wanted).
    pub fn close_source(&mut self) {
        self.hw.set_source_enabled(false);
        self.source_open = false;
    }

    /// Record that the source was closed behind the engine's back (by the
    /// console handler, through `I_MASK` directly), so the next
    /// [`sync_source`](Self::sync_source) reopens it.
    pub fn note_source_closed(&mut self) {
        self.source_open = false;
    }

    /// Whether the engine has the source open (its last
    /// [`CdHw::set_source_enabled`] was `true`).
    pub fn is_source_open(&self) -> bool {
        self.source_open
    }

    /// Open or close the source to match [`source_wanted`](Self::source_wanted).
    #[inline(never)]
    pub fn sync_source(&mut self) {
        let wanted = self.source_wanted();
        if wanted != self.source_open {
            self.hw.set_source_enabled(wanted);
            self.source_open = wanted;
        }
    }

    #[inline(always)]
    fn trace(&mut self, kind: u32, value: u8) {
        if H::TRACE {
            let received = self.active.map_or(0, |a| a.received);
            self.hw.trace(
                kind << 24 | (self.phase as u32) << 16 | u32::from(value) << 8 | received & 0xff,
            );
        }
    }
}
