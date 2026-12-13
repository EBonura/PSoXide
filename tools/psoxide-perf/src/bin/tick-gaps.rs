//! Compare stretches without a display flip in two existing gate `--tick-log` files.
//! Run `tick-gaps BEFORE.csv AFTER.csv [--scene COLUMN] [--min-ticks 40]`.
//! Use a watched RAM column as the scene ID to match the entry and exit of each gap.
//! Supply logs from the same journey and pad settings. Each gap starts at the
//! first unflipped tick and excludes the next flip. These pauses can also be
//! intentional holds. This diagnostic cannot establish the cause or prove a
//! journey passed. Exit 1 if any matched gap grew, 2 for incomparable inputs.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::process::ExitCode;

#[derive(Debug, Default)]
struct Gap {
    step: u64,
    start: u64,
    ticks: u64,
    instructions: u64,
    scenes: Option<(u64, u64)>,
}

struct Log {
    gaps: Vec<Gap>,
    last_step: u64,
}

// Tick logs have a fixed numeric prefix and optional watched words. Read
// one line at a time so a long replay costs only one record per long pause.
fn read_log(mut reader: impl BufRead, scene: Option<&str>, min_ticks: u64) -> Result<Log, String> {
    let mut line = String::new();
    let mut read = |line: &mut String| {
        line.clear();
        reader.read_line(line).map_err(|e| e.to_string())
    };
    read(&mut line)?;
    let columns: Vec<_> = line.trim_end().split(',').collect();
    if !columns.starts_with(&[
        "boot",
        "tick",
        "step",
        "bus_cycles",
        "cycle_delta",
        "cpu_delta",
        "flipped",
        "polls",
    ]) {
        return Err("expected gate tick log columns".into());
    }
    let scene_index = if let Some(name) = scene {
        let mut matches = columns
            .iter()
            .copied()
            .enumerate()
            .skip(8)
            .filter(|(_, col)| *col == name);
        let (i, _) = matches
            .next()
            .ok_or_else(|| format!("missing scene column {name}"))?;
        if matches.next().is_some() {
            return Err(format!("duplicate scene column {name}"));
        }
        Some(i)
    } else {
        None
    };
    let mut log = Log {
        gaps: Vec::new(),
        last_step: 0,
    };
    let mut gap = Gap::default();
    let mut tick = 0;
    let mut row = vec![0u64; columns.len()];
    while read(&mut line)? != 0 {
        tick += 1;
        let mut fields = line.trim_end().split(',');
        for value in &mut row {
            *value = fields
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| format!("invalid row at tick {tick}"))?;
        }
        if fields.next().is_some() {
            return Err(format!("extra columns at tick {tick}"));
        }
        if row[0] != 1 || row[1] != tick {
            return Err(format!(
                "expected one boot with consecutive ticks at tick {tick}"
            ));
        }
        log.last_step = row[2];
        let id = scene_index.map(|i| row[i]);
        match row[6] {
            0 => {
                if gap.ticks == 0 {
                    gap.step = log.last_step;
                    gap.start = tick;
                    gap.scenes = id.map(|s| (s, s));
                }
                if let (Some(pair), Some(s)) = (&mut gap.scenes, id) {
                    pair.1 = s;
                }
                gap.ticks += 1;
                gap.instructions = gap
                    .instructions
                    .checked_add(row[5])
                    .ok_or_else(|| format!("instruction total overflow at tick {tick}"))?;
            }
            1 => {
                if gap.ticks >= min_ticks {
                    log.gaps.push(gap);
                }
                gap = Gap::default();
            }
            _ => return Err(format!("invalid flipped flag at tick {tick}")),
        }
    }
    if gap.ticks >= min_ticks {
        return Err(format!("unfinished pause from tick {}", gap.start));
    }
    if log.gaps.is_empty() {
        return Err(format!("no completed pauses of at least {min_ticks} ticks"));
    }
    Ok(log)
}

fn compare(before: &Log, after: &Log) -> Result<bool, String> {
    if before.last_step != after.last_step || before.gaps.len() != after.gaps.len() {
        return Err(format!(
            "different final steps ({} vs {}) or gap counts ({} vs {})",
            before.last_step,
            after.last_step,
            before.gaps.len(),
            after.gaps.len()
        ));
    }
    let pairs = before.gaps.iter().zip(&after.gaps);
    for (a, b) in pairs.clone() {
        if (a.step, a.scenes) != (b.step, b.scenes) {
            return Err(format!(
                "unmatched pauses at ticks {} and {} (steps {} and {})",
                a.start, b.start, a.step, b.step
            ));
        }
    }
    let (mut old, mut new, mut slower) = (0, 0, 0);
    for (a, b) in pairs {
        let scene = a
            .scenes
            .map_or_else(String::new, |(x, y)| format!(" scene {x}->{y}"));
        let delta = i128::from(b.ticks) - i128::from(a.ticks);
        println!(
            "step {}{} start {}->{} ticks {}->{} ({:+}) instructions {}->{}",
            a.step,
            scene,
            a.start,
            b.start,
            a.ticks,
            b.ticks,
            delta,
            a.instructions,
            b.instructions
        );
        old += a.ticks;
        new += b.ticks;
        slower += usize::from(delta > 0);
    }
    println!(
        "total pause ticks {old}->{new}, {slower} of {} longer",
        before.gaps.len()
    );
    Ok(slower != 0)
}

fn run() -> Result<bool, String> {
    const USAGE: &str = "usage: tick-gaps BEFORE.csv AFTER.csv [--scene COLUMN] [--min-ticks N]";
    let mut args = std::env::args().skip(1);
    let before = args.next().ok_or(USAGE)?;
    let after = args.next().ok_or(USAGE)?;
    let mut scene = None;
    let mut min_ticks = 40;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(USAGE)?;
        match flag.as_str() {
            "--scene" => scene = Some(value),
            "--min-ticks" => min_ticks = value.parse().ok().filter(|n| *n > 0).ok_or(USAGE)?,
            _ => return Err(USAGE.into()),
        }
    }
    let load = |path: &str| {
        File::open(path)
            .map_err(|e| e.to_string())
            .and_then(|file| read_log(BufReader::new(file), scene.as_deref(), min_ticks))
            .map_err(|e| format!("{path}: {e}"))
    };
    compare(&load(&before)?, &load(&after)?)
}

fn main() -> ExitCode {
    match run() {
        Ok(slower) => ExitCode::from(u8::from(slower)),
        Err(e) => {
            eprintln!("tick-gaps: {e}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;

    fn log(flips: &str) -> String {
        let mut csv =
            String::from("boot,tick,step,bus_cycles,cycle_delta,cpu_delta,flipped,polls,F,S\n");
        for (i, bit) in flips.chars().enumerate() {
            writeln!(csv, "1,{},7,123,12,9,{bit},0,6,8", i + 1).unwrap();
        }
        csv
    }

    #[test]
    fn longer_pause_cannot_hide_behind_a_shorter_total() {
        let old = read_log(log("001000001").as_bytes(), Some("S"), 2).unwrap();
        let new = read_log(log("0001001").as_bytes(), Some("S"), 2).unwrap();
        assert_eq!(old.gaps[0].scenes, Some((8, 8)));
        assert_eq!(old.gaps[1].instructions, 45);
        assert_eq!(new.gaps[1].start, 5);
        assert!(compare(&old, &new).unwrap());
        assert!(!compare(&old, &old).unwrap());
    }

    #[test]
    fn mismatched_and_incomplete_routes_are_refused() {
        let csv = log("001001");
        let read = |s: &str| read_log(s.as_bytes(), Some("S"), 2);
        let old = read(&csv).unwrap();
        for altered in [
            log("001"),
            csv.replacen(",6,8", ",6,9", 1),
            csv.replacen(",7,", ",8,", 1),
        ] {
            assert!(compare(&old, &read(&altered).unwrap()).is_err());
        }
        for bad in [
            log("00100"),
            log("011"),
            log("002"),
            csv.replace("1,2,7", "1,3,7"),
            csv.replace("1,2,7", "2,2,7"),
            csv.replace(",6,8", ",6"),
            csv.replace(",6,8", ",6,8,9"),
            csv.replace(",F,S", ",S,S"),
            csv.replace(",S", ",X"),
        ] {
            assert!(read(&bad).is_err());
        }
    }
}
