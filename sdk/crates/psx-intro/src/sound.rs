//! The scene's sound, made by the sound chip alone: two single cycles of 64 bytes, its noise
//! source, envelopes and hall. The lamp is a chord held in doubt (C, G, F); the first drop turns
//! it to C major; the last lets it go.

use psx_spu::{
    set_noise_clock, set_reverb_depth, stop_reverb, Adsr, Pitch, ReverbArea, ReverbInput,
    ReverbPreset, Spu, SpuAddr, Voice, Volume, WordAligned,
};

use crate::data::{REED, SINE};
use crate::timing::{FAINT, FIRST, FRAMES, LAST};

const SINE_AT: SpuAddr = SpuAddr::new(0x1010);
const REED_AT: SpuAddr = SpuAddr::new(0x1010 + SINE.len() as u32);
#[cfg_attr(
    target_arch = "mips",
    link_section = ".rodata.boot_inner.psx_intro.sound.SINE_BYTES"
)]
static SINE_BYTES: WordAligned<{ SINE.len() }> = WordAligned::new(SINE);
#[cfg_attr(
    target_arch = "mips",
    link_section = ".rodata.boot_inner.psx_intro.sound.REED_BYTES"
)]
static REED_BYTES: WordAligned<{ REED.len() }> = WordAligned::new(REED);

/// The highest voice plays noise.
const NOISE: u8 = 23;
const ALL: u32 = 0x00ff_ffff;
const HALL: i16 = 0x2800;
const LOUD: i16 = 64;

#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.sound.setup"
)]
pub fn setup(spu: &mut Spu) {
    let _ = spu.upload_adpcm(SINE_AT, SINE_BYTES.as_bytes());
    let _ = spu.upload_adpcm(REED_AT, REED_BYTES.as_bytes());
    let hall = ReverbPreset::HALL;
    let _ = spu.start_reverb(
        ReverbArea::top_of_ram(hall.work_bytes),
        &hall,
        ReverbInput::ALL_VOICES,
        HALL,
    );
    Voice::set_noise_mask(1 << NOISE);
}

#[derive(Clone, Copy)]
enum Kind {
    /// A struck bar: at once, then dying away; the number is how slowly.
    Bell(u16),
    /// A held reed that swells in; the number is how slowly.
    Reed(u16),
    /// A held sine that swells in.
    Low(u16),
    /// Noise that swells in.
    Wind(u16),
}
use Kind::{Bell, Low, Reed, Wind};

/// Picture, voice, kind, pitch in hertz, level left and right (of 128).
type Note = (i32, u8, Kind, u16, u8, u8);

const NOTES: [Note; 23] = [
    (0, 0, Low(12), 65, 100, 100),
    (0, 1, Reed(14), 131, 38, 24),
    (0, 2, Reed(14), 196, 20, 34),
    (4, 3, Reed(14), 262, 28, 16),
    (8, 4, Reed(14), 349, 12, 26),
    (0, NOISE, Wind(15), 0, 12, 12),
    (FIRST.0, 5, Bell(8), 620, 120, 100),
    (FIRST.0, 6, Bell(9), 98, 120, 120),
    (FIRST.0 + 2, 8, Reed(12), 330, 18, 26),
    (FIRST.0 + 2, 9, Reed(12), 523, 12, 10),
    (FIRST.0 + 3, 10, Bell(10), 1047, 26, 34),
    (FIRST.0 + 7, 11, Bell(10), 1568, 22, 16),
    (FIRST.0 + 12, 12, Bell(10), 2093, 12, 20),
    (FAINT[0].0, 13, Bell(8), 2637, 5, 12),
    (FAINT[1].0, 14, Bell(8), 2093, 12, 5),
    (FAINT[2].0, 13, Bell(8), 2349, 5, 12),
    (LAST.0, 15, Bell(8), 440, 110, 120),
    (LAST.0, 16, Bell(9), 82, 125, 125),
    (LAST.0 + 3, 17, Bell(10), 1047, 20, 14),
    // The chord again, falling, as the ring takes the names.
    (LAST.0 + 12, 18, Bell(10), 784, 12, 22),
    (LAST.0 + 22, 19, Bell(10), 659, 20, 12),
    (LAST.0 + 32, 20, Bell(10), 523, 14, 18),
    (LAST.0 + 32, 21, Bell(10), 262, 26, 26),
];

/// Sound of picture `f`.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.sound.frame"
)]
pub fn frame(f: i32) {
    let mut keys = 0;
    for &(at, voice, kind, hertz, left, right) in &NOTES {
        if at != f {
            continue;
        }
        let v = Voice::new(voice);
        let level = |x: u8| Volume(i16::from(x) * LOUD);
        v.set_volume(level(left), level(right));
        // Lower: attack shift in bits 10 to 14, sustain at the top. Upper: sustain falling by a
        // share of itself (or held), and a soft release.
        let (address, base, lower, upper) = match kind {
            Bell(slow) => (SINE_AT, 1575, 0x000f, 0xc02c | slow << 8),
            Low(slow) => (SINE_AT, 1575, 0x000f | slow << 10, 0x1f2c),
            Reed(slow) => (REED_AT, 394, 0x000f | slow << 10, 0x1f2c),
            Wind(slow) => (SINE_AT, 1575, 0x000f | slow << 10, 0x1f2a),
        };
        v.set_start_addr(address);
        v.set_loop_addr(address);
        v.set_adsr(Adsr { lower, upper });
        let pitch = u32::from(hertz) * 4096 / base;
        v.set_pitch(Pitch::raw(pitch.clamp(1, 0x3fff) as u16));
        keys |= v.mask();
    }
    if keys != 0 {
        Voice::start(keys);
    }
    set_noise_clock((12 - f / 30).max(8) as u8, 0);
    // The F gives way to the E as the first drop lands; the rest lets go under the last.
    if f == FIRST.0 {
        Voice::release(1 << 4 | 1 << NOISE);
    }
    if f == LAST.0 + 16 {
        Voice::release(0b11_0000_1111);
    }
    // A drop's note climbs as its bubble closes.
    for (at, voice, hertz) in [(FIRST.0, 5, 620), (LAST.0, 15, 440)] {
        if (at..at + 7).contains(&f) {
            let h = hertz + hertz * (f - at) * (f - at) / 30;
            Voice::new(voice).set_pitch(Pitch::raw((h * 4096 / 1575) as u16));
        }
    }
    if f == FRAMES - 26 {
        Voice::release(ALL);
    }
    // The hall dies with the picture.
    let left = FRAMES - 2 - f;
    if left < 24 {
        set_reverb_depth((i32::from(HALL) * left.max(0) / 24) as i16);
    }
}

/// `left` of 8 of the sound, for a scene cut short.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.sound.fade"
)]
pub fn fade(left: i32) {
    set_reverb_depth((i32::from(HALL) * left / 8) as i16);
    if left == 7 {
        for voice in 0..=NOISE {
            // Straight down in a few pictures, whatever the note was doing.
            Voice::new(voice).set_adsr(Adsr {
                lower: 0x000f,
                upper: 0x1f08,
            });
        }
        Voice::release(ALL);
    }
}

/// Every voice, the noise and the hall off.
#[cfg_attr(
    target_arch = "mips",
    link_section = ".text.boot_inner.psx_intro.sound.silence"
)]
pub fn silence() {
    Voice::release(ALL);
    for voice in 0..=NOISE {
        Voice::new(voice).set_volume(Volume(0), Volume(0));
    }
    Voice::set_noise_mask(0);
    stop_reverb();
}
