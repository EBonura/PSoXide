//! Exercise the CLI with no emulator, SDK checkout, original assets or network.
use std::fs;
use std::process::Command;

#[test]
fn missing_source_tape_stops_before_build_unless_diagnostics_are_requested() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    assert!(Command::new("git")
        .current_dir(&repo)
        .args(["init", "-q"])
        .status()
        .unwrap()
        .success());
    let config = repo.join("config.toml");
    fs::write(&config, format!("work = {:?}\n", repo.join("work"))).unwrap();
    fs::write(
        repo.join("psoxide-test.toml"),
        r#"
schema = 1
name = "Test"
repository = "o/game"
[[build]]
name = "ship"
out = "build/ship"
commands = [["touch", "BUILD_RAN"]]
disc = "Game.cue"
[journeys]
files = ["tests/*.toml"]
precheck = ["walk"]
"#,
    )
    .unwrap();
    fs::create_dir(repo.join("tests")).unwrap();
    fs::write(
        repo.join("tests/walk.toml"),
        r#"
name = "walk"
pad = "dualshock"
disc = "build/ship/Game.cue"
[[step]]
tape = "tests/missing.pxtape"
"#,
    )
    .unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_psoxide-test"))
            .current_dir(&repo)
            .env("PSOXIDE_TEST_CONFIG", &config)
            .arg("run")
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    for tier in ["quick", "full"] {
        let report = run(&["--tier", tier]);
        assert!(report.contains("missing.pxtape"), "{report}");
        assert!(!repo.join("BUILD_RAN").exists());
    }
    let report = run(&["--keep-going"]);
    assert!(repo.join("BUILD_RAN").exists(), "{report}");
}

#[test]
fn quick_plan_tracks_changes_and_never_narrows_release_checks() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        assert!(Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q"]);
    fs::create_dir(repo.join("routes")).unwrap();
    fs::create_dir_all(repo.join("src/map")).unwrap();
    fs::write(
        repo.join("psoxide-test.toml"),
        r#"
schema = 1
name = "Test"
repository = "o/game"
[[build]]
name = "ship"
out = "build/ship"
commands = [["touch", "BUILD_RAN"]]
disc = "Game.cue"
[journeys]
files = "routes/*.toml"
precheck = ["boot"]
[journeys.impact]
"src/map" = ["walk"]
"src/maps" = ["unrelated"]
"#,
    )
    .unwrap();
    for name in ["walk", "boot", "taped", "direct", "unrelated"] {
        let step = if name == "taped" {
            "[[step]]\ntape = '../a tape'"
        } else {
            ""
        };
        fs::write(
            repo.join(format!("routes/{name}.toml")),
            format!("pad = 'dualshock'\n{step}"),
        )
        .unwrap();
    }
    fs::write(repo.join("a tape"), "original").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "initial",
    ]);
    let run = |args: &[&str], ok: bool| {
        let out = Command::new(env!("CARGO_BIN_EXE_psoxide-test"))
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), ok, "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(run(&["plan"], true).contains("1 of 5"));
    fs::write(repo.join("src/map/new file.rs"), "").unwrap();
    fs::write(repo.join("a tape"), "changed").unwrap();
    fs::write(repo.join("routes/direct.toml"), "pad = 'digital'").unwrap();
    git(&["add", "routes/direct.toml"]);
    let plan = run(&["plan", "--changed-since", "HEAD"], true);
    assert!(
        plan.contains("4 of 5") && !plan.contains("unrelated"),
        "{plan}"
    );
    fs::write(repo.join("routes/unrelated.toml"), "invalid TOML").unwrap();
    assert!(run(&["plan", "--journey", "walk", "--journey", "direct"], true).contains("2 of 5"));
    run(&["plan", "--journey", "unknown"], false);
    run(&["run", "--journey", "boot", "--tier", "full"], false);
    run(&["install", "--journey", "boot"], false);
    run(&["bless", "--changed-since", "HEAD"], false);
    assert!(!repo.join("BUILD_RAN").exists());
}
