#![feature(optimize_attribute)]
#![allow(dead_code, unused_imports, static_mut_refs)]
use std::{
    cell::RefCell,
    panic::{catch_unwind, AssertUnwindSafe},
};
mod new_cs;
mod new_hl;
mod old_cs;
mod old_hl;
mod sfx;
mod shared;
mod spu;
#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Init,
    Write(u32, u16),
    Upload(u32, Vec<u8>),
    State(Vec<u64>),
    Return(u16),
}
thread_local! {static TRACE:RefCell<Vec<Op>>=const {RefCell::new(Vec::new())};}
fn record(op: Op) {
    TRACE.with(|t| t.borrow_mut().push(op));
}
fn take() -> Vec<Op> {
    TRACE.with(|t| std::mem::take(&mut *t.borrow_mut()))
}
fn audio(rate: u32, blocks: u32) -> Vec<u8> {
    let mut p = Vec::from(*b"PSAU");
    p.extend(1u16.to_le_bytes());
    p.extend(3u16.to_le_bytes());
    p.extend((20 + 16 * blocks).to_le_bytes());
    p.extend([1, 1, 0, 0]);
    p.extend(rate.to_le_bytes());
    p.extend((28 * blocks).to_le_bytes());
    p.extend(blocks.to_le_bytes());
    p.extend(u32::MAX.to_le_bytes());
    for n in 0..blocks {
        p.extend([n as u8; 16]);
    }
    p
}
fn bank(samples: &[Vec<u8>]) -> Vec<u8> {
    let mut p = Vec::from(*b"HSFX");
    p.extend((samples.len() as u32).to_le_bytes());
    let mut offset = 8 + 8 * samples.len();
    for s in samples {
        p.extend((offset as u32).to_le_bytes());
        p.extend((s.len() as u32).to_le_bytes());
        offset += s.len();
    }
    for s in samples {
        p.extend(s);
    }
    p
}
macro_rules! snapshot {
    ($m:ident) => {
        record(Op::State($m::snapshot()));
    };
}
macro_rules! scenario {
    ($m:ident,$pack:expr) => {{
        take();
        unsafe {
            $m::reset();
            record(Op::Return($m::init_from_pack($pack) as u16));
            snapshot!($m);
            let dialogue = bank(
                &(0..105)
                    .map(|i| audio([8000, 11025, 22050, 44100, 65536][i % 5], i as u32 % 9 + 1))
                    .collect::<Vec<_>>(),
            );
            record(Op::Return($m::load_dialogue_pack(&dialogue) as u16));
            snapshot!($m);
            $m::set_ear([100, -30, 20]);
            for id in 0..100u8 {
                $m::play(id);
                $m::play_vol(id, id as u16 % 5);
                $m::play_world(id, [id as i32 * 20, 10, -10]);
                $m::play_at(
                    id,
                    if id % 7 == 0 {
                        -1
                    } else {
                        id as i32 * id as i32
                    },
                );
                record(Op::Return($m::play_voice(id, 0)));
                record(Op::Return($m::voice_ticks(id)));
                record(Op::Return($m::play_voice_world(id, [0, 0, 0])));
                record(Op::Return($m::play_voice_authored(
                    id,
                    [id as i32 * 100, 0, 0],
                    id,
                    id % 8 | 8,
                )));
                $m::play_map(id);
                $m::play_map_vol(id, 0);
                $m::play_map_world(id, [0, 100, 0]);
                $m::play_map_authored(id, [200, 0, 0], 80, id % 8);
                snapshot!($m);
            }
            $m::charger_stop();
            $m::stop_dialogue();
            snapshot!($m);
            record(Op::Return($m::load_dialogue_pack(b"bad") as u16));
            snapshot!($m);
            record(Op::Return($m::load_dialogue_pack(&dialogue) as u16));
            $m::play_voice(1, 1);
            record(Op::Return($m::load_dialogue_pack(&dialogue) as u16));
            snapshot!($m);
            $m::stop_map_loops();
            $m::stop_all();
            snapshot!($m);
        }
        take()
    }};
}
macro_rules! malformed {
    ($m:ident,$pack:expr,$dialogue:expr) => {{
        take();
        unsafe {
            $m::reset();
            $m::init_from_pack(&bank(&[audio(22050, 2)]));
        }
        take();
        let result = catch_unwind(AssertUnwindSafe(|| unsafe {
            if $dialogue {
                $m::load_dialogue_pack($pack)
            } else {
                $m::init_from_pack($pack)
            }
        }));
        unsafe {
            snapshot!($m);
        }
        (result.ok(), take())
    }};
}
thread_local! {static ENDED: std::cell::Cell<u16> = const { std::cell::Cell::new(0) };}

// New API, independent of the frozen single-speaker comparisons below.
fn speech_registers() {
    use psx_hw::spu::mask::{KEY_OFF_LO, KEY_ON_LO};
    let pack = bank(&[audio(22050, 2)]);
    let mut state = shared::Hsfx::<1, 1, 2>::new();
    // SAFETY: This test owns the scratch driver's only SPU and its recorders.
    unsafe {
        let mut spu = spu::Spu::bare();
        state.reserve_pool_tail(2);
        assert_eq!(state.init_from_pack(&mut spu, &pack), 1);
        assert_eq!(state.load_dialogue_pack(&mut spu, &pack), 1);
        take();
        assert_ne!(state.play_voice_world_owned(0, [0; 3], 7), 0);
        assert_eq!(state.speech_voice(), 15);
        assert_ne!(state.play_voice_world_owned(0, [0; 3], 8), 0);
        assert_eq!(state.speech_voice(), 1);
        assert_eq!(state.play_voice_world_owned(0, [0; 3], u16::MAX), 0);
        state.play_map(0);
        state.play_map(0);
        ENDED.set(1 << 1);
        state.play_map(0);
        ENDED.set(0);
        let keys: Vec<_> = take()
            .into_iter()
            .filter_map(|op| match op {
                Op::Write(KEY_ON_LO, value) => Some(value),
                _ => None,
            })
            .collect();
        assert_eq!(keys, [1 << 15, 2, 1, 1, 2]);
        state.stop_speech(8);
        assert!(take().is_empty(), "the pool owns voice 1 again");
        state.stop_speech(7);
        assert!(take().contains(&Op::Write(KEY_OFF_LO, 1 << 15)));
        ENDED.set(1 << 1);
        state.play_voice_world_owned(0, [0; 3], 9);
        state.play_voice_world_owned(0, [0; 3], 10);
        ENDED.set(0);
        take();
        state.load_dialogue_pack(&mut spu, &pack);
        let trace = take();
        let off = trace
            .iter()
            .position(|op| *op == Op::Write(KEY_OFF_LO, 0x8002))
            .unwrap();
        let upload = trace
            .iter()
            .position(|op| matches!(op, Op::Upload(..)))
            .unwrap();
        assert!(off < upload);
    }
}

fn silent_slots() {
    let mut m = audio(5000, 1);
    m[33] = 1;
    assert!(shared::is_silent_marker(&m));
    for i in 0..48 {
        let mut changed = m.clone();
        changed[i] ^= 1;
        assert!(!shared::is_silent_marker(&changed));
    }
    let mut other = m.clone();
    other[47] = 1;
    let pack = bank(&[m.clone(), other, m.clone(), m.clone()]);
    let mut state = shared::Hsfx::<4, 1, 2>::new();
    let uploads = || {
        take()
            .into_iter()
            .filter_map(|op| match op {
                Op::Upload(addr, bytes) => Some((addr, bytes)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // SAFETY: the harness owns this SPU. Core and dialogue are serialized.
    unsafe {
        let mut spu = spu::Spu::bare();
        take();
        assert_eq!(state.init_from_pack(&mut spu, &pack), 4);
        let normal = uploads();
        assert_eq!(normal.len(), 8);
        assert_eq!(state.init_from_compact_pack(&mut spu, &pack), 4);
        let packed = uploads();
        assert_eq!(packed, normal[..6]);
        let ids = state.snapshot();
        assert_eq!(&ids[..4], &[0x1010, 0x1030, 0x1010, 0x1050]);
        assert_eq!(&ids[4..8], &[5000; 4]);
        assert_eq!(ids[8], 4);
        assert_eq!(state.load_dialogue_pack(&mut spu, &pack), 4);
        let dialogue = uploads();
        assert_eq!(dialogue.len(), 8);
        assert_eq!(dialogue[0].0, 0x1010 + 3 * 32);
        let fresh = bank(&[audio(22050, 3), m.clone(), m.clone(), m]);
        assert_eq!(state.init_from_compact_pack(&mut spu, &fresh), 4);
        let reloaded = uploads();
        assert_eq!(reloaded.len(), 6);
        assert_eq!(reloaded[2].0, 0x1010 + 64);
        assert_eq!(&state.snapshot()[..4], &[0x1010, 0x1050, 0x1050, 0x1070]);
    }
}

fn core_references() {
    let mut looping = audio(22050, 1);
    looping[33] = 3;
    let core = bank(&[audio(11025, 2), looping, audio(16000, 1)]);
    let mut pack = bank(&[audio(22050, 1), vec![], audio(8000, 1)]);
    let mut state = shared::Hsfx::<3, 1, 2, 1>::new();
    // SAFETY: one scratch driver, and no concurrent users.
    unsafe {
        let mut spu = spu::Spu::bare();
        assert_eq!(state.init_from_compact_pack(&mut spu, &core), 3);
        for tag in [
            0x80000101u32,
            0x80000102,
            0x80000103,
            0x81000100,
            0x80000000,
            0,
        ] {
            pack[16..20].copy_from_slice(&tag.to_le_bytes());
            assert_eq!(state.load_compact_dialogue_pack(&mut spu, &pack), 1);
        }
        pack[16..20].copy_from_slice(&0x80000100u32.to_le_bytes());
        assert_eq!(state.load_dialogue_pack(&mut spu, &pack), 1);
        take();
        assert_eq!(state.load_compact_dialogue_pack(&mut spu, &pack), 3);
        let writes: Vec<_> = take()
            .into_iter()
            .filter_map(|op| match op {
                Op::Upload(addr, _) => Some(addr),
                _ => None,
            })
            .collect();
        assert_eq!(writes, [0x1080, 0x1090, 0x10a0, 0x10b0]);
        assert_eq!(state.voice_ticks(1), 1);
        assert_eq!(state.sample_for_test(1), Some((0x1010, 11025)));
        assert_eq!(state.sample_for_test(2), Some((0x10a0, 8000)));
    }
}

// A room can share immutable sounds on both sides of each 32-slot boundary.
// Loading another profile must also remove eligibility for a former one-shot.
fn shared_profile_reload() {
    const SLOTS: usize = 91;
    const WORDS: usize = SLOTS.div_ceil(32);
    let mut sounds: Vec<_> = (0..SLOTS).map(|i| audio(8000 + i as u32, 1)).collect();
    let slots = [23usize, 31, 32, 36, 63, 64, 68, 89];
    let mut room = bank(&vec![Vec::new(); slots.len()]);
    for (i, &slot) in slots.iter().enumerate() {
        let tag = 0x8000_0000 | (((i + 1) as u32) << 8) | slot as u32;
        room[8 + i * 8..12 + i * 8].copy_from_slice(&tag.to_le_bytes());
    }
    let mut state = shared::Hsfx::<SLOTS, 47, 48, WORDS>::new();
    // SAFETY: the scratch driver records all uploads on this thread.
    unsafe {
        let mut spu = spu::Spu::bare();
        for (flag, prefix) in [(1, slots.len()), (3, 6), (1, slots.len())] {
            sounds[68][33] = flag;
            assert_eq!(
                state.init_from_compact_pack(&mut spu, &bank(&sounds)),
                SLOTS
            );
            let core = state.snapshot();
            take();
            assert_eq!(state.load_compact_dialogue_pack(&mut spu, &room), prefix);
            assert!(!take().iter().any(|op| matches!(op, Op::Upload(..))));
            for (i, &slot) in slots[..prefix].iter().enumerate() {
                assert_eq!(state.voice_ticks(i as u8), i as u16 + 1);
                assert_eq!(
                    state.sample_for_test(i as u8),
                    Some((core[slot] as u32, 8000 + slot as u32))
                );
            }
        }
    }
}

fn main() {
    shared_profile_reload();
    core_references();
    silent_slots();
    speech_registers();
    std::panic::set_hook(Box::new(|_| {}));
    let full = bank(
        &(0..85)
            .map(|i| audio([8000, 11025, 22050, 44100][i % 4], i as u32 % 7 + 1))
            .collect::<Vec<_>>(),
    );
    let a = scenario!(old_hl, &full);
    let b = scenario!(new_hl, &full);
    assert_eq!(a, b, "HL complete playback/register/state trace");
    let count_hl = a.len();
    let a = scenario!(old_cs, &full);
    let b = scenario!(new_cs, &full);
    assert_eq!(a, b, "CS complete playback/register/state trace");
    let count_cs = a.len();
    let mut cases = vec![
        vec![],
        b"junk".to_vec(),
        b"HSFX\x01\0\0\0".to_vec(),
        bank(&[audio(22050, 1), b"bad".to_vec(), audio(22050, 2)]),
        bank(&[audio(22050, 32511), audio(22050, 10)]),
        bank(&[audio(22050, 32512)]),
    ];
    let valid = bank(&[audio(22050, 1)]);
    for len in 8..valid.len() {
        cases.push(valid[..len].to_vec());
    }
    let mut over = bank(&[audio(22050, 1)]);
    over[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    cases.push(over);
    for (i, p) in cases.iter().enumerate() {
        for dialogue in [false, true] {
            let a = malformed!(old_hl, p, dialogue);
            let b = malformed!(new_hl, p, dialogue);
            assert_eq!(a, b, "HL malformed case{i} dialogue{dialogue}");
            let a = malformed!(old_cs, p, dialogue);
            let b = malformed!(new_cs, p, dialogue);
            assert_eq!(a, b, "CS malformed case{i} dialogue{dialogue}");
        }
    }
    assert!(malformed!(old_hl, b"HSFX\x01\0\0\0", false).0.is_none());
    println!("PASS HL {count_hl} and CS {count_cs} ordered register/upload/state observations; {} malformed/partial/bounds cases per bank and game; legacy directory panic reproduced",cases.len());
}
