//! Quick feedback only. The full tier always schedules the complete matrix.
use crate::game::{Game, Journeys};
use crate::stage::journeys;
use crate::{journey, util, Options};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct Selection {
    names: BTreeSet<String>,
    changed: BTreeSet<PathBuf>,
}

fn changed_paths(repo: &Path, rev: &str) -> Result<BTreeSet<PathBuf>, String> {
    let commit = util::git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ],
    )?;
    let mut paths = BTreeSet::new();
    // Include both sides of renames, current working changes and new nonignored files.
    for args in [
        &[
            "diff",
            "--relative",
            "--no-ext-diff",
            "--name-only",
            "--no-renames",
            "-z",
            &commit,
            "--",
        ][..],
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ] {
        let bytes = util::git_stdin(repo, args, &[], &[])?;
        for file in bytes.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            paths.insert(
                repo.join(std::str::from_utf8(file).map_err(|_| "changed path is not UTF-8")?),
            );
        }
    }
    Ok(paths)
}

impl Selection {
    fn new(o: &Options, spec: &Journeys) -> Result<Self, String> {
        let mut names = BTreeSet::new();
        let mut changed = BTreeSet::new();
        if o.journeys.is_empty() {
            names.extend(spec.precheck.iter().cloned());
        } else {
            names.extend(o.journeys.iter().cloned());
        }
        if let Some(rev) = &o.changed_since {
            changed = changed_paths(&o.repo, rev)?;
            for path in journeys::files(&o.repo, &spec.files)? {
                if changed.contains(&path) {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        if spec.instances.iter().any(|name| name == stem) {
                            names.insert(stem.to_owned());
                        }
                    }
                }
            }
            for (prefix, tests) in &spec.impact {
                let p = Path::new(prefix);
                if prefix.is_empty()
                    || p.is_absolute()
                    || p.components().any(|c| c == std::path::Component::ParentDir)
                    || tests.is_empty()
                {
                    return Err(format!("invalid journeys.impact rule {prefix:?}"));
                }
                if changed.iter().any(|file| file.starts_with(o.repo.join(p))) {
                    names.extend(tests.iter().cloned());
                }
            }
        }
        if names
            .iter()
            .any(|name| name.trim().is_empty() || name.contains('/'))
        {
            return Err("select a journey by file stem".into());
        }
        Ok(Self { names, changed })
    }

    pub fn named(&self, spec: &Journeys, id: &str) -> bool {
        self.names.iter().any(|n| matches_name(n, id, spec))
    }

    pub fn needs_inputs(&self) -> bool {
        !self.changed.is_empty()
    }

    fn touched(&self, path: &Path) -> bool {
        // A relative fixture may have been deleted, so canonicalize cannot be relied on.
        let mut normalized = PathBuf::new();
        for c in path.components() {
            if c == std::path::Component::ParentDir {
                normalized.pop();
            } else {
                normalized.push(c);
            }
        }
        self.changed.contains(&normalized)
    }

    pub fn includes(&self, repo: &Path, spec: &Journeys, info: &journey::Info) -> bool {
        if self.named(spec, &info.id) {
            return true;
        }
        if self.changed.is_empty() {
            return false;
        }
        let root = journey::root(&info.path);
        let golden = journeys::golden_dir(repo, spec, info);
        self.touched(&info.path)
            || info
                .inputs
                .iter()
                .any(|file| self.touched(&root.join(file)))
            || info
                .goldens
                .iter()
                .any(|name| self.touched(&golden.join(format!("{name}.png"))))
    }

    pub fn verify(&self, spec: &Journeys, ids: &BTreeSet<&str>) -> Result<(), String> {
        for name in &self.names {
            if !ids.iter().any(|id| matches_name(name, id, spec)) {
                return Err(format!("no runnable real-model journey for {name:?}"));
            }
        }
        if ids.is_empty() {
            return Err("no runnable journeys selected".into());
        }
        Ok(())
    }
}

fn matches_name(name: &str, id: &str, spec: &Journeys) -> bool {
    id == name
        || (spec.instances.iter().any(|t| t == name)
            && id.strip_prefix(name).is_some_and(|s| s.starts_with('-')))
}

pub fn configure(o: &Options, game: &mut Game) -> Result<(), String> {
    if o.journeys.is_empty() && o.changed_since.is_none() {
        return Ok(());
    }
    let spec = game.journeys.as_mut().ok_or("game declares no journeys")?;
    spec.selection = Some(Selection::new(o, spec)?);
    Ok(())
}

pub fn plan(o: &Options) -> Result<(), String> {
    if o.tier != crate::Tier::Quick || o.all_models || !o.stages.is_empty() {
        return Err("plan previews quick journeys only".into());
    }
    let game = Game::load(&o.repo)?;
    let spec = game.journeys.as_ref().ok_or("game declares no journeys")?;
    let selection = Selection::new(o, spec)?;
    let paths = journeys::files(&o.repo, &spec.files)?;
    if paths.is_empty() {
        return Err(format!(
            "no local files match {}. Build generated journeys before previewing",
            spec.files.join(", ")
        ));
    }
    let mut ids = BTreeSet::new();
    for path in &paths {
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        if spec
            .only_on
            .get(id.as_ref())
            .is_some_and(|only| !only.models.iter().any(|m| m == "real"))
        {
            continue;
        }
        if selection.named(spec, &id)
            || (selection.needs_inputs()
                && selection.includes(&o.repo, spec, &journey::inspect(path, &spec.clocks)?))
        {
            ids.insert(id.into_owned());
        }
    }
    for id in &ids {
        println!("  {id}");
    }
    println!(
        "{} of {} local journeys selected (templates expand at build time)",
        ids.len(),
        paths.len()
    );
    selection.verify(spec, &ids.iter().map(String::as_str).collect())
}
