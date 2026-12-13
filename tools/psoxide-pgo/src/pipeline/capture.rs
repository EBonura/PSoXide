//! Optional local snapshots for rescoring a measured run without emulation.
//! Write the manifest last. A partial copy is never a completed measurement.
use super::{
    first_poll, fnv1a, fs, read_route_log, summarize, MeasureLogs, Measurement, Options, Path,
    ProfileStart, Report, Result, Run, TICK_SAMPLE_INTERVAL,
};
use serde_json::{json, Value};

fn checksums(logs: &MeasureLogs, icache: bool, single_pass: bool) -> Result<Vec<u64>> {
    logs.files(icache)
        .filter(|path| !single_pass || **path != logs.locate)
        .map(|path| Ok(fnv1a(&fs::read(path)?)))
        .collect()
}

pub(super) fn save(
    dir: &Path,
    logs: &MeasureLogs,
    data: &Measurement,
    image: &Path,
    spec: &Run,
    options: &Options,
) -> Result<()> {
    let report = &data.report;
    let meta = json!({
        "version": if options.single_pass {2} else {1}, "interval": TICK_SAMPLE_INTERVAL,
        "image": image.to_string_lossy(), "tape": spec.tape.as_ref().map(|p|p.to_string_lossy()),
        "window": data.polls, "original_wait_ranges": options.wait_ranges,
        "words": data.words, "icache": data.icache_lines,
        "instructions": report.instructions, "cycles": report.cycles,
        "polls": report.polls, "hashes": report.hashes,
        "checksums": checksums(logs,data.icache_lines,options.single_pass)?,
    });
    let checksum = fnv1a(&serde_json::to_vec(&meta)?);
    fs::write(
        dir.join("measurement.json"),
        serde_json::to_vec_pretty(&json!({"data":meta,"checksum":checksum}))?,
    )?;
    Ok(())
}

pub(super) fn read(options: &Options, dir: &Path) -> Result<()> {
    let manifest: Value = serde_json::from_slice(&fs::read(dir.join("measurement.json"))?)?;
    let meta = &manifest["data"];
    if manifest["checksum"].as_u64() != Some(fnv1a(&serde_json::to_vec(meta)?)) {
        return Err("saved measurement metadata has changed".into());
    }
    let single_pass = meta["version"] == 2;
    if (!single_pass && meta["version"] != 1) || meta["interval"] != TICK_SAMPLE_INTERVAL {
        return Err("incompatible measurement version or sample interval".into());
    }
    let logs = MeasureLogs::paths(|name| dir.join(name));
    let icache_lines = serde_json::from_value(meta["icache"].clone())?;
    if json!(checksums(&logs, icache_lines, single_pass)?) != meta["checksums"] {
        return Err("saved measurement logs have changed".into());
    }
    let polls: (u64, u64) = serde_json::from_value(meta["window"].clone())?;
    if let Some(original) = meta.get("original_wait_ranges") {
        if *original != json!(options.wait_ranges) {
            eprintln!("psoxide-pgo: wait ranges differ from capture, recalculating work and wait");
        }
    }
    let start = if single_pass {
        eprintln!("psoxide-pgo: single-pass capture, no independent start check");
        ProfileStart::Poll(polls.0)
    } else {
        let ticks = read_route_log(&logs.locate)?;
        let index = first_poll(&ticks, polls.0)?;
        ProfileStart::Located(index, ticks[index])
    };
    let hashes: Vec<(String, String)> = serde_json::from_value(meta["hashes"].clone())?;
    let mut report = Report {
        instructions: meta["instructions"].as_u64(),
        cycles: meta["cycles"].as_u64(),
        polls: meta["polls"].as_u64(),
        ..Report::default()
    };
    for (key, value) in hashes {
        let name = match key.as_str() {
            "vram" => "vram",
            "display" => "display",
            _ => return Err("unknown measurement hash".into()),
        };
        report.hashes.push((name, value));
    }
    let data = Measurement {
        report,
        polls,
        words: serde_json::from_value(meta["words"].clone())?,
        icache_lines,
    };
    eprintln!(
        "psoxide-pgo: rescoring saved measurement {} ({} polls {}..{})",
        dir.display(),
        meta["image"],
        polls.0,
        polls.1
    );
    summarize(options, &logs, start, &data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::measure;

    #[test]
    fn saved_run_rescores_without_launch_and_rejects_mixed_logs() {
        let dir = std::env::temp_dir().join(format!("psoxide-measure-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let logs = MeasureLogs::paths(|name| dir.join(name));
        let route = "port1_polls,bus_cycle_delta,display_start_changed,icache_refill_stall_cycles_delta,cpu_tick,bus_cycles\n1,10,1,0,3,10\n2,15,1,0,7,25\n";
        fs::write(&logs.locate, route).unwrap();
        fs::write(&logs.route, route).unwrap();
        fs::write(&logs.ram, vec![0u8; 64]).unwrap();
        fs::write(&logs.lines, "address,count\n80000000,4\n").unwrap();
        for file in [&logs.mmio, &logs.ram_load, &logs.windows] {
            fs::write(file, "header\n").unwrap();
        }
        let data = Measurement {
            polls: (1, 2),
            words: true,
            icache_lines: false,
            report: Report {
                instructions: Some(7),
                cycles: Some(25),
                polls: Some(2),
                hashes: vec![("display", "1234".into())],
            },
        };
        let mut options = Options {
            read_logs: Some(dir.clone()),
            ..Default::default()
        };
        assert!(measure(&options).is_err());
        save(
            &dir,
            &logs,
            &data,
            Path::new("guest.exe"),
            &Run::default(),
            &Options::default(),
        )
        .unwrap();
        measure(&options).unwrap();
        options.wait_ranges.push((0x80000000, 0x80000004));
        measure(&options).unwrap();
        options.image = Some("other.exe".into());
        assert!(measure(&options).is_err());
        options.image = None;
        fs::remove_file(&logs.locate).unwrap();
        assert!(measure(&options).is_err());
        let single = Options {
            single_pass: true,
            ..Default::default()
        };
        save(
            &dir,
            &logs,
            &data,
            Path::new("guest.exe"),
            &Run::default(),
            &single,
        )
        .unwrap();
        measure(&options).unwrap();
        options.single_pass = true;
        assert!(measure(&options).is_err());
        options.single_pass = false;
        fs::write(&logs.ram, vec![1u8; 64]).unwrap();
        assert!(measure(&options)
            .unwrap_err()
            .to_string()
            .contains("logs have changed"));
        fs::write(dir.join("measurement.json"), "{}").unwrap();
        assert!(measure(&options)
            .unwrap_err()
            .to_string()
            .contains("metadata has changed"));
        let overwrite = Options {
            save_logs: Some(dir.clone()),
            ..Default::default()
        };
        assert!(measure(&overwrite).is_err());
        assert_eq!(fs::read_to_string(&logs.route).unwrap(), route);
        fs::remove_dir_all(dir).unwrap();
    }
}
