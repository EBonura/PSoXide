//! `psoxide-test layout`: the I-cache layout search for every build that links a committed
//! psoxide-pgo layout profile, the same way for every game (tools/psoxide-pgo/README.md,
//! "search").
//!
//! For each such build (or the one `--build` names):
//!
//! 1. **First link.** The build's own commands with its `unordered_env`, so it links without the
//!    layout: the unordered link `psoxide-pgo place` sees at the start of the ship link, whose map
//!    and image the search scores placements on.
//! 2. **Seed.** The committed layout when it places on that link; otherwise greedy counts written
//!    by `psoxide-pgo layout` from the same replays as the traces (per-word counts of every window).
//! 3. **Traces.** One fetch trace per window of the build: its non-holdout `[[speed]]` rows and its
//!    `[[trace]]` rows, resolved exactly as the speed stage resolves them (anchor, anchored tape,
//!    located polls), on the first-link disc. Profile from the first qualifying poll in one
//!    replay when supported. Older frontends need a short locating replay first.
//! 4. **Search.** `psoxide-pgo search` (the game's pinned psoxide-pgo) over every window and
//!    weight, written over the layout file. The log must show the conflict search and the file
//!    its stamp (`method conflict passes N`).
//! 5. **Relink and proof.** The build again with the new layout, its `order` check, and an
//!    independent one: the order `place` gives the first link from the new layout, checked with
//!    `psoxide-pgo followed` against the relink's map. Every placed function must sit where the
//!    search scored it. A wrong `link_script` or `place_map`, or a build that silently falls back
//!    to plain order, fails here and names the field. Every other build naming the same layout
//!    file must still link.
//!
//! It commits nothing and writes no baseline: commit the layout, then `bless` and the tiers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::game::{Build, Window};
use crate::report::{Check, Outcome, Source, StageResult};
use crate::util;

use super::Ctx;

/// The linker script `place` and `search` read when a build names none.
pub const DEFAULT_LINK_SCRIPT: &str = ".psoxide/sdk/psoxide.ld";

/// Frontend steps cap of every replay (the speed stage's).
const STEPS: &str = super::speed::LOCATE_STEPS;

/// Polls the locating replay runs past a window's first poll.
const LOCATE_MARGIN: u32 = 30;

/// Run the layout search for every build with `layout_files` (or the one named).
pub fn run(ctx: &Ctx<'_>, only: Option<&str>) -> StageResult {
    let builds: Vec<&Build> = ctx
        .game
        .builds
        .iter()
        .filter(|b| !b.layout_files.is_empty() && b.layout != Some(false))
        .filter(|b| only.is_none_or(|n| b.name == n))
        .collect();
    let mut checks = Vec::new();
    let mut facts = BTreeMap::new();
    if builds.is_empty() {
        let why = match only {
            Some(n) => format!("no build `{n}` with layout_files"),
            None => "no build names layout_files".to_string(),
        };
        checks.push(Check::fail("layout", why));
    }
    for build in builds {
        match one(ctx, build, &mut facts) {
            Ok(done) => checks.extend(done),
            Err(failed) => {
                checks.push(failed);
                break;
            }
        }
    }
    StageResult {
        name: "layout".into(),
        source: Source::Run,
        key: String::new(),
        outcome: Outcome { checks, facts },
    }
}

/// What one build's search needs from the game file, checked before anything runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// The layout file, relative to the repo root.
    pub layout: String,
    /// The linker script, relative to the repo root.
    pub script: String,
    /// Inside `out`: the map and image `place` sees, and the map and image the traces bind to.
    pub place_map: String,
    pub place_exe: String,
    pub map: String,
    pub exe: String,
    /// Inside `out`: the overlay manifest, for a program with code overlays.
    pub overlays: Option<String>,
    /// The traced windows' names, in order.
    pub windows: Vec<String>,
}

/// The plan for `build`, or why the game file cannot search its layout, naming the field.
pub fn plan(game: &crate::game::Game, build: &Build) -> Result<Plan, String> {
    let name = &build.name;
    let layout = match build.layout_files.as_slice() {
        [one] => one.clone(),
        [] => return Err(format!("build `{name}` names no layout_files")),
        _ => {
            return Err(format!(
                "build `{name}` names {} layout_files; the search writes one layout per build",
                build.layout_files.len()
            ))
        }
    };
    if build.unordered_env.is_empty() {
        return Err(format!(
            "build `{name}` links {layout} but declares no unordered_env: the search needs the \
             environment that makes its commands link without the layout (its unordered first link)"
        ));
    }
    if build.disc.is_empty() {
        return Err(format!("build `{name}` declares no disc to trace"));
    }
    let map = build
        .map
        .clone()
        .ok_or_else(|| format!("build `{name}` declares no map"))?;
    let exe = build.exe.clone().ok_or_else(|| {
        format!("build `{name}` declares no exe: name the executable `map` is the link of")
    })?;
    if build.order.is_none() {
        return Err(format!(
            "build `{name}` declares no order: collect the ordering file its link follows, so \
             the relink can be proven to follow the searched layout"
        ));
    }
    let windows: Vec<String> = game
        .layout_windows(name)
        .iter()
        .map(|w| w.name.clone())
        .collect();
    if windows.is_empty() {
        return Err(format!(
            "build `{name}` needs at least one non-holdout [[speed]] or [[trace]] window to trace"
        ));
    }
    Ok(Plan {
        layout,
        script: build
            .link_script
            .clone()
            .unwrap_or_else(|| DEFAULT_LINK_SCRIPT.to_string()),
        place_map: build.place_map.clone().unwrap_or_else(|| map.clone()),
        place_exe: build.place_exe.clone().unwrap_or_else(|| exe.clone()),
        map,
        exe,
        overlays: build.overlays.clone(),
        windows,
    })
}

/// The files of one link, copied out of the build's `out` before the next build overwrites them.
struct Link {
    place_map: PathBuf,
    place_exe: PathBuf,
    map: PathBuf,
    exe: PathBuf,
    overlays: Option<PathBuf>,
    cue: PathBuf,
    disc_digest: String,
}

fn keep(build: &Build, plan: &Plan, repo: &Path, dir: &Path) -> Result<Link, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let out = build.out_dir(repo);
    let bin_name = Path::new(&build.disc).with_extension("bin");
    let copy = |rel: &Path, as_name: &str| -> Result<PathBuf, String> {
        let from = out.join(rel);
        let to = dir.join(as_name);
        std::fs::copy(&from, &to)
            .map_err(|e| format!("copy {} to {}: {e}", from.display(), to.display()))?;
        Ok(to)
    };
    let bin = copy(&bin_name, &bin_name.display().to_string())?;
    Ok(Link {
        place_map: copy(Path::new(&plan.place_map), "place.map")?,
        place_exe: copy(Path::new(&plan.place_exe), "place.exe")?,
        map: copy(Path::new(&plan.map), "image.map")?,
        exe: copy(Path::new(&plan.exe), "image.exe")?,
        overlays: plan
            .overlays
            .as_ref()
            .map(|o| copy(Path::new(o), "image.overlays"))
            .transpose()?,
        cue: copy(Path::new(&build.disc), &build.disc)?,
        disc_digest: util::sha256_file(&bin)?,
    })
}

/// The search for one build: the checks it passed, or the first that failed.
fn one(
    ctx: &Ctx<'_>,
    build: &Build,
    facts: &mut BTreeMap<String, String>,
) -> Result<Vec<Check>, Check> {
    let name = build.name.as_str();
    let fail = |what: &str, e: String| Check::fail(format!("{name} {what}"), e);
    let plan = plan(ctx.game, build).map_err(|e| fail("layout", e))?;
    let frontend = ctx
        .config
        .tool(&ctx.config.tools.frontend, "[tools] frontend")
        .map_err(|e| fail("frontend", e))?
        .to_path_buf();
    let dir = ctx
        .dir(&["layout", name])
        .map_err(|e| fail("work dir", e))?;
    let layout = ctx.repo.join(&plan.layout);
    let script = ctx.repo.join(&plan.script);
    let mut checks = Vec::new();

    // 1. The unordered first link.
    println!("layout {name}: first link ({:?})", build.unordered_env);
    let built = ctx.timed(&format!("layout:{name}:first"), || {
        super::build::run_build(
            ctx,
            build,
            "layout-first",
            &build.unordered_env,
            &unordered_skips(build),
        )
    });
    if !built.passed() {
        return Err(fail("first link", first_failure(&built)));
    }
    let first =
        keep(build, &plan, &ctx.repo, &dir.join("first")).map_err(|e| fail("first link", e))?;
    // After the first link: a fresh clone hydrates its pinned SDK (and psoxide-pgo) in its build.
    let pgo = super::speed::pgo_binary(ctx).map_err(|e| fail("psoxide-pgo", e))?;
    if !script.is_file() {
        return Err(fail(
            "link_script",
            format!(
                "{} is missing after the first link: link_script names the script the ship link \
                 places with",
                plan.script
            ),
        ));
    }

    // 2. The seed: the committed layout if it places on this link.
    let seed_check = dir.join("seed-check.order");
    let places = layout.is_file()
        && pgo_ok(
            ctx,
            &pgo,
            &[
                "place",
                &path(&layout),
                &path(&first.place_map),
                &path(&first.place_exe),
                &path(&script),
                &path(&seed_check),
            ],
            &dir.join("seed-check.log"),
        )
        .map_err(|e| fail("seed", e))?;
    let need_words = !places;
    println!(
        "layout {name}: seed {}",
        if places {
            "the committed layout (it places on the first link)"
        } else {
            "greedy counts from the window replays (the committed layout does not place)"
        }
    );

    // 3. One fetch trace (and per-word counts when the seed needs them) per window.
    let help = util::run_logged(
        &[path(&frontend), "launch".into(), "--help".into()],
        &ctx.repo,
        &ctx.child_env(&ctx.work.join("guest-stage")),
        &dir.join("frontend-help.log"),
        Some(15),
    )
    .map_err(|e| fail("frontend", e))?;
    let by_poll = help.code == 0 && supports_poll_start(&help.output);
    facts.insert(
        format!("layout/{name}/trace_start"),
        if by_poll { "poll" } else { "located tick" }.into(),
    );
    let mut traces = Vec::new();
    let mut words = Vec::new();
    for w in ctx.game.layout_windows(name) {
        let (tape, polls) = super::speed::resolve_window(
            ctx,
            w,
            build,
            &first.cue,
            &first.disc_digest,
            &frontend,
            facts,
        )?;
        let traced = trace(
            ctx,
            w,
            &frontend,
            &first.cue,
            tape.as_deref(),
            polls,
            &dir,
            need_words,
            by_poll,
        )
        .map_err(|e| fail(&format!("{} trace", w.name), e))?;
        println!(
            "layout {name}: {} polls {}..{} from route tick {}",
            w.name, polls[0], polls[1], traced.start
        );
        facts.insert(
            format!("layout/{name}/{}", w.name),
            format!(
                "polls {}..{} route tick {}",
                polls[0], polls[1], traced.start
            ),
        );
        traces.push(TraceArg {
            name: w.name.clone(),
            map: first.map.clone(),
            exe: first.exe.clone(),
            trace: traced.trace,
            weight: w.weight.unwrap_or(1),
        });
        words.extend(traced.words.map(|counts| (w.name.clone(), counts)));
    }
    let seed = dir.join("seed.layout");
    if places {
        std::fs::copy(&layout, &seed).map_err(|e| fail("seed", format!("copy layout: {e}")))?;
    } else {
        let args = greedy_argv(
            &first.map,
            &first.exe,
            &words,
            first.overlays.as_deref(),
            &seed,
        );
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        if !pgo_ok(ctx, &pgo, &refs, &dir.join("seed-greedy.log")).map_err(|e| fail("seed", e))? {
            return Err(fail(
                "seed",
                format!(
                    "psoxide-pgo layout failed; log {}",
                    dir.join("seed-greedy.log").display()
                ),
            ));
        }
    }

    // 4. The search, written over the layout file.
    let argv = search_argv(
        &pgo,
        &seed,
        (&first.place_map, &first.place_exe),
        &script,
        &layout,
        &traces,
        first.overlays.as_deref(),
        ctx.config.budget.jobs.max(1),
    );
    let log = dir.join("search.log");
    let done = ctx
        .timed(&format!("layout:{name}:search"), || {
            util::run_logged(&argv, &ctx.repo, &[], &log, None)
        })
        .map_err(|e| fail("search", e))?;
    if done.code != 0 {
        return Err(fail(
            "search",
            format!(
                "psoxide-pgo search exited {}; log {}",
                done.code,
                log.display()
            ),
        ));
    }
    let text = std::fs::read_to_string(&layout).map_err(|e| fail("search", e.to_string()))?;
    check_search(&done.output, &text)
        .map_err(|e| fail("search", format!("{e}; log {}", log.display())))?;
    let stalls: Vec<&str> = done
        .output
        .lines()
        .filter(|l| l.starts_with("  ") && l.ends_with(" stall cycles"))
        .collect();
    checks.push(Check::pass(
        format!("{name} searched"),
        format!("{} ({})", plan.layout, stalls.join("; ")),
    ));
    for line in &stalls {
        if let Some((window, rest)) = line.split_once(':') {
            facts.insert(
                format!("layout/{name}/{}/stalls", window.trim()),
                rest.trim().to_string(),
            );
        }
    }

    // 5. The relink with the new layout, and the proof that it follows the search.
    let relinked = ctx.timed(&format!("layout:{name}:relink"), || {
        super::build::run_build(ctx, build, "layout-relink", &BTreeMap::new(), &[])
    });
    if !relinked.passed() {
        return Err(fail("relink", first_failure(&relinked)));
    }
    if let Some(check) = super::build::order_check(ctx, build) {
        let failed = check.status != crate::report::Status::Pass;
        checks.push(check.clone());
        if failed {
            return Err(check);
        }
    }
    let relink_map = build.out_dir(&ctx.repo).join(&plan.place_map);
    let proof = prove(
        ctx,
        &pgo,
        &plan,
        &layout,
        &first,
        &script,
        &relink_map,
        &dir,
    )
    .map_err(|e| fail("follows the search", e))?;
    checks.push(Check::pass(format!("{name} follows the search"), proof));

    // Every other build that links the same layout file must still link.
    for other in ctx
        .game
        .builds
        .iter()
        .filter(|b| b.name != build.name && b.layout_files.contains(&plan.layout))
    {
        let done = super::build::run_build(ctx, other, "layout-also", &BTreeMap::new(), &[]);
        if !done.passed() {
            return Err(Check::fail(
                format!("{} links {}", other.name, plan.layout),
                first_failure(&done),
            ));
        }
        checks.push(Check::pass(
            format!("{} links {}", other.name, plan.layout),
            "",
        ));
    }
    Ok(checks)
}

/// The collected files an unordered link does not write: the ordering file and its sidecar.
fn unordered_skips(build: &Build) -> Vec<String> {
    build
        .order
        .iter()
        .flat_map(|o| [o.clone(), format!("{o}.placed")])
        .collect()
}

/// The independent proof: the order `place` gives the first link from the searched layout,
/// followed by the relink's map with every placed function at the address the search scored.
#[allow(clippy::too_many_arguments)]
fn prove(
    ctx: &Ctx<'_>,
    pgo: &Path,
    plan: &Plan,
    layout: &Path,
    first: &Link,
    script: &Path,
    relink_map: &Path,
    dir: &Path,
) -> Result<String, String> {
    let order = dir.join("check.order");
    let place_log = dir.join("check-place.log");
    let placed = util::run_logged(
        &owned(&[
            &path(pgo),
            "place",
            &path(layout),
            &path(&first.place_map),
            &path(&first.place_exe),
            &path(script),
            &path(&order),
        ]),
        &ctx.repo,
        &[],
        &place_log,
        None,
    )?;
    if placed.code != 0
        || !placed
            .output
            .lines()
            .any(|l| l.starts_with("recorded placement: "))
    {
        return Err(format!(
            "the searched layout does not place with its recorded placement on the first link; \
             log {}",
            place_log.display()
        ));
    }
    let same = util::sha256_file(relink_map)? == util::sha256_file(&first.place_map)?;
    if same {
        return Err(format!(
            "the relink's map equals the unordered first link's: the build ignored {}, or its \
             unordered_env does not apply to the ship link",
            plan.layout
        ));
    }
    let followed_log = dir.join("check-followed.log");
    let done = util::run_logged(
        &owned(&[&path(pgo), "followed", &path(&order), &path(relink_map)]),
        &ctx.repo,
        &[],
        &followed_log,
        None,
    )?;
    let line = done
        .output
        .lines()
        .find(|l| l.starts_with("followed: "))
        .unwrap_or("")
        .to_string();
    match (done.code, followed_counts(&line)) {
        (0, Some((at, of))) if of > 0 && at == of => Ok(line),
        (_, Some((at, of))) => Err(format!(
            "{at} of {of} placed functions sit where the search scored them: the relink does not \
             match the search's link. Check link_script (now {}) is the script the ship link \
             places with, and place_map/place_exe (now {}, {}) the link `place` sees; log {}",
            plan.script,
            plan.place_map,
            plan.place_exe,
            followed_log.display()
        )),
        _ => Err(format!(
            "psoxide-pgo followed reported no count (exit {}); log {}",
            done.code,
            followed_log.display()
        )),
    }
}

/// One traced window, as `search` takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceArg {
    pub name: String,
    pub map: PathBuf,
    pub exe: PathBuf,
    pub trace: PathBuf,
    pub weight: u32,
}

/// The `psoxide-pgo layout` arguments for the greedy seed: the traced link, each window's
/// per-word counts and the seed it writes. With an overlay manifest every log is named by its
/// window, so its overlay code goes to the overlays that window loads.
pub fn greedy_argv(
    map: &Path,
    exe: &Path,
    words: &[(String, PathBuf)],
    overlays: Option<&Path>,
    out: &Path,
) -> Vec<String> {
    let mut args = vec!["layout".to_string(), path(map), path(exe)];
    match overlays {
        None => args.extend(words.iter().map(|(_, w)| path(w))),
        Some(manifest) => {
            for (name, w) in words {
                args.extend(["--window".into(), name.clone(), path(w)]);
            }
            args.extend(["--overlays".into(), path(manifest)]);
        }
    }
    args.push(path(out));
    args
}

/// The `psoxide-pgo search` command line: the seed, the first link `place` sees, the script,
/// the layout it writes, every trace and every weight other than 1, the overlay manifest when
/// the program has one, and the thread count.
#[allow(clippy::too_many_arguments)]
pub fn search_argv(
    pgo: &Path,
    seed: &Path,
    (place_map, place_exe): (&Path, &Path),
    script: &Path,
    out: &Path,
    traces: &[TraceArg],
    overlays: Option<&Path>,
    threads: usize,
) -> Vec<String> {
    let mut argv = vec![
        path(pgo),
        "search".into(),
        path(seed),
        path(place_map),
        path(place_exe),
        path(script),
        path(out),
    ];
    for t in traces {
        argv.extend([
            "--trace".into(),
            t.name.clone(),
            path(&t.map),
            path(&t.exe),
            path(&t.trace),
        ]);
    }
    for t in traces.iter().filter(|t| t.weight != 1) {
        argv.extend(["--weight".into(), format!("{}={}", t.name, t.weight)]);
    }
    if let Some(manifest) = overlays {
        argv.extend(["--overlays".into(), path(manifest)]);
    }
    argv.extend(["--threads".into(), threads.to_string()]);
    argv
}

/// The search's log must show the conflict search, and the layout it wrote the stamp a conflict
/// search writes (`method conflict passes N`, or `rounds N seed 0` from an older pinned tool).
pub fn check_search(log: &str, layout: &str) -> Result<(), String> {
    if !log
        .lines()
        .any(|l| l.starts_with("search: method conflict "))
    {
        return Err(
            "the search log shows no conflict search: the game's pinned psoxide-pgo predates \
             it (repin)"
                .into(),
        );
    }
    // `method conflict passes N`, or `rounds N seed 0` from a pinned psoxide-pgo before the
    // stamp named its method.
    match super::install::search_stamp(layout) {
        Some(super::install::LayoutStamp::Conflict { .. }) => Ok(()),
        Some(super::install::LayoutStamp::Random { rounds, seed }) => Err(format!(
            "the layout carries `rounds {rounds} seed {seed}`, not a conflict search's stamp"
        )),
        None => Err("the layout carries no search stamp".into()),
    }
}

/// `(at, of)` from psoxide-pgo's `followed: ...; AT of the OF placed ...` line.
pub fn followed_counts(line: &str) -> Option<(u32, u32)> {
    let (_, rest) = line.split_once("; ")?;
    let mut words = rest.split_whitespace();
    let at = words.next()?.parse().ok()?;
    if words.next()? != "of" || words.next()? != "the" {
        return None;
    }
    let of = words.next()?.parse().ok()?;
    (words.next()? == "placed").then_some((at, of))
}

/// The `route_tick` of the first route-log row at or past `poll` port-1 polls.
pub fn route_tick_at(route: &str, poll: u32) -> Result<u64, String> {
    let mut lines = route.lines();
    let header: Vec<&str> = lines.next().unwrap_or("").split(',').collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .ok_or_else(|| format!("the route log has no {name} column"))
    };
    let (tick_at, polls_at) = (column("route_tick")?, column("port1_polls")?);
    for line in lines {
        let fields: Vec<&str> = line.split(',').collect();
        let number = |at: usize| -> Option<u64> { fields.get(at)?.parse().ok() };
        if number(polls_at).is_some_and(|p| p >= u64::from(poll)) {
            return number(tick_at).ok_or_else(|| format!("bad route_tick in `{line}`"));
        }
    }
    Err(format!("the replay never reached poll {poll}"))
}

/// The files one window's traced replay wrote.
struct Traced {
    start: u64,
    trace: PathBuf,
    words: Option<PathBuf>,
}

fn supports_poll_start(help: &str) -> bool {
    help.split(|c: char| c.is_whitespace() || c == ',')
        .any(|flag| flag == "--profile-start-poll")
}

fn trace_start_args(poll: u32, located: Option<u64>, words: bool) -> Vec<String> {
    let Some(tick) = located else {
        return vec!["--profile-start-poll".into(), poll.to_string()];
    };
    let mut args = vec!["--fetch-trace-start-route-tick".into(), tick.to_string()];
    if words {
        args.extend(["--pc-line-start-route-tick".into(), tick.to_string()]);
    }
    args
}

/// Trace a window and optionally collect its per-word counts.
#[allow(clippy::too_many_arguments)]
fn trace(
    ctx: &Ctx<'_>,
    w: &Window,
    frontend: &Path,
    cue: &Path,
    tape: Option<&Path>,
    polls: [u32; 2],
    dir: &Path,
    words: bool,
    by_poll: bool,
) -> Result<Traced, String> {
    let wdir = dir.join("trace").join(&w.name);
    std::fs::create_dir_all(&wdir).map_err(|e| format!("create {}: {e}", wdir.display()))?;
    let cfg = wdir.join("cfg");
    let base = |stop: u32| {
        let mut argv = vec![
            path(frontend),
            "launch".into(),
            "--path".into(),
            path(cue),
            "--config-dir".into(),
            path(&cfg),
        ];
        if let Some(t) = tape {
            argv.extend(["--input-tape".into(), path(t)]);
        }
        argv.extend(w.frontend_args());
        argv.extend([
            "--steps".into(),
            STEPS.into(),
            "--stop-at-poll".into(),
            stop.to_string(),
        ]);
        argv
    };
    let env = ctx.child_env(&ctx.work.join("guest-stage"));
    let route = wdir.join("route.csv");
    let read_start = || {
        let text = std::fs::read_to_string(&route)
            .map_err(|e| format!("read {}: {e}", route.display()))?;
        route_tick_at(&text, polls[0])
    };
    let located = if by_poll {
        None
    } else {
        let mut locate = base(polls[0].saturating_add(LOCATE_MARGIN));
        locate.extend(["--route-log".into(), path(&route)]);
        let log = wdir.join("locate.log");
        let done = ctx.machine("emu", || {
            util::run_logged(&locate, &ctx.repo, &env, &log, None)
        })?;
        if done.code != 0 {
            return Err(format!(
                "the locating replay exited {}; log {}",
                done.code,
                log.display()
            ));
        }
        Some(read_start()?)
    };
    let out = dir.join("trace").join(format!("{}.trace", w.name));
    let counts = dir.join("trace").join(format!("{}.words", w.name));
    let mut traced = base(polls[1]);
    traced.extend(["--fetch-trace-log".into(), path(&out)]);
    if by_poll {
        traced.extend(["--route-log".into(), path(&route)]);
    }
    traced.extend(trace_start_args(polls[0], located, words));
    if words {
        traced.extend([
            "--pc-log-words".into(),
            "--pc-line-log".into(),
            path(&counts),
        ]);
    }
    let log = wdir.join("trace.log");
    let done = ctx.machine("emu", || {
        util::run_logged(&traced, &ctx.repo, &env, &log, None)
    })?;
    if done.code != 0 {
        return Err(format!(
            "the traced replay exited {}; log {}",
            done.code,
            log.display()
        ));
    }
    if std::fs::metadata(&out).map_or(true, |m| m.len() == 0) {
        return Err(format!("empty trace; log {}", log.display()));
    }
    let start = match located {
        Some(tick) => tick,
        None => read_start()?,
    };
    Ok(Traced {
        start,
        trace: out,
        words: words.then_some(counts),
    })
}

/// Run psoxide-pgo; `Ok(true)` when it exited 0.
fn pgo_ok(ctx: &Ctx<'_>, pgo: &Path, args: &[&str], log: &Path) -> Result<bool, String> {
    let mut argv = vec![path(pgo)];
    argv.extend(args.iter().map(|a| (*a).to_string()));
    Ok(util::run_logged(&argv, &ctx.repo, &[], log, None)?.code == 0)
}

fn first_failure(outcome: &Outcome) -> String {
    outcome
        .checks
        .iter()
        .find(|c| c.status != crate::report::Status::Pass)
        .map_or_else(|| "failed".to_string(), |c| c.detail.clone())
}

fn path(p: &Path) -> String {
    p.display().to_string()
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_and_optional_word_counts_share_one_boundary() {
        assert!(supports_poll_start("  --profile-start-poll <POLL>"));
        assert!(!supports_poll_start("--profile-start-poll-extra"));
        for words in [true, false] {
            assert_eq!(
                trace_start_args(17, None, words),
                ["--profile-start-poll", "17"]
            );
        }
        assert_eq!(
            trace_start_args(17, Some(31), true),
            [
                "--fetch-trace-start-route-tick",
                "31",
                "--pc-line-start-route-tick",
                "31"
            ]
        );
        assert_eq!(
            trace_start_args(17, Some(31), false),
            ["--fetch-trace-start-route-tick", "31"]
        );
    }

    const GAME: &str = r#"
schema = 1
name = "Game"
repository = "o/game"

[[build]]
name = "ship"
out = "build/ship"
commands = [["make", "ship"]]
disc = "game.cue"
map = "game.map"
exe = "game.exe"
order = "game.order"
layout_files = ["pgo/game.layout"]
unordered_env = { GAME_NO_LAYOUT = "1" }

[[build]]
name = "gate"
out = "build/gate"
commands = [["make", "gate"]]
disc = "game.cue"
map = "game.map"

[[speed]]
name = "train"
build = "ship"
tape = "pgo/train.pxtape"
polls = [100, 900]

[[speed]]
name = "gated"
build = "gate"
tape = "pgo/train.pxtape"
polls = [100, 900]

[[trace]]
name = "menu"
build = "ship"
polls = [50, 400]
weight = 2
launch_args = ["--pad-pulses", "0x4000@100+4"]
"#;

    fn game(text: &str) -> crate::game::Game {
        crate::game::Game::parse(text).expect("game file parses")
    }

    #[test]
    fn plan_defaults_and_windows() {
        let g = game(GAME);
        let p = plan(&g, g.build("ship").expect("ship")).expect("plan");
        assert_eq!(p.layout, "pgo/game.layout");
        assert_eq!(p.script, DEFAULT_LINK_SCRIPT);
        assert_eq!(
            (p.place_map.as_str(), p.place_exe.as_str()),
            ("game.map", "game.exe")
        );
        assert_eq!(p.windows, ["train", "menu"]);
        assert_eq!(g.layout_windows("gate").len(), 1);
    }

    #[test]
    fn holdouts_keep_their_speed_rows_but_never_train_the_layout() {
        let text = GAME.replacen(
            "[[speed]]",
            "[[speed]]\nholdout = true\nmodels = ['mister']",
            1,
        );
        let g = game(&text);
        assert_eq!(g.windows[0].rows()[1].0, "train@mister");
        assert_eq!(plan(&g, &g.builds[0]).unwrap().windows, ["menu"]);
        assert_eq!(g.layout_windows("gate").len(), 1);
        let normal = game(&text.replace("holdout = true", "holdout = false"));
        assert_eq!(
            plan(&normal, &normal.builds[0]).unwrap().windows,
            ["train", "menu"]
        );
        let only = game(text.split_once("[[trace]]").unwrap().0);
        assert!(plan(&only, &only.builds[0])
            .unwrap_err()
            .contains("non-holdout"));
    }

    #[test]
    fn holdouts_cannot_be_traces_weighted_or_duplicate() {
        let held = GAME.replacen("[[speed]]", "[[speed]]\nholdout = true", 1);
        for (text, message) in [
            (format!("{GAME}holdout = true"), "only to [[speed]]"),
            (format!("{GAME}holdout = false"), "only to [[speed]]"),
            (
                held.replace("holdout = true", "holdout = true\nweight = 2"),
                "weight",
            ),
            (held.replace("\"menu\"", "\"train\""), "two traced windows"),
        ] {
            let error = crate::game::Game::parse(&text).unwrap_err();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn plan_uses_the_named_script_and_place_image() {
        let text = GAME.replace(
            "unordered_env = { GAME_NO_LAYOUT = \"1\" }",
            "unordered_env = { GAME_NO_LAYOUT = \"1\" }\nlink_script = \"build/game.ld\"\n\
             place_map = \"resident.map\"\nplace_exe = \"runtime.exe\"",
        );
        let g = game(&text);
        let p = plan(&g, g.build("ship").expect("ship")).expect("plan");
        assert_eq!(p.script, "build/game.ld");
        assert_eq!(
            (p.place_map.as_str(), p.place_exe.as_str()),
            ("resident.map", "runtime.exe")
        );
        assert_eq!((p.map.as_str(), p.exe.as_str()), ("game.map", "game.exe"));
    }

    #[test]
    fn plan_names_the_missing_field() {
        let cases = [
            (
                "unordered_env = { GAME_NO_LAYOUT = \"1\" }\n",
                "unordered_env",
            ),
            ("exe = \"game.exe\"\n", "declares no exe"),
            ("order = \"game.order\"\n", "declares no order"),
        ];
        for (line, want) in cases {
            let g = game(&GAME.replacen(line, "", 1));
            let e = plan(&g, g.build("ship").expect("ship")).expect_err(want);
            assert!(e.contains(want), "{want}: {e}");
        }
    }

    #[test]
    fn the_unordered_link_skips_the_ordering_file() {
        let g = game(GAME);
        assert_eq!(
            unordered_skips(g.build("ship").expect("ship")),
            ["game.order", "game.order.placed"]
        );
        assert!(unordered_skips(g.build("gate").expect("gate")).is_empty());
    }

    #[test]
    fn layout_fields_need_layout_files() {
        let text = GAME.replace(
            "map = \"game.map\"\n\n[[speed]]",
            "map = \"game.map\"\nlink_script = \"x.ld\"\n\n[[speed]]",
        );
        let e = crate::game::Game::parse(&text).expect_err("link_script without layout_files");
        assert!(e.contains("link_script"), "{e}");
        let text = GAME.replace(
            "map = \"game.map\"\n\n[[speed]]",
            "map = \"game.map\"\noverlays = \"game.overlays\"\n\n[[speed]]",
        );
        let e = crate::game::Game::parse(&text).expect_err("overlays without layout_files");
        assert!(e.contains("overlays"), "{e}");
    }

    #[test]
    fn trace_rows_are_checked() {
        let zero = GAME.replace("weight = 2", "weight = 0");
        assert!(crate::game::Game::parse(&zero)
            .expect_err("weight 0")
            .contains("weight"));
        let dup = GAME.replace("name = \"menu\"", "name = \"train\"");
        assert!(crate::game::Game::parse(&dup)
            .expect_err("duplicate")
            .contains("two traced windows"));
        let gate = GAME.replace(
            "build = \"ship\"\npolls = [50, 400]",
            "build = \"gate\"\npolls = [50, 400]",
        );
        assert!(crate::game::Game::parse(&gate)
            .expect_err("trace on a build with no layout")
            .contains("names no layout_files"));
    }

    #[test]
    fn search_argv_lists_traces_weights_and_threads() {
        let t = |name: &str, weight| TraceArg {
            name: name.into(),
            map: "f/image.map".into(),
            exe: "f/image.exe".into(),
            trace: format!("t/{name}.trace").into(),
            weight,
        };
        let argv = search_argv(
            Path::new("pgo"),
            Path::new("seed.layout"),
            (Path::new("f/place.map"), Path::new("f/place.exe")),
            Path::new("x.ld"),
            Path::new("pgo/game.layout"),
            &[t("train", 1), t("menu", 2)],
            None,
            3,
        );
        assert_eq!(
            argv.join(" "),
            "pgo search seed.layout f/place.map f/place.exe x.ld pgo/game.layout \
             --trace train f/image.map f/image.exe t/train.trace \
             --trace menu f/image.map f/image.exe t/menu.trace --weight menu=2 --threads 3"
        );
        assert!(!argv
            .iter()
            .any(|a| a == "--rounds" || a == "--seed" || a == "--method"));
        let with = search_argv(
            Path::new("pgo"),
            Path::new("seed.layout"),
            (Path::new("f/place.map"), Path::new("f/place.exe")),
            Path::new("x.ld"),
            Path::new("pgo/game.layout"),
            &[t("train", 1)],
            Some(Path::new("f/image.overlays")),
            3,
        );
        assert!(with
            .join(" ")
            .ends_with("--overlays f/image.overlays --threads 3"));
    }

    #[test]
    fn greedy_seed_names_each_window_when_the_program_has_overlays() {
        let words = vec![
            ("level1".to_string(), PathBuf::from("t/level1.words")),
            ("level2".to_string(), PathBuf::from("t/level2.words")),
        ];
        let (map, exe, out) = (
            Path::new("f/image.map"),
            Path::new("f/image.exe"),
            Path::new("s"),
        );
        assert_eq!(
            greedy_argv(map, exe, &words, None, out).join(" "),
            "layout f/image.map f/image.exe t/level1.words t/level2.words s"
        );
        assert_eq!(
            greedy_argv(map, exe, &words, Some(Path::new("f/o")), out).join(" "),
            "layout f/image.map f/image.exe --window level1 t/level1.words \
             --window level2 t/level2.words --overlays f/o s"
        );
    }

    #[test]
    fn search_must_be_a_conflict_search() {
        let layout = |stamp: &str| format!("# psoxide-pgo layout 1\n{stamp}\nf 1\n");
        let log = "search: method conflict share 0.999 passes 4 top 64 offsets 6: 90 window \
                   replays, 3 moves kept, objective 2.0000 -> 1.8000 in 60 s\n";
        assert!(check_search(
            log,
            &layout("# psoxide-pgo searched: method conflict passes 4")
        )
        .is_ok());
        assert!(check_search(log, &layout("# psoxide-pgo searched: rounds 4 seed 0")).is_ok());
        assert!(
            check_search(log, &layout("# psoxide-pgo searched: rounds 600 seed 1"))
                .expect_err("old stamp")
                .contains("seed 1")
        );
        assert!(check_search(log, &layout("# other")).is_err());
        assert!(check_search(
            "search: 600 rounds\n",
            &layout("# psoxide-pgo searched: rounds 4 seed 0")
        )
        .expect_err("old tool")
        .contains("repin"));
    }

    #[test]
    fn followed_line_counts() {
        assert_eq!(
            followed_counts(
                "followed: all 900 ordered functions in order; 640 of the 640 placed start where \
                 the model put them"
            ),
            Some((640, 640))
        );
        assert_eq!(
            followed_counts(
                "followed: all 9 ordered functions in order; 0 of the 389 placed start"
            ),
            Some((0, 389))
        );
        assert_eq!(followed_counts("followed: nothing"), None);
    }

    #[test]
    fn route_tick_of_the_first_poll() {
        let csv = "route_tick,port1_polls,x\n10,0,a\n11,99,a\n12,100,a\n13,101,a\n";
        assert_eq!(route_tick_at(csv, 100), Ok(12));
        assert_eq!(route_tick_at(csv, 0), Ok(10));
        assert!(route_tick_at(csv, 500)
            .expect_err("never")
            .contains("poll 500"));
        assert!(route_tick_at("a,b\n1,2\n", 1)
            .expect_err("no column")
            .contains("route_tick"));
    }
}
