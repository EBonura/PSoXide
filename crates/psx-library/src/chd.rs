//! A CHD copy of an installed disc, made and checked on the player's machine.
//!
//! [`make_beside`] reads a `.cue` and the `.bin` files it names, writes
//! `<stem>.chd` next to the cue in the layout `chdman createcd` uses (each
//! frame a raw 2352-byte sector plus 96 zero subcode bytes, audio stored
//! big-endian, every track padded to four frames, one `CHT2` metadata entry
//! per track), then opens the finished file with the CHD reader and compares
//! its track list and every sector with the bins. A CHD that does not match is
//! deleted, never left behind.
//!
//! The CHD is for the player's own use. Ports built from the player's copy of
//! a game must never upload it anywhere.

use crate::Error;
use chd::metadata::{KnownMetadata, Metadata};
use chd::write::{ChdWriteOptions, ChdWriter};
use chd::Chd;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const SECTOR: u64 = 2352;
const FRAME: usize = 2352 + 96;
const TRACK_PADDING: u32 = 4;

/// One track as it goes into the CHD.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Track {
    number: u8,
    audio: bool,
    /// The bin holding this track's frames.
    file: PathBuf,
    /// First sector of the track's stored frames in `file`.
    first: u64,
    /// Frames stored, pregap included when it is in the file.
    frames: u32,
    /// Pregap sectors before INDEX 01.
    pregap: u32,
    /// Whether the pregap is stored (INDEX 00 in the file) or only disc space (`PREGAP`).
    pregap_stored: bool,
}

impl Track {
    fn metadata(&self) -> String {
        let kind = if self.audio { "AUDIO" } else { "MODE2_RAW" };
        let pgtype = if self.pregap_stored {
            format!("V{kind}")
        } else {
            "MODE1".to_string()
        };
        format!(
            "TRACK:{} TYPE:{kind} SUBTYPE:NONE FRAMES:{} PREGAP:{} PGTYPE:{pgtype} PGSUB:NONE \
             POSTGAP:0",
            self.number, self.frames, self.pregap
        )
    }
}

/// Write `<cue stem>.chd` beside `cue` and check it against the bins. Returns the CHD's path.
///
/// # Errors
///
/// [`Error::Chd`] when the cue cannot be read as a raw (2352-byte) disc, the CHD cannot be
/// written, or the written CHD does not read back as the same disc; [`Error::Io`] when a file
/// cannot be read or written. On any error no `.chd` is left at the destination.
pub fn make_beside(cue: &Path) -> Result<PathBuf, Error> {
    let chd = cue.with_extension("chd");
    make(cue, &chd)?;
    Ok(chd)
}

/// Write `chd` from `cue` and check it, as [`make_beside`] does.
///
/// # Errors
///
/// As [`make_beside`].
pub fn make(cue: &Path, chd: &Path) -> Result<(), Error> {
    let tracks = read_cue(cue)?;
    let part = chd.with_extension("chd.part");
    let result = write(&tracks, &part).and_then(|()| {
        verify_tracks(&tracks, &part)?;
        fs::rename(&part, chd).map_err(|e| Error::io(format!("rename to {}", chd.display()), e))
    });
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// Check that `chd` holds exactly the disc `cue` describes: the same track list and every
/// sector, data and audio, byte for byte.
///
/// # Errors
///
/// [`Error::Chd`] naming the first difference, or [`Error::Io`].
pub fn verify(cue: &Path, chd: &Path) -> Result<(), Error> {
    verify_tracks(&read_cue(cue)?, chd)
}

fn chd_error(what: impl std::fmt::Display) -> Error {
    Error::Chd(what.to_string())
}

fn write(tracks: &[Track], part: &Path) -> Result<(), Error> {
    let at = |e: &dyn std::fmt::Display| chd_error(format!("{}: {e}", part.display()));
    let file =
        File::create(part).map_err(|e| Error::io(format!("create {}", part.display()), e))?;
    let mut out =
        ChdWriter::new(BufWriter::new(file), ChdWriteOptions::cd()).map_err(|e| at(&e))?;
    for track in tracks {
        let mut line = track.metadata().into_bytes();
        line.push(0);
        out.add_metadata(KnownMetadata::CdRomTrack2, line.as_slice(), true)
            .map_err(|e| at(&e))?;
    }
    let mut frame = vec![0u8; FRAME];
    for track in tracks {
        let mut bin = open_at(&track.file, track.first)?;
        for _ in 0..track.frames {
            frame.fill(0);
            bin.read_exact(&mut frame[..SECTOR as usize])
                .map_err(|e| Error::io(format!("read {}", track.file.display()), e))?;
            if track.audio {
                frame[..SECTOR as usize]
                    .chunks_exact_mut(2)
                    .for_each(|pair| pair.swap(0, 1));
            }
            out.write_all(&frame).map_err(|e| at(&e))?;
        }
        frame.fill(0);
        for _ in track.frames..track.frames.div_ceil(TRACK_PADDING) * TRACK_PADDING {
            out.write_all(&frame).map_err(|e| at(&e))?;
        }
    }
    let mut file = out.finish().map_err(|e| at(&e))?;
    file.flush()
        .map_err(|e| Error::io(format!("write {}", part.display()), e))
}

fn open_at(path: &Path, sector: u64) -> Result<BufReader<File>, Error> {
    let mut file =
        File::open(path).map_err(|e| Error::io(format!("read {}", path.display()), e))?;
    file.seek(SeekFrom::Start(sector * SECTOR))
        .map_err(|e| Error::io(format!("seek {}", path.display()), e))?;
    Ok(BufReader::with_capacity(1 << 20, file))
}

/// Open `chd` with the CHD reader and compare it with `tracks` and their bins.
fn verify_tracks(tracks: &[Track], chd: &Path) -> Result<(), Error> {
    let at = |e: &dyn std::fmt::Display| chd_error(format!("{}: {e}", chd.display()));
    let file = File::open(chd).map_err(|e| Error::io(format!("read {}", chd.display()), e))?;
    let mut reader = Chd::open(BufReader::new(file), None).map_err(|e| at(&e))?;
    let metadata = Vec::<Metadata>::try_from(reader.metadata_refs()).map_err(|e| at(&e))?;
    let lines: Vec<String> = metadata
        .iter()
        .filter(|m| m.metatag == KnownMetadata::CdRomTrack2 as u32)
        .map(|m| {
            String::from_utf8_lossy(&m.value)
                .trim_end_matches('\0')
                .to_string()
        })
        .collect();
    let expected: Vec<String> = tracks.iter().map(Track::metadata).collect();
    if lines != expected {
        return Err(at(&format!(
            "track list differs: {lines:?} instead of {expected:?}"
        )));
    }

    let hunk_bytes = reader.header().hunk_size() as usize;
    if !hunk_bytes.is_multiple_of(FRAME) {
        return Err(at(&"hunks are not whole CD frames"));
    }
    let frames_per_hunk = (hunk_bytes / FRAME) as u64;
    let mut hunk = reader.get_hunksized_buffer();
    let mut compressed = Vec::new();
    let mut loaded = None;
    let mut expected = vec![0u8; SECTOR as usize];
    let mut chd_frame = 0u64;
    for track in tracks {
        let mut bin = open_at(&track.file, track.first)?;
        for i in 0..u64::from(track.frames) {
            bin.read_exact(&mut expected)
                .map_err(|e| Error::io(format!("read {}", track.file.display()), e))?;
            let frame = chd_frame + i;
            let hunk_num = u32::try_from(frame / frames_per_hunk).map_err(|e| at(&e))?;
            if loaded != Some(hunk_num) {
                reader
                    .hunk(hunk_num)
                    .and_then(|mut h| h.read_hunk_in(&mut compressed, &mut hunk))
                    .map_err(|e| at(&format!("hunk {hunk_num}: {e}")))?;
                loaded = Some(hunk_num);
            }
            let base = (frame % frames_per_hunk) as usize * FRAME;
            let stored = &hunk[base..base + SECTOR as usize];
            let same = if track.audio {
                stored
                    .chunks_exact(2)
                    .zip(expected.chunks_exact(2))
                    .all(|(s, e)| s[0] == e[1] && s[1] == e[0])
            } else {
                stored == expected.as_slice()
            };
            if !same {
                return Err(at(&format!(
                    "track {} sector {i} differs from {}",
                    track.number,
                    track.file.display()
                )));
            }
        }
        chd_frame += u64::from(track.frames.div_ceil(TRACK_PADDING) * TRACK_PADDING);
    }
    Ok(())
}

/// The tracks of a raw-sector cue sheet, with the bins it names resolved beside it.
fn read_cue(cue: &Path) -> Result<Vec<Track>, Error> {
    let text =
        fs::read_to_string(cue).map_err(|e| Error::io(format!("read {}", cue.display()), e))?;
    parse_cue(&text, cue.parent().unwrap_or(Path::new("")), &|p| {
        fs::metadata(p)
            .map(|m| m.len())
            .map_err(|e| Error::io(format!("read {}", p.display()), e))
    })
    .map_err(|e| match e {
        Error::Chd(what) => chd_error(format!("{}: {what}", cue.display())),
        other => other,
    })
}

/// One track as the cue sheet lists it.
struct CueTrack {
    number: u8,
    audio: bool,
    file: PathBuf,
    pregap: u32,
    index0: Option<u64>,
    index1: Option<u64>,
}

fn parse_cue(
    text: &str,
    dir: &Path,
    file_len: &dyn Fn(&Path) -> Result<u64, Error>,
) -> Result<Vec<Track>, Error> {
    let mut file: Option<PathBuf> = None;
    let mut listed: Vec<CueTrack> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        let word = line.split_ascii_whitespace().next().unwrap_or("");
        match word.to_ascii_uppercase().as_str() {
            "FILE" => {
                let rest = line[4..].trim();
                let name = if let Some(quoted) = rest.strip_prefix('"') {
                    quoted.split('"').next().unwrap_or("")
                } else {
                    rest.split_ascii_whitespace().next().unwrap_or("")
                };
                if !rest.to_ascii_uppercase().ends_with("BINARY") {
                    return Err(chd_error(format!(
                        "only BINARY files are supported: {line}"
                    )));
                }
                file = Some(dir.join(name));
            }
            "TRACK" => {
                let mut parts = line.split_ascii_whitespace().skip(1);
                let number: u8 = parts
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or_else(|| chd_error(format!("bad TRACK line: {line}")))?;
                let audio = match parts.next().map(str::to_ascii_uppercase).as_deref() {
                    Some("AUDIO") => true,
                    Some("MODE2/2352" | "MODE1/2352") => false,
                    _ => {
                        return Err(chd_error(format!(
                            "track {number}: only raw MODE1/2352, MODE2/2352 and AUDIO tracks \
                             are supported"
                        )))
                    }
                };
                let file = file
                    .clone()
                    .ok_or_else(|| chd_error(format!("track {number} comes before any FILE")))?;
                listed.push(CueTrack {
                    number,
                    audio,
                    file,
                    pregap: 0,
                    index0: None,
                    index1: None,
                });
            }
            "INDEX" | "PREGAP" => {
                let track = listed
                    .last_mut()
                    .ok_or_else(|| chd_error(format!("{word} before any TRACK")))?;
                let mut parts = line.split_ascii_whitespace().skip(1);
                if word.eq_ignore_ascii_case("PREGAP") {
                    track.pregap = msf(parts.next().unwrap_or(""))? as u32;
                } else {
                    let index = parts.next().unwrap_or("");
                    let at = msf(parts.next().unwrap_or(""))?;
                    match index {
                        "00" | "0" => track.index0 = Some(at),
                        "01" | "1" => track.index1 = Some(at),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if listed.is_empty() {
        return Err(chd_error("no tracks"));
    }

    let mut tracks = Vec::with_capacity(listed.len());
    for (i, t) in listed.iter().enumerate() {
        let index1 = t
            .index1
            .ok_or_else(|| chd_error(format!("track {} has no INDEX 01", t.number)))?;
        let first = t.index0.unwrap_or(index1);
        if first > index1 {
            return Err(chd_error(format!(
                "track {}: INDEX 00 after INDEX 01",
                t.number
            )));
        }
        if t.index0.is_some() && t.pregap > 0 {
            return Err(chd_error(format!(
                "track {}: both INDEX 00 and PREGAP are not supported",
                t.number
            )));
        }
        // The track's bytes run from its first index to the next track's in the same file.
        let previous_end = i
            .checked_sub(1)
            .map(|p| &listed[p])
            .filter(|p| p.file == t.file);
        if previous_end.is_none() && first != 0 {
            return Err(chd_error(format!(
                "track {} starts {first} sectors into {}; those sectors would be lost",
                t.number,
                t.file.display()
            )));
        }
        let end = match listed.get(i + 1).filter(|n| n.file == t.file) {
            Some(next) => next
                .index0
                .or(next.index1)
                .ok_or_else(|| chd_error(format!("track {} has no INDEX 01", next.number)))?,
            None => {
                let len = file_len(&t.file)?;
                if len % SECTOR != 0 {
                    return Err(chd_error(format!(
                        "{} is not whole 2352-byte sectors",
                        t.file.display()
                    )));
                }
                len / SECTOR
            }
        };
        if end <= index1 {
            return Err(chd_error(format!("track {} has no sectors", t.number)));
        }
        let frames = u32::try_from(end - first)
            .map_err(|_| chd_error(format!("track {} is too long", t.number)))?;
        tracks.push(Track {
            number: t.number,
            audio: t.audio,
            file: t.file.clone(),
            first,
            frames,
            pregap: if t.index0.is_some() {
                (index1 - first) as u32
            } else {
                t.pregap
            },
            pregap_stored: t.index0.is_some() && index1 > first,
        });
    }
    Ok(tracks)
}

/// `MM:SS:FF` as a sector count.
fn msf(text: &str) -> Result<u64, Error> {
    let parts: Vec<u64> = text
        .split(':')
        .map(|p| p.parse::<u64>())
        .collect::<Result<_, _>>()
        .map_err(|_| chd_error(format!("bad time {text:?}")))?;
    match parts.as_slice() {
        [m, s, f] if *s < 60 && *f < 75 => Ok((m * 60 + s) * 75 + f),
        _ => Err(chd_error(format!("bad time {text:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn len(_: &Path) -> Result<u64, Error> {
        Ok(1000 * SECTOR)
    }

    #[test]
    fn one_bin_with_an_audio_track_keeps_its_pregap_in_the_file() {
        let tracks = parse_cue(
            "FILE \"Game (repo).bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n\
             \x20 TRACK 02 AUDIO\n    INDEX 00 00:08:00\n    INDEX 01 00:10:00\n",
            Path::new("/lib"),
            &len,
        )
        .unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!((tracks[0].first, tracks[0].frames), (0, 600));
        assert_eq!(
            tracks[1].metadata(),
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:400 PREGAP:150 PGTYPE:VAUDIO PGSUB:NONE \
             POSTGAP:0"
        );
        assert_eq!(tracks[1].file, Path::new("/lib/Game (repo).bin"));
    }

    #[test]
    fn a_pregap_directive_is_not_stored() {
        let tracks = parse_cue(
            "FILE a.bin BINARY\n TRACK 01 MODE2/2352\n INDEX 01 00:00:00\n\
             FILE b.bin BINARY\n TRACK 02 AUDIO\n PREGAP 00:02:00\n INDEX 01 00:00:00\n",
            Path::new(""),
            &len,
        )
        .unwrap();
        assert_eq!((tracks[1].pregap, tracks[1].pregap_stored), (150, false));
        assert_eq!(tracks[1].frames, 1000);
    }

    #[test]
    fn cooked_tracks_and_lost_sectors_are_refused() {
        let cooked = "FILE a.iso BINARY\n TRACK 01 MODE1/2048\n INDEX 01 00:00:00\n";
        assert!(parse_cue(cooked, Path::new(""), &len).is_err());
        let late = "FILE a.bin BINARY\n TRACK 01 MODE2/2352\n INDEX 01 00:02:00\n";
        assert!(parse_cue(late, Path::new(""), &len).is_err());
    }

    #[test]
    fn a_made_chd_reads_back_as_its_bin() {
        let dir = std::env::temp_dir().join(format!("psx-library-chd-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut bin = Vec::new();
        for n in 0u32..(300 + 150 + 97) {
            bin.extend((0..SECTOR as u32).map(|i| (i.wrapping_mul(31) ^ n.wrapping_mul(7)) as u8));
        }
        fs::write(dir.join("g.bin"), &bin).unwrap();
        let cue = dir.join("g.cue");
        fs::write(
            &cue,
            "FILE \"g.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n\
             \x20 TRACK 02 AUDIO\n    INDEX 00 00:04:00\n    INDEX 01 00:06:00\n",
        )
        .unwrap();
        let chd = make_beside(&cue).unwrap();
        verify(&cue, &chd).unwrap();
        // A changed sector is caught.
        bin[SECTOR as usize * 400 + 5] ^= 1;
        fs::write(dir.join("g.bin"), &bin).unwrap();
        assert!(verify(&cue, &chd).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
