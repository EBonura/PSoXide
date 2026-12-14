//! Speed: ONE metric for every game, from ONE tool. `psoxide-pgo measure` replays a poll-bound
//! tape on the PSoXide frontend and reports, over the window, frames presented (`flips`), work
//! cycles per frame (mean and p99) and frames by vblank count. Each window runs at its declared
//! phase offsets (quick: 0 only); the tolerance per metric is the spread `bless` measured over
//! those offsets (baseline::WindowBase::tolerance).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::baseline::WindowBase;
use crate::game::{Build, WaitRange, Window};
use crate::report::{Check, Outcome, Source, StageResult, Status};
use crate::sched;
use crate::stage::{Ctx, Profile, Tier};
use crate::util::{self, Key};
use psoxide_size::map::{self, LinkMap};

/// The metrics read from one replay.
pub const METRICS: &[&str] = &[
    "ticks",
    "flips",
    "work_per_frame",
    "frame_work_p99",
    "vblanks",
];

/// Read `m.<metric>=value` lines.
pub fn parse_measure(output: &str) -> BTreeMap<String, String> {
    output
        .lines()
        .filter_map(|l| l.strip_prefix("m."))
        .filter_map(|l| l.split_once('='))
        .filter(|(k, _)| METRICS.contains(k))
        .map(|(k, v)| (k.to_string(), v.trim().to_string()))
        .collect()
}

/// Compare the same presentation intervals at a nominal 60 Hz. Keep each
/// phase separate so a rare long frame cannot disappear into an average.
fn display_rate(metrics: &BTreeMap<String, String>) -> Option<String> {
    let mut bins = psx_gate::pacing::parse_vblanks(metrics.get("vblanks")?)?;
    let intervals = metrics.get("flips")?.parse::<u64>().ok()?.checked_sub(1)?;
    if bins.iter().map(|&(_, n)| n).sum::<u64>() != intervals {
        return None;
    }
    bins.sort_unstable();
    let mut fields = 0u128;
    let mut cumulative = 0;
    let mut p99 = 0;
    let rank = intervals - intervals / 100;
    for &(duration, count) in &bins {
        fields += u128::from(duration) * u128::from(count);
        cumulative += count;
        if p99 == 0 && cumulative >= rank {
            p99 = duration;
        }
    }
    // Round once after weighting by elapsed fields, not per-frame FPS.
    let scaled = u128::from(intervals) * 6000;
    let fps = (scaled + fields / 2) / fields;
    let worst = bins.last()?.0;
    Some(format!(
        "{}.{:02} FPS at 60 Hz, p99 {p99} and max {worst} VBlanks over {intervals} intervals",
        fps / 100,
        fps % 100
    ))
}

/// Rejudge raw measurements, including receipt hits, at each model and phase.
fn judge_pacing(
    row: &str,
    offset: i32,
    budget: crate::game::FrameBudget,
    metrics: &BTreeMap<String, String>,
) -> Check {
    let name = format!("{row} pacing at offset {offset}");
    let Some(bins) = metrics
        .get("vblanks")
        .and_then(|v| psx_gate::pacing::parse_vblanks(v))
    else {
        return Check::fail(
            name,
            "missing or invalid VBlank histogram, need at least two flips",
        );
    };
    let duration = u64::from(budget.vblanks.get());
    let (late, total) = psx_gate::pacing::missed(&bins, duration);
    if metrics
        .get("flips")
        .and_then(|n| n.parse::<u64>().ok())
        .and_then(|n| n.checked_sub(1))
        != Some(total)
    {
        return Check::fail(
            name,
            "VBlank histogram must cover exactly one fewer interval than flips",
        );
    }
    let detail = format!(
        "{late}/{total} frames over {duration} VBlanks, limit {}",
        budget.max_late
    );
    if late > budget.max_late {
        Check::fail(name, detail)
    } else {
        Check::pass(name, detail)
    }
}

/// Judge one metric over the offsets that ran. `higher_is_better` for flips.
///
/// The bar: the mean over the offsets of how much worse each offset is than its blessed value
/// may not exceed the tolerance (the blessed phase spread) plus `slack_permille` thousandths of
/// the blessed mean. `slack_permille` is 0 for the install profile (the strict bar, unchanged)
/// and the window's `landing_work_slack_permille` under the landing profile.
pub fn judge_metric(
    name: &str,
    now: &[(i32, u64)],
    base: &WindowBase,
    values: &[u64],
    higher_is_better: bool,
    slack_permille: u32,
) -> Check {
    let tolerance = WindowBase::tolerance(values);
    let mut bad = 0.0;
    let mut count = 0.0;
    let mut base_sum = 0.0;
    let mut now_sum = 0.0;
    for (offset, v) in now {
        let Some(b) = base.at(values, *offset) else {
            return Check::fail(
                name,
                format!(
                    "the baseline has no offset {offset}: bless again with the declared offsets"
                ),
            );
        };
        let delta = *v as f64 - b as f64;
        bad += if higher_is_better { -delta } else { delta };
        count += 1.0;
        base_sum += b as f64;
        now_sum += *v as f64;
    }
    if count == 0.0 {
        return Check::fail(name, "no offset ran");
    }
    let mean_bad = bad / count;
    let slack = base_sum / count * f64::from(slack_permille) / 1000.0;
    let status = if mean_bad <= tolerance + slack + 1e-9 {
        Status::Pass
    } else {
        Status::Fail
    };
    Check::new(
        name,
        status,
        format!("{:.1} (mean of {count:.0} offset(s))", now_sum / count),
    )
    .baseline(if slack_permille == 0 {
        format!("{:.1}, tolerance {tolerance:.2}", base_sum / count)
    } else {
        format!(
            "{:.1}, tolerance {tolerance:.2} + landing slack {slack:.2} ({slack_permille}‰)",
            base_sum / count
        )
    })
    .detail(if status == Status::Fail {
        format!("worse by {mean_bad:.2} on average, beyond the measured phase spread")
    } else {
        String::new()
    })
}

/// The speed slack of one window row, in thousandths of the blessed mean: 0 under the install
/// profile (the strict bar); under the landing profile the window's `landing_work_slack_permille`
/// (default 50 = 5%), applied to both the work per frame (may rise) and flips (may drop).
pub fn slack_permille(profile: Profile, window: Option<&Window>) -> u32 {
    match profile {
        Profile::Install => 0,
        Profile::Landing => window.map_or(
            crate::game::DEFAULT_LANDING_SLACK_PERMILLE,
            Window::landing_slack_permille,
        ),
    }
}

/// The p99 row: judged strictly under the install profile; under the landing profile reported
/// (value and baseline kept) as a skip, so it neither passes nor fails.
fn p99_check(profile: Profile, check: Check) -> Check {
    match profile {
        Profile::Install => check,
        Profile::Landing => Check {
            status: Status::Skip,
            detail: "not judged under the landing profile".into(),
            ..check
        },
    }
}

/// Why the landing profile does not measure a speed row on `model` (`None`, a plain window, is
/// the console model `real`); `None` = measure it. Like the journeys: every model but `real` is a
/// skip row naming the landing profile, never measured and never a pass.
pub fn landing_skip(profile: Profile, model: Option<&str>) -> Option<String> {
    let model = model.unwrap_or("real");
    (profile == Profile::Landing && model != "real").then(|| {
        format!(
            "not measured on {model}: the landing profile measures speed on real only (a landing \
             result is not an install result)"
        )
    })
}

/// One offset of one window: the offset and the metrics read there.
type Row = (i32, BTreeMap<String, String>);

struct Job<'w> {
    window: &'w Window,
    /// The row: the window's name, or `<name>@<model>` for an extra model.
    row: String,
    /// The hardware model (PSOXIDE_HARDWARE) of an extra row.
    model: Option<String>,
    /// The window in polls from power-on: declared, or located from its conditions, plus the
    /// anchor's poll for an anchored window.
    polls: [u32; 2],
    /// An anchored window's tape, fed from the anchor (written in the work tree).
    tape: Option<PathBuf>,
    offset: i32,
    disc: PathBuf,
    disc_digest: String,
    wait_ranges: Vec<String>,
}

/// Resolve after linking, before any replay. Never silently classify an adjacent
/// function as idle if the compiler moved, shortened or duplicated the loop.
fn resolve_wait(map: &LinkMap, range: &WaitRange) -> Result<(u32, u32), String> {
    let mut matches = map
        .sections
        .iter()
        .flat_map(|section| section.syms.iter().map(move |sym| (section, sym)))
        .filter(|(_, sym)| {
            sym.name == range.sym || super::build::strip_section_suffix(&sym.name) == range.sym
        });
    let Some((section, sym)) = matches.next() else {
        return Err(format!("missing symbol {}", range.sym));
    };
    if matches.next().is_some() {
        return Err(format!("ambiguous symbol {}", range.sym));
    }
    let invalid = || {
        format!(
            "wait must span whole instructions inside .text symbol {} ({} bytes)",
            sym.name, sym.size
        )
    };
    let start = sym.vma.checked_add(range.offset).ok_or_else(invalid)?;
    let end = start.checked_add(range.bytes).ok_or_else(invalid)?;
    if section.out != ".text"
        || !start.is_multiple_of(4)
        || !end.is_multiple_of(4)
        || start == end
        || start < section.vma
        || end > section.vma.checked_add(section.size).ok_or_else(invalid)?
        || end > sym.vma.checked_add(sym.size).ok_or_else(invalid)?
    {
        return Err(invalid());
    }
    Ok((start, end))
}

fn wait_ranges(
    repo: &Path,
    build: &Build,
    ranges: &[WaitRange],
    maps: &mut BTreeMap<PathBuf, LinkMap>,
) -> Result<Vec<String>, String> {
    let mut spans = Vec::new();
    for r in ranges {
        let name = r
            .map_name(build)
            .ok_or_else(|| format!("no map for {}", r.sym))?;
        let path = build.out_dir(repo).join(name);
        let map = match maps.entry(path) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) => {
                let text = std::fs::read_to_string(e.key())
                    .map_err(|err| format!("{}: {err}", e.key().display()))?;
                e.insert(map::parse(&text))
            }
        };
        spans.push(resolve_wait(map, r).map_err(|err| format!("{name}: {err}"))?);
    }
    spans.sort_unstable();
    if spans.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err("overlapping wait ranges".into());
    }
    Ok(spans
        .into_iter()
        .map(|(a, b)| format!("{a:#010x}..{b:#010x}"))
        .collect())
}

fn key_wait_ranges(key: &mut Key, declared: &[WaitRange], resolved: &[String]) {
    if !declared.is_empty() {
        key.part("wait declarations", &format!("{declared:?}"));
        key.part("wait addresses", &resolved.join(","));
    }
}

/// The speed stage. `all_offsets` is set by `bless` and by the full tier.
pub fn run(ctx: &Ctx<'_>, all_offsets: bool) -> StageResult {
    let result = |source, outcome| StageResult {
        name: "speed".into(),
        source,
        key: String::new(),
        outcome,
    };
    if ctx.game.windows.is_empty() && ctx.game.loads.is_empty() {
        // A disc image's speed is its members' (each judged in its own full run).
        let check = if ctx.game.requires.is_empty() {
            Check::skip("speed", "the game file has no [[speed]] window")
        } else {
            Check::pass(
                "speed",
                "no window of its own: every [[requires]] member's full run judged its speed",
            )
        };
        return result(
            Source::Run,
            Outcome {
                checks: vec![check],
                ..Outcome::default()
            },
        );
    }
    let frontend = match ctx
        .config
        .tool(&ctx.config.tools.frontend, "[tools] frontend")
    {
        Ok(f) => f.to_path_buf(),
        Err(e) => return result(Source::Run, Outcome::error("frontend", e)),
    };
    // Load rows ride the speed stage: one replay each, judged against the baseline.
    let (load_checks, load_facts, load_hits) = super::load::run(ctx, &frontend, all_offsets);
    if ctx.game.windows.is_empty() {
        let source = match load_hits {
            0 => Source::Run,
            n if n == ctx.game.loads.len() => Source::Hit,
            _ => Source::Mixed,
        };
        return result(
            source,
            Outcome {
                checks: load_checks,
                facts: load_facts,
            },
        );
    }
    let pgo = match pgo_binary(ctx) {
        Ok(p) => p,
        Err(e) => return result(Source::Run, Outcome::error("psoxide-pgo", e)),
    };
    let tools_digest = format!(
        "{} {}",
        util::sha256_file(&frontend).unwrap_or_default(),
        util::sha256_file(&pgo).unwrap_or_default()
    );
    let windows: Vec<&Window> = if all_offsets || ctx.tier == Tier::Full {
        ctx.game.windows.iter().collect()
    } else {
        ctx.game.windows.iter().take(1).collect()
    };
    let mut jobs = Vec::new();
    let mut unmeasurable = Vec::new();
    let mut located_facts = BTreeMap::new();
    let mut maps = BTreeMap::new();
    let mut discs = BTreeMap::new();
    for w in windows {
        let Some(build) = ctx.game.build(&w.build) else {
            continue;
        };
        let waits = match wait_ranges(&ctx.repo, build, &w.wait_ranges, &mut maps) {
            Ok(waits) => waits,
            Err(e) => {
                unmeasurable.push(Check::fail(format!("{} wait ranges", w.name), e));
                continue;
            }
        };
        let disc = build.cue(&ctx.repo);
        let disc_digest = match discs
            .entry(disc.clone())
            .or_insert_with(|| super::disc::digest(ctx, &disc))
        {
            Ok(digest) => digest.clone(),
            Err(e) => {
                unmeasurable.push(Check::fail(format!("{} disc", w.name), e.clone()));
                continue;
            }
        };
        let (tape, polls) = match resolve_window(
            ctx,
            w,
            build,
            &disc,
            &disc_digest,
            &frontend,
            &mut located_facts,
        ) {
            Ok(found) => found,
            Err(failed) => {
                unmeasurable.push(failed);
                continue;
            }
        };
        let offsets: Vec<i32> = if all_offsets || ctx.tier == Tier::Full {
            w.offsets.clone()
        } else {
            vec![0]
        };
        // Extra models are full-tier rows only; the quick tier measures the console model.
        let rows = if all_offsets || ctx.tier == Tier::Full {
            w.rows()
        } else {
            w.rows().into_iter().take(1).collect()
        };
        for (row, model) in rows {
            if let Some(reason) = landing_skip(ctx.profile, model) {
                unmeasurable.push(Check::skip(row, reason));
                continue;
            }
            for &offset in &offsets {
                jobs.push(Job {
                    window: w,
                    row: row.clone(),
                    model: model.map(str::to_string),
                    polls,
                    tape: tape.clone(),
                    offset,
                    disc: disc.clone(),
                    disc_digest: disc_digest.clone(),
                    wait_ranges: waits.clone(),
                });
            }
        }
    }
    drop(maps);
    let width = ctx.config.budget.emulators;
    let outcomes = sched::run_all(&jobs, width, |job| {
        ctx.timed(&format!("speed:{}@{}", job.row, job.offset), || {
            measure_one(ctx, job, &frontend, &pgo, &tools_digest)
        })
    });
    let mut checks = unmeasurable;
    checks.extend(load_checks);
    let mut facts = located_facts;
    facts.extend(load_facts);
    let mut hits = 0;
    let mut by_window: BTreeMap<&str, Vec<Row>> = BTreeMap::new();
    for (job, (metrics, hit)) in jobs.iter().zip(outcomes) {
        hits += usize::from(hit);
        match metrics {
            Ok(m) => {
                for (k, v) in &m {
                    facts.insert(format!("{}/{}/{k}", job.row, job.offset), v.clone());
                }
                by_window
                    .entry(job.row.as_str())
                    .or_default()
                    .push((job.offset, m));
            }
            Err(e) => checks.push(Check::fail(
                format!("{} at offset {}", job.row, job.offset),
                e,
            )),
        }
    }
    let windows_by_row: BTreeMap<String, &Window> = ctx
        .game
        .windows
        .iter()
        .flat_map(|w| w.rows().into_iter().map(move |(row, _)| (row, w)))
        .collect();
    for (name, rows) in &by_window {
        for (offset, metrics) in rows {
            if let Some(summary) = display_rate(metrics) {
                checks.push(Check::pass(
                    format!("{name} display rate at offset {offset}"),
                    summary,
                ));
            }
        }
        if let Some(budget) = windows_by_row[*name].frame_budget {
            for (offset, metrics) in rows {
                checks.push(judge_pacing(name, *offset, budget, metrics));
            }
        }
        let base = ctx.baseline.as_ref().and_then(|b| b.speed.get(*name));
        let Some(base) = base else {
            checks.push(Check::fail(
                format!("{name} baseline"),
                "no [speed] table for this window in the baseline: run `psoxide-test bless`",
            ));
            continue;
        };
        let blessed = base
            .identity
            .as_ref()
            .map_or(&[][..], |id| id.wait_ranges.as_slice());
        if blessed != windows_by_row[*name].wait_ranges.as_slice() {
            checks.push(Check::fail(
                format!("{name} baseline"),
                "wait_ranges changed, run a plain `psoxide-test bless` before comparing work",
            ));
            continue;
        }
        let series = |key: &str| -> Vec<(i32, u64)> {
            rows.iter()
                .filter_map(|(o, m)| m.get(key).and_then(|v| v.parse().ok()).map(|v| (*o, v)))
                .collect()
        };
        let slack = slack_permille(ctx.profile, windows_by_row.get(*name).copied());
        checks.push(judge_metric(
            &format!("{name} frames presented"),
            &series("flips"),
            base,
            &base.flips,
            true,
            slack,
        ));
        checks.push(judge_metric(
            &format!("{name} cycles per frame"),
            &series("work_per_frame"),
            base,
            &base.work_per_frame,
            false,
            slack,
        ));
        let p99 = judge_metric(
            &format!("{name} cycles per frame p99"),
            &series("frame_work_p99"),
            base,
            &base.frame_work_p99,
            false,
            0,
        );
        checks.push(p99_check(ctx.profile, p99));
        let vblanks: Vec<String> = rows
            .iter()
            .map(|(o, m)| format!("{o}:{}", m.get("vblanks").map_or("?", String::as_str)))
            .collect();
        checks.push(Check::pass(
            format!("{name} frames by vblank count"),
            vblanks.join(" "),
        ));
    }
    let source = match hits {
        0 => Source::Run,
        n if n == jobs.len() => Source::Hit,
        _ => Source::Mixed,
    };
    result(source, Outcome { checks, facts })
}

/// The same refusal `pgo_binary` gives, asked before anything runs (run, bless and lint call it
/// first), so a symlinked `.psoxide` never costs a build, the host checks and the journeys first.
/// `None` when the game has no speed window or psoxide-pgo has a source.
pub fn pgo_source_problem(
    repo: &Path,
    game: &crate::game::Game,
    config: &crate::config::Config,
) -> Option<String> {
    if game.windows.is_empty() || config.tools.sdk.is_some() {
        return None;
    }
    let hydrated = repo.join(".psoxide");
    let linked = std::fs::symlink_metadata(&hydrated).is_ok_and(|m| m.file_type().is_symlink());
    if linked {
        Some(format!(
            "{} is a symlink (machine-local; a clean clone has none): the speed stage would refuse \
             it, so nothing runs. Remove it and set [tools] sdk in the config to a full SDK \
             checkout at the game's pin",
            hydrated.display()
        ))
    } else {
        None
    }
}

/// Build the psoxide-pgo of the game's SDK pin once and return its path: from the game's own
/// hydrated `.psoxide` (a real directory, never a symlink to a checkout, which a clean clone
/// would not have), or else from the user config's `[tools] sdk` checkout, which must be at the
/// game's pinned SDK revision. The second form builds into `<work>/sdk-tools/<revision>` and
/// never writes into the checkout.
pub fn pgo_binary(ctx: &Ctx<'_>) -> Result<PathBuf, String> {
    let hydrated = ctx.repo.join(".psoxide");
    let linked = std::fs::symlink_metadata(&hydrated).is_ok_and(|m| m.file_type().is_symlink());
    let own = hydrated.join("tools/psoxide-pgo/Cargo.toml");
    let (manifest, target) = if own.is_file() && !linked {
        (own, None)
    } else if let Some(sdk) = &ctx.config.tools.sdk {
        let manifest = sdk.join("tools/psoxide-pgo/Cargo.toml");
        if !manifest.is_file() {
            return Err(format!(
                "[tools] sdk {} has no tools/psoxide-pgo: name a full SDK checkout",
                sdk.display()
            ));
        }
        let head = util::git(sdk, &["rev-parse", "HEAD"])?;
        let pin = super::sdk_pin(&ctx.repo, ctx.game);
        if pin != "unknown" && pin != head {
            return Err(format!(
                "[tools] sdk {} is at {} but the game pins the SDK at {}: check that revision \
                 out there (or in a worktree the config names)",
                sdk.display(),
                util::short(&head),
                util::short(&pin)
            ));
        }
        let target = ctx.dir(&["sdk-tools", util::short(&head)])?;
        (manifest, Some(target))
    } else if linked {
        return Err(format!(
            "{} is a symlink (machine-local; a clean clone has none): remove it and set [tools] \
             sdk in the config to a full SDK checkout at the game's pin",
            hydrated.display()
        ));
    } else {
        return Err(format!(
            "{} is missing: the game's build hydrates .psoxide, or set [tools] sdk in the config \
             to a full SDK checkout at the game's pin",
            own.display()
        ));
    };
    let log = ctx.dir(&["speed"])?.join("psoxide-pgo-build.log");
    let argv: Vec<String> = [
        "cargo",
        "build",
        "-q",
        "--release",
        "--locked",
        "--manifest-path",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .chain([manifest.display().to_string()])
    .collect();
    let mut env = ctx.child_env(&ctx.work.join("guest-stage"));
    if let Some(t) = &target {
        env.push(("CARGO_TARGET_DIR".into(), Some(t.display().to_string())));
    }
    let done = util::run_logged(&argv, &ctx.repo, &env, &log, None)?;
    if done.code != 0 {
        return Err(format!(
            "building psoxide-pgo failed; log {}",
            log.display()
        ));
    }
    let bin = match &target {
        Some(t) => t.join("release/psoxide-pgo"),
        None => hydrated.join("target/release/psoxide-pgo"),
    };
    if bin.is_file() {
        Ok(bin)
    } else {
        Err(format!("{} not found after the build", bin.display()))
    }
}

fn measure_one(
    ctx: &Ctx<'_>,
    job: &Job<'_>,
    frontend: &Path,
    pgo: &Path,
    tools_digest: &str,
) -> (Result<BTreeMap<String, String>, String>, bool) {
    let w = job.window;
    let [first, last] = job.polls;
    let from = i64::from(first) + i64::from(job.offset);
    let to = i64::from(last) + i64::from(job.offset);
    if from < 0 {
        return (
            Err(format!(
                "offset {} moves the window before poll 0",
                job.offset
            )),
            false,
        );
    }
    let tape = job.tape.clone();
    let mut key = Key::new("speed");
    key.part("disc", &job.disc_digest);
    key.part("tools", tools_digest);
    key.part("window", &format!("{from}..{to} {:?}", w.frontend_args()));
    key_wait_ranges(&mut key, &w.wait_ranges, &job.wait_ranges);
    if let Some(model) = &job.model {
        key.part("model", model);
    }
    if let Some(tape) = &tape {
        if let Err(e) = key.file("tape", tape) {
            return (Err(e), false);
        }
    }
    let key = key.finish();
    if let Some(o) = ctx.receipts.get("speed", &key) {
        println!(
            "RECEIPT HIT speed {}@{} {}",
            job.row,
            job.offset,
            util::short(&key)
        );
        return (Ok(o.facts), true);
    }
    let log = match ctx.dir(&["speed"]) {
        Ok(d) => d.join(format!(
            "{}@{}-{}.log",
            job.row.replace([',', '='], "-"),
            job.offset,
            util::short(&key)
        )),
        Err(e) => return (Err(e), false),
    };
    let mut argv: Vec<String> = vec![
        pgo.display().to_string(),
        "measure".into(),
        "--frontend".into(),
        frontend.display().to_string(),
        "--image".into(),
        job.disc.display().to_string(),
    ];
    if let Some(tape) = &tape {
        argv.push("--tape".into());
        argv.push(tape.display().to_string());
    }
    argv.extend([
        "--polls".into(),
        format!("{from}..{to}"),
        "--name".into(),
        "m".into(),
    ]);
    for range in &job.wait_ranges {
        argv.extend(["--wait-range".into(), range.clone()]);
    }
    for a in &w.frontend_args() {
        argv.push("--launch-arg".into());
        argv.push(a.clone());
    }
    let mut env = ctx.child_env(&ctx.work.join("guest-stage"));
    if let Some(model) = &job.model {
        env.push(("PSOXIDE_HARDWARE".into(), Some(model.clone())));
    }
    let metrics = match ctx.machine("emu", || {
        util::run_logged(&argv, &ctx.repo, &env, &log, None)
    }) {
        Ok(d) if d.code == 0 => {
            let m = parse_measure(&d.output);
            if m.contains_key("flips") && m.contains_key("work_per_frame") {
                Ok(m)
            } else {
                Err(format!("measure printed no metrics; log {}", log.display()))
            }
        }
        Ok(d) => Err(format!("measure exited {}; log {}", d.code, log.display())),
        Err(e) => Err(e),
    };
    if let Ok(m) = &metrics {
        let outcome = Outcome {
            checks: vec![Check::pass("measured", "")],
            facts: m.clone(),
        };
        let _ = ctx.receipts.put("speed", &key, &outcome);
    }
    (metrics, false)
}

/// Where a window runs on `disc`: the tape it is fed (an anchored window's tape cut at its
/// anchor) and its poll range counted from power-on. An anchored window's anchor poll and a window
/// by conditions' located polls go into `facts`. The error is the failed check, named after the
/// window. The layout search (layout.rs) traces the same windows the same way.
pub(crate) fn resolve_window(
    ctx: &Ctx<'_>,
    w: &Window,
    build: &crate::game::Build,
    disc: &Path,
    disc_digest: &str,
    frontend: &Path,
    facts: &mut BTreeMap<String, String>,
) -> Result<(Option<PathBuf>, [u32; 2]), Check> {
    // An anchored window: where its anchor holds on this disc, and its tape fed from there.
    let (anchor, tape) = if w.anchor.is_empty() {
        (0, w.tape.as_ref().map(|t| ctx.repo.join(t)))
    } else {
        match anchor_poll(ctx, w, build, disc, disc_digest, frontend)
            .and_then(|p| Ok((p, anchored_tape(ctx, w, p)?)))
        {
            Ok((p, t)) => {
                facts.insert(format!("{}/anchor", w.name), p.to_string());
                (p, Some(t))
            }
            Err(e) => return Err(Check::fail(format!("{} anchor", w.name), e)),
        }
    };
    let polls = match w.polls {
        Some([a, b]) => [a + anchor, b + anchor],
        None => match locate(
            ctx,
            w,
            build,
            disc,
            disc_digest,
            frontend,
            tape.as_deref(),
            anchor,
        ) {
            Ok(p) => {
                facts.insert(
                    format!("{}/polls", w.name),
                    format!("{}..{}", p[0] - anchor, p[1] - anchor),
                );
                p
            }
            Err(e) => return Err(Check::fail(format!("{} window", w.name), e)),
        },
    };
    Ok((tape, polls))
}

/// Steps cap of the locating replay (the same ceiling psoxide-pgo gives its replays).
pub const LOCATE_STEPS: &str = "40000000000";

/// Find the polls of a window declared by conditions: one plain replay of the window's tape
/// (no profiling logs) with the condition words on the route log. The window starts after the
/// poll in whose route tick `from` first holds and ends at the poll in whose tick `until` first
/// holds after that. Receipt-keyed per window, so every offset shares one locating replay.
#[allow(clippy::too_many_arguments)]
fn locate(
    ctx: &Ctx<'_>,
    w: &Window,
    build: &crate::game::Build,
    disc: &Path,
    disc_digest: &str,
    frontend: &Path,
    tape: Option<&Path>,
    anchor: u32,
) -> Result<[u32; 2], String> {
    let (Some(from), Some(until), Some(max_polls)) = (&w.from, &w.until, w.max_polls) else {
        return Err("a window by conditions needs from, until and max_polls".into());
    };
    let symbols = super::build::symbols(&ctx.repo, build)
        .ok_or_else(|| format!("build `{}` declares no map", build.name))??;
    // Neither end of the window counts before its program has started (each end its own map's
    // marker: a window may open on one program and close on the next).
    let started_of = |t: &toml::Table| match crate::journey::condition_sym(t) {
        Some(sym) => crate::journey::started_probe(&sym, &symbols),
        None => Ok(None),
    };
    let started = [started_of(from)?, started_of(until)?];
    let from = crate::journey::condition(from, &symbols)?;
    let until = crate::journey::condition(until, &symbols)?;
    // Counted from the anchor for an anchored window (0 otherwise).
    let max_polls = max_polls.saturating_add(anchor);
    let mut key = Key::new("speed-locate");
    key.part("disc", disc_digest);
    key.file("frontend", frontend)?;
    if let Some(tape) = &tape {
        key.file("tape", tape)?;
    }
    for probe in [
        Some(&from),
        Some(&until),
        started[0].as_ref(),
        started[1].as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        key.part(
            "probe",
            &serde_json::to_string(probe).map_err(|e| e.to_string())?,
        );
    }
    key.part("limit", &format!("{max_polls} {:?}", w.frontend_args()));
    let key = key.finish();
    let read = |o: &Outcome| -> Option<[u32; 2]> {
        Some([
            o.facts.get("from")?.parse().ok()?,
            o.facts.get("until")?.parse().ok()?,
        ])
    };
    if let Some(found) = ctx
        .receipts
        .get("speed-locate", &key)
        .as_ref()
        .and_then(read)
    {
        println!("RECEIPT HIT speed-locate {} {}", w.name, util::short(&key));
        return Ok(found);
    }
    let dir = ctx.dir(&["speed", "locate"])?;
    let stem = format!("{}-{}", w.name, util::short(&key));
    let route = dir.join(format!("{stem}.route.csv"));
    let log = dir.join(format!("{stem}.log"));
    let mut argv: Vec<String> = vec![
        frontend.display().to_string(),
        "launch".into(),
        "--path".into(),
        disc.display().to_string(),
    ];
    if let Some(tape) = &tape {
        argv.push("--input-tape".into());
        argv.push(tape.display().to_string());
    }
    argv.extend([
        "--stop-at-poll".into(),
        max_polls.to_string(),
        "--steps".into(),
        LOCATE_STEPS.into(),
        "--route-log".into(),
        route.display().to_string(),
    ]);
    let mut words: Vec<u32> = [
        Some(&from),
        Some(&until),
        started[0].as_ref(),
        started[1].as_ref(),
    ]
    .into_iter()
    .flatten()
    .map(|p| p.addr & !3)
    .collect();
    words.sort_unstable();
    words.dedup();
    for word in &words {
        argv.push("--route-watch-u32".into());
        argv.push(format!("{word:#010x}"));
    }
    argv.extend(w.frontend_args());
    let env = ctx.child_env(&ctx.work.join("guest-stage"));
    let done = ctx.machine("emu", || {
        util::run_logged(&argv, &ctx.repo, &env, &log, None)
    })?;
    if done.code != 0 {
        return Err(format!(
            "the locating replay exited {}; log {}",
            done.code,
            log.display()
        ));
    }
    let text =
        std::fs::read_to_string(&route).map_err(|e| format!("read {}: {e}", route.display()))?;
    let found = find_window(
        &text,
        (&from, started[0].as_ref()),
        (&until, started[1].as_ref()),
        max_polls,
    )?;
    if found[0] < anchor {
        return Err(format!(
            "`{}` held at poll {}, before the window's anchor at poll {anchor}",
            from.text, found[0]
        ));
    }
    let outcome = Outcome {
        checks: vec![Check::pass("located", "")],
        facts: BTreeMap::from([
            ("from".to_string(), found[0].to_string()),
            ("until".to_string(), found[1].to_string()),
        ]),
    };
    let _ = ctx.receipts.put("speed-locate", &key, &outcome);
    println!(
        "speed window {} located at polls {}..{} ({} .. {})",
        w.name, found[0], found[1], from.text, until.text
    );
    Ok(found)
}

/// The poll an anchored window's anchor first holds at on this disc: one input-free replay
/// (the window's launch arguments, no tape) with the anchor words on the route log, stopped at
/// `anchor_max_polls`. Receipt-keyed per window, so every offset and row shares it.
fn anchor_poll(
    ctx: &Ctx<'_>,
    w: &Window,
    build: &crate::game::Build,
    disc: &Path,
    disc_digest: &str,
    frontend: &Path,
) -> Result<u32, String> {
    let max_polls = w
        .anchor_max_polls
        .ok_or("an anchored window needs anchor_max_polls")?;
    let symbols = super::build::symbols(&ctx.repo, build)
        .ok_or_else(|| format!("build `{}` declares no map", build.name))??;
    let probes = w
        .anchor
        .iter()
        .map(|c| crate::journey::condition(c, &symbols))
        .collect::<Result<Vec<_>, _>>()?;
    // The anchor never holds before the program has started.
    let syms: Vec<String> = w
        .anchor
        .iter()
        .filter_map(crate::journey::condition_sym)
        .collect();
    // An anchor reached by presses: the replay looking for it feeds them from power-on.
    let before = match &w.anchor_tape {
        Some(rel) => {
            let path = ctx.repo.join(rel);
            let bytes =
                std::fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
            let tape = crate::tape::PollTape::parse(&bytes).map_err(|e| format!("{rel}: {e}"))?;
            if tape.samples.last().is_some_and(|s| *s != crate::tape::IDLE) {
                return Err(format!(
                    "{rel}: the anchor tape must end idle (its last sample is held while the \
                     anchor is looked for)"
                ));
            }
            Some((path, tape))
        }
        None => None,
    };
    let probes = crate::journey::with_started(probes, &syms, &symbols)?;
    let mut key = Key::new("speed-anchor");
    key.part("disc", disc_digest);
    key.file("frontend", frontend)?;
    if let Some((path, _)) = &before {
        key.file("anchor-tape", path)?;
    }
    key.part(
        "probes",
        &serde_json::to_string(&probes).map_err(|e| e.to_string())?,
    );
    key.part("limit", &format!("{max_polls} {:?}", w.launch_args));
    let key = key.finish();
    if let Some(found) = ctx
        .receipts
        .get("speed-anchor", &key)
        .and_then(|o| o.facts.get("anchor")?.parse().ok())
    {
        println!("RECEIPT HIT speed-anchor {} {}", w.name, util::short(&key));
        return Ok(found);
    }
    let dir = ctx.dir(&["speed", "anchor"])?;
    let stem = format!("{}-{}", w.name, util::short(&key));
    let route = dir.join(format!("{stem}.route.csv"));
    let log = dir.join(format!("{stem}.log"));
    let mut argv: Vec<String> = vec![
        frontend.display().to_string(),
        "launch".into(),
        "--path".into(),
        disc.display().to_string(),
        "--stop-at-poll".into(),
        max_polls.to_string(),
        "--steps".into(),
        LOCATE_STEPS.into(),
        "--route-log".into(),
        route.display().to_string(),
    ];
    let mut words: Vec<u32> = probes.iter().map(|p| p.addr & !3).collect();
    words.sort_unstable();
    words.dedup();
    for word in &words {
        argv.push("--route-watch-u32".into());
        argv.push(format!("{word:#010x}"));
    }
    // Pad and machine flags, and the presses that reach the anchor if it has them (held idle
    // after their end); otherwise no tape before the anchor, so no hold-last either.
    if let Some((path, _)) = &before {
        argv.extend([
            "--input-tape".into(),
            path.display().to_string(),
            "--input-tape-hold-last".into(),
        ]);
    }
    argv.extend(w.launch_args.iter().cloned());
    let env = ctx.child_env(&ctx.work.join("guest-stage"));
    let done = ctx.machine("emu", || {
        util::run_logged(&argv, &ctx.repo, &env, &log, None)
    })?;
    if done.code != 0 {
        return Err(format!(
            "the anchor replay exited {}; log {}",
            done.code,
            log.display()
        ));
    }
    let text =
        std::fs::read_to_string(&route).map_err(|e| format!("read {}: {e}", route.display()))?;
    let found = find_anchor(&text, &probes, max_polls)?;
    // Polls throughout (the tape is poll-indexed): the anchor must first hold after the last press
    // meant to cause it, or the presses after it would be counted from a state they did not reach.
    if let Some(last) = before.as_ref().and_then(|(_, t)| t.last_press()) {
        if found <= last {
            return Err(format!(
                "the anchor held at poll {found}, at or before the anchor tape's last press at \
                 poll {last}: it holds before the presses meant to cause it (anchor on a state \
                 they reach)"
            ));
        }
    }
    let outcome = Outcome {
        checks: vec![Check::pass("anchored", "")],
        facts: BTreeMap::from([("anchor".to_string(), found.to_string())]),
    };
    let _ = ctx.receipts.put("speed-anchor", &key, &outcome);
    println!(
        "speed window {} anchored at poll {found} ({})",
        w.name,
        probes
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join(" and ")
    );
    Ok(found)
}

/// The window's committed tape fed from poll `anchor`: written into the work tree under its
/// content, so the measuring replay keys on it while the window's identity keys on the
/// committed tape alone.
fn anchored_tape(ctx: &Ctx<'_>, w: &Window, anchor: u32) -> Result<PathBuf, String> {
    let rel = w.tape.as_ref().ok_or("an anchored window needs a tape")?;
    let path = ctx.repo.join(rel);
    let bytes = std::fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let after = crate::tape::PollTape::parse(&bytes).map_err(|e| format!("{rel}: {e}"))?;
    // Anchored after presses: those presses from power-on, then the tape from the anchor.
    let fed = match &w.anchor_tape {
        Some(before_rel) => {
            let path = ctx.repo.join(before_rel);
            let bytes =
                std::fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
            let before =
                crate::tape::PollTape::parse(&bytes).map_err(|e| format!("{before_rel}: {e}"))?;
            crate::tape::PollTape::joined(&before, &after, anchor)?
        }
        None => after.after(anchor)?,
    }
    .bytes();
    let out = ctx.dir(&["speed", "anchor"])?.join(format!(
        "{}-{}.pxtape",
        w.name,
        util::short(&util::sha256_bytes(&fed))
    ));
    std::fs::write(&out, &fed).map_err(|e| format!("write {}: {e}", out.display()))?;
    Ok(out)
}

/// The `port1_polls` of the first route-log row where every probe holds.
fn find_anchor(
    route: &str,
    probes: &[crate::journey::Probe],
    max_polls: u32,
) -> Result<u32, String> {
    let mut lines = route.lines();
    let header: Vec<&str> = lines.next().unwrap_or("").split(',').collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .ok_or_else(|| format!("the route log has no {name} column"))
    };
    let polls_at = column("port1_polls")?;
    let words = probes
        .iter()
        .map(|p| {
            Ok((
                column(&format!("ram_{:08x}", p.addr & !3))?,
                (p.addr & 3) * 8,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    for line in lines {
        let fields: Vec<&str> = line.split(',').collect();
        let number = |at: usize| -> Option<u64> { fields.get(at)?.parse().ok() };
        let Some(polls) = number(polls_at) else {
            continue;
        };
        let holds = probes
            .iter()
            .zip(&words)
            .all(|(p, (at, shift))| number(*at).is_some_and(|v| p.holds((v as u32) >> shift)));
        if holds {
            return u32::try_from(polls).map_err(|_| "poll count out of range".to_string());
        }
    }
    Err(format!(
        "the anchor ({}) never held before poll {max_polls}",
        probes
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join(" and ")
    ))
}

/// Read a route log with `ram_XXXXXXXX` columns and return `[from poll, until poll]`.
fn find_window(
    route: &str,
    (from, from_started): (&crate::journey::Probe, Option<&crate::journey::Probe>),
    (until, until_started): (&crate::journey::Probe, Option<&crate::journey::Probe>),
    max_polls: u32,
) -> Result<[u32; 2], String> {
    let mut lines = route.lines();
    let header: Vec<&str> = lines.next().unwrap_or("").split(',').collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .ok_or_else(|| format!("the route log has no {name} column"))
    };
    let polls_at = column("port1_polls")?;
    let word = |probe: &crate::journey::Probe| -> Result<(usize, u32), String> {
        let at = column(&format!("ram_{:08x}", probe.addr & !3))?;
        Ok((at, (probe.addr & 3) * 8))
    };
    let (from_at, from_shift) = word(from)?;
    let (until_at, until_shift) = word(until)?;
    let gate = |p: Option<&crate::journey::Probe>| {
        p.map(|p| Ok::<_, String>((p.clone(), word(p)?)))
            .transpose()
    };
    let (from_started, until_started) = (gate(from_started)?, gate(until_started)?);
    let mut start: Option<u32> = None;
    for line in lines {
        let fields: Vec<&str> = line.split(',').collect();
        let number = |at: usize| -> Option<u64> { fields.get(at)?.parse().ok() };
        let (Some(polls), Some(f), Some(u)) = (number(polls_at), number(from_at), number(until_at))
        else {
            continue;
        };
        let polls = u32::try_from(polls).map_err(|_| "poll count out of range")?;
        // A row before an end's program started (its map's `__psx_rt_started`) does not count
        // for that end.
        let started = |s: &Option<(crate::journey::Probe, (usize, u32))>| {
            s.as_ref().is_none_or(|(p, (at, shift))| {
                number(*at).is_some_and(|v| p.holds((v as u32) >> shift))
            })
        };
        let (from_ok, until_ok) = (started(&from_started), started(&until_started));
        match start {
            None if from_ok && from.holds((f as u32) >> from_shift) => start = Some(polls),
            Some(s) if polls > s && until_ok && until.holds((u as u32) >> until_shift) => {
                return Ok([s, polls]);
            }
            _ => {}
        }
    }
    Err(match start {
        None => format!("`{}` never held before poll {max_polls}", from.text),
        Some(s) => format!(
            "`{}` held at poll {s} but `{}` never held after it before poll {max_polls}",
            from.text, until.text
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_display_rate_by_elapsed_time_and_keep_rare_stalls() {
        let report = |s| display_rate(&parse_measure(s));
        assert_eq!(
            report("m.flips=101\nm.vblanks=26:1,1:50,2:49").unwrap(),
            "34.48 FPS at 60 Hz, p99 2 and max 26 VBlanks over 100 intervals"
        );
        assert_eq!(
            report("m.flips=352\nm.vblanks=6:126,7:161,8:64").unwrap(),
            "8.79 FPS at 60 Hz, p99 8 and max 8 VBlanks over 351 intervals"
        );
        assert!(report("m.flips=2\nm.vblanks=1:2").is_none());
        assert!(report("m.flips=1\nm.vblanks=").is_none());
        assert!(report("m.flips=2").is_none());
        assert!(report("m.flips=0\nm.vblanks=2:1").is_none());
    }

    #[test]
    fn pacing_rejudges_the_same_measurement_and_rejects_incomplete_evidence() {
        let check = |max_late, m: &BTreeMap<String, String>| {
            judge_pacing(
                "walk@mister",
                -1,
                crate::game::FrameBudget {
                    vblanks: 2.try_into().unwrap(),
                    max_late,
                },
                m,
            )
        };
        let mut m = parse_measure("m.flips=101\nm.vblanks=1:40,2:59,3:1\n");
        assert_eq!(check(1, &m).status, Status::Pass);
        assert_eq!(check(0, &m).status, Status::Fail);
        m.insert("flips".into(), "102".into());
        assert_eq!(check(1, &m).status, Status::Fail);
        m.remove("vblanks");
        assert_eq!(check(1, &m).status, Status::Fail);
    }

    #[test]
    fn wait_receipts_preserve_legacy_keys_and_track_relinks_and_declarations() {
        let key = |declared: &[WaitRange], resolved: &[String]| {
            let mut key = Key::new("speed");
            key_wait_ranges(&mut key, declared, resolved);
            key.finish()
        };
        assert_eq!(key(&[], &[]), Key::new("speed").finish());
        let mut ranges = [WaitRange {
            image: None,
            sym: "spin".into(),
            offset: 0,
            bytes: 8,
        }];
        let addresses = ["0x80010000..0x80010008".into()];
        let initial = key(&ranges, &addresses);
        assert_ne!(initial, key(&[], &[]));
        assert_ne!(initial, key(&ranges, &["0x80020000..0x80020008".into()]));
        ranges[0].sym = "other".into();
        assert_ne!(initial, key(&ranges, &addresses));
    }

    #[test]
    fn waits_follow_the_selected_map_and_stay_inside_one_function() {
        let build: Build = toml::from_str(
            r#"
name = "ship"
out = "out"
commands = []
map = "missing.map"
images = [{ name = "core", map = "core.map" }]
"#,
        )
        .unwrap();
        let repo = tempfile::tempdir().unwrap();
        let dir = build.out_dir(repo.path());
        let mut maps = BTreeMap::new();
        let range = WaitRange {
            image: Some("core".into()),
            sym: "game::f".into(),
            offset: 48,
            bytes: 16,
        };
        assert!(wait_ranges(repo.path(), &build, &[], &mut maps)
            .unwrap()
            .is_empty());
        assert!(wait_ranges(repo.path(), &build, std::slice::from_ref(&range), &mut maps).is_err());
        let text = "80010000 80010000      100    16 .text
80010000 80010000       40     4         a.o:(.text.f)
80010000 80010000       40     1                 game::f
";
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("core.map"), text).unwrap();
        let spans =
            wait_ranges(repo.path(), &build, std::slice::from_ref(&range), &mut maps).unwrap();
        assert_eq!(spans, ["0x80010030..0x80010040"]);
        assert!(wait_ranges(
            repo.path(),
            &build,
            &[range.clone(), range.clone()],
            &mut maps
        )
        .is_err());
        for invalid in [
            text.replace("game::f", "other"),
            text.repeat(2),
            text.replace(".text", ".data"),
            text.replace("80010000", "ffffffe0"),
            text.replace("40     1", "3c     1"),
            text.replace("40     4", "3c     4"),
        ] {
            assert!(
                resolve_wait(&map::parse(&invalid), &range).is_err(),
                "{invalid}"
            );
        }
    }

    fn probe(addr: u32, size: u8, op: &str, value: i64) -> crate::journey::Probe {
        crate::journey::Probe {
            text: format!("{addr:x} {op} {value}"),
            addr,
            size,
            signed: false,
            op: op.into(),
            value,
            value_hi: 0,
        }
    }

    #[test]
    fn an_anchor_is_the_first_poll_where_every_condition_holds() {
        let route = "route_tick,port1_polls,ram_80001000,ram_80002000\n\
                     0,0,0,7\n1,1,1,7\n2,2,1,9\n3,3,2,9\n";
        let frames = probe(0x8000_1000, 4, "ge", 1);
        assert_eq!(
            find_anchor(route, std::slice::from_ref(&frames), 10).unwrap(),
            1
        );
        // A guard term (bytes of another program at the same address hold early otherwise).
        let guard = probe(0x8000_2000, 4, "eq", 9);
        assert_eq!(find_anchor(route, &[frames, guard], 10).unwrap(), 2);
        let never = probe(0x8000_1000, 4, "eq", 5);
        assert!(find_anchor(route, &[never], 10)
            .unwrap_err()
            .contains("never held before poll 10"));
    }

    #[test]
    fn a_window_is_found_from_the_condition_words() {
        let route = "route_tick,port1_polls,ram_80001000\n\
                     0,0,0\n1,1,0\n2,2,5\n3,2,6\n4,3,9\n5,4,12\n";
        let from = probe(0x8000_1000, 4, "ge", 5);
        let until = probe(0x8000_1000, 4, "ge", 9);
        assert_eq!(
            find_window(route, (&from, None), (&until, None), 10).unwrap(),
            [2, 3]
        );
        // A byte inside the word: bits 8..15.
        let route = "route_tick,port1_polls,ram_80001000\n0,0,0\n1,1,256\n2,2,512\n";
        let from = probe(0x8000_1001, 1, "eq", 1);
        let until = probe(0x8000_1001, 1, "eq", 2);
        assert_eq!(
            find_window(route, (&from, None), (&until, None), 10).unwrap(),
            [1, 2]
        );
        let never = probe(0x8000_1001, 1, "eq", 7);
        assert!(find_window(route, (&from, None), (&never, None), 10)
            .unwrap_err()
            .contains("never held after"));
    }

    /// Rows before `__psx_rt_started` reads `run_` count for neither end of a window: a `.bss`
    /// counter under a core program's stored image holds leftover bytes at tick 0.
    #[test]
    fn a_window_never_starts_before_the_program_has() {
        let route = "route_tick,port1_polls,ram_80001000,ram_80002000\n\
                     0,0,9,1600483952\n1,1,0,1601074546\n2,2,5,1601074546\n3,3,9,1601074546\n";
        let from = probe(0x8000_1000, 4, "ge", 5);
        let until = probe(0x8000_1000, 4, "ge", 9);
        // Without the rule the stored bytes at tick 0 open the window.
        assert_eq!(
            find_window(route, (&from, None), (&until, None), 10).unwrap(),
            [0, 3]
        );
        let started = probe(
            0x8000_2000,
            4,
            "eq",
            i64::from(crate::journey::PSX_RT_STARTED),
        );
        assert_eq!(
            find_window(route, (&from, Some(&started)), (&until, Some(&started)), 10).unwrap(),
            [2, 3]
        );
    }

    fn base() -> WindowBase {
        WindowBase {
            offsets: vec![-12, 0, 12],
            flips: vec![790, 786, 778],
            work_per_frame: vec![100, 100, 100],
            frame_work_p99: vec![10, 10, 10],
            vblanks: vec![String::new(); 3],
            ..WindowBase::default()
        }
    }

    #[test]
    fn one_flip_down_everywhere_is_inside_a_four_flip_spread() {
        let b = base();
        let now = [(-12, 789), (0, 785), (12, 777)];
        let c = judge_metric("f", &now, &b, &b.flips, true, 0);
        assert_eq!(c.status, Status::Pass, "{c:?}");
        let now = [(-12, 780), (0, 776), (12, 768)];
        assert_eq!(
            judge_metric("f", &now, &b, &b.flips, true, 0).status,
            Status::Fail
        );
    }

    #[test]
    fn zero_spread_means_no_regression_is_allowed() {
        let b = base();
        let worse = [(0, 101)];
        assert_eq!(
            judge_metric("w", &worse, &b, &b.work_per_frame, false, 0).status,
            Status::Fail
        );
        let better = [(0, 99)];
        assert_eq!(
            judge_metric("w", &better, &b, &b.work_per_frame, false, 0).status,
            Status::Pass
        );
    }

    #[test]
    fn the_install_profile_has_no_slack_and_landing_defaults_to_five_percent() {
        // No --profile is Install: the strict bar, whatever the window declares.
        assert_eq!(slack_permille(Profile::Install, None), 0);
        assert_eq!(slack_permille(Profile::Landing, None), 50);
        let b = base();
        // Work 100 with zero spread: +5 passes under 5%, +6 fails; strict fails +1.
        let five = [(0, 105)];
        let six = [(0, 106)];
        let w = |now: &[(i32, u64)], slack| {
            judge_metric("w", now, &b, &b.work_per_frame, false, slack).status
        };
        assert_eq!(w(&five, 0), Status::Fail);
        assert_eq!(w(&five, 50), Status::Pass);
        assert_eq!(w(&six, 50), Status::Fail);
        // Flips may drop by the same slack: mean 784.7, spread 4, 5% about 39.2.
        let f =
            |now: &[(i32, u64)], slack| judge_metric("f", now, &b, &b.flips, true, slack).status;
        let dropped = [(-12, 750), (0, 746), (12, 738)];
        assert_eq!(f(&dropped, 0), Status::Fail);
        assert_eq!(f(&dropped, 50), Status::Pass);
        let too_far = [(-12, 740), (0, 736), (12, 728)];
        assert_eq!(f(&too_far, 50), Status::Fail);
    }

    #[test]
    fn landing_reports_the_p99_without_judging_it() {
        let b = base();
        let worse = judge_metric("p", &[(0, 50)], &b, &b.frame_work_p99, false, 0);
        assert_eq!(worse.status, Status::Fail);
        assert_eq!(
            p99_check(Profile::Install, worse.clone()).status,
            Status::Fail
        );
        let landing = p99_check(Profile::Landing, worse);
        assert_eq!(landing.status, Status::Skip);
        assert!(!landing.value.is_empty() && !landing.baseline.is_empty());
    }

    #[test]
    fn landing_measures_speed_on_real_only() {
        // A plain window is the console model: measured under both profiles.
        assert_eq!(landing_skip(Profile::Landing, None), None);
        assert_eq!(landing_skip(Profile::Landing, Some("real")), None);
        for m in crate::stage::FULL_MODELS.iter().filter(|m| **m != "real") {
            assert_eq!(landing_skip(Profile::Install, Some(m)), None);
            let reason = landing_skip(Profile::Landing, Some(m)).expect("skipped under landing");
            assert!(
                reason.contains("landing profile") && reason.contains(m),
                "{reason}"
            );
        }
    }

    #[test]
    fn measure_lines_are_read() {
        let m =
            parse_measure("m.ticks=804\nm.flips=778\nm.vblanks=1:753,2:25\nm.cycles=5\nnoise\n");
        assert_eq!(m["flips"], "778");
        assert_eq!(m["vblanks"], "1:753,2:25");
        assert!(!m.contains_key("cycles"));
    }
}
