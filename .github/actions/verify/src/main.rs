//! Validate the checked-in contract without executing game commands or loading assets.
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::{env, fs};
use toml::Table;
type R<T> = Result<T, Box<dyn std::error::Error>>;
fn hash(s: &str, n: usize) -> R<&str> {
    if s.len() != n || !s.bytes().all(|c| c.is_ascii_hexdigit()) || s.bytes().all(|c| c == b'0') {
        return Err(
            format!("expected {n} hexadecimal digits for a nonzero revision or digest").into(),
        );
    }
    Ok(s)
}
fn manifest(root: &Path, file: &str) -> R<Table> {
    let t = fs::read_to_string(root.join(file))?.parse::<Table>()?;
    if t.get("schema").and_then(|x| x.as_integer()) != Some(1) {
        return Err(format!("{file}: unsupported schema").into());
    }
    Ok(t)
}
fn game(t: &Table, repo: &str) -> R<usize> {
    let name = t
        .get("repository")
        .and_then(|x| x.as_str())
        .ok_or("missing repository")?;
    if !name.eq_ignore_ascii_case(repo) {
        return Err("test manifest belongs to another repository".into());
    }
    let mut names = BTreeSet::new();
    for b in t
        .get("build")
        .and_then(|x| x.as_array())
        .ok_or("missing builds")?
    {
        let n = b
            .get("name")
            .and_then(|x| x.as_str())
            .ok_or("missing build name")?;
        if n.trim().is_empty() || !names.insert(n) {
            return Err("empty or duplicate build name".into());
        }
    }
    if names.is_empty() {
        return Err("empty build list".into());
    }
    for key in ["install", "speed", "trace"] {
        if let Some(value) = t.get(key) {
            for row in value.as_array().ok_or("expected array of tables")? {
                if let Some(b) = row.get("build") {
                    if !names.contains(b.as_str().ok_or("invalid build reference")?) {
                        return Err(format!("{key} references unknown build").into());
                    }
                } else if key == "install" {
                    return Err("missing install build".into());
                }
            }
        }
    }
    Ok(names.len())
}
fn lock(root: &Path) -> R<String> {
    for file in [
        "components.lock.json",
        "sdk.lock.json",
        "release-components.json",
    ] {
        let path = root.join(file);
        if !path.is_file() {
            continue;
        }
        let doc: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        let sdk = if file == "sdk.lock.json" {
            &doc
        } else {
            &doc["components"]["sdk"]
        };
        if !matches!(
            sdk["repository"].as_str(),
            Some("EBonura/PSoXide" | "https://github.com/EBonura/PSoXide.git")
        ) {
            return Err("unexpected SDK repository".into());
        }
        if let Some(tree) = sdk.get("guest_tree") {
            hash(tree.as_str().ok_or("invalid guest tree")?, 64)?;
        }
        if let Some(all) = doc["components"].as_object() {
            for component in all.values() {
                hash(
                    component["revision"]
                        .as_str()
                        .ok_or("missing component revision")?,
                    40,
                )?;
            }
        }
        return Ok(hash(sdk["revision"].as_str().ok_or("missing SDK revision")?, 40)?.into());
    }
    if root.join("psyq/build.sh").is_file() {
        let s = fs::read_to_string(root.join("psyq/build.sh"))?;
        return Ok(hash(
            s.split_once("PSOXIDE_REV:-")
                .ok_or("missing SDK pin")?
                .1
                .split('}')
                .next()
                .unwrap_or(""),
            40,
        )?
        .into());
    }
    let output = Command::new("git")
        .current_dir(root)
        .args(["ls-files", "--stage", "--", "third_party/PSoXide"])
        .output()?;
    let info = std::str::from_utf8(&output.stdout)?;
    if !output.status.success() || !info.starts_with("160000 ") {
        return Err("missing SDK lock or gitlink".into());
    }
    Ok(hash(info.split_whitespace().nth(1).ok_or("missing gitlink")?, 40)?.into())
}
fn main() -> R<()> {
    let mut args = env::args().skip(1);
    let dir = args.next().ok_or("expected checkout path")?;
    let root = Path::new(&dir);
    let repo = args.next().ok_or("expected owner/repo")?;
    let mode = args.next().ok_or("expected test or component")?;
    let pin = lock(root)?;
    println!("SDK revision {pin}");
    if !matches!(mode.as_str(), "test" | "component" | "package") {
        return Err("unknown check mode".into());
    }
    if mode != "component" || root.join("psoxide-test.toml").exists() {
        let t = manifest(root, "psoxide-test.toml")?;
        let n = game(&t, &repo)?;
        let base = manifest(root, "psoxide-test.baseline.toml")?;
        let commit = base
            .get("blessed_commit")
            .and_then(|v| v.as_str())
            .ok_or("missing baseline commit")?;
        if commit.ends_with("+dirty") {
            println!(
                "::warning::Baseline measured with uncommitted changes. Reproduce before release."
            );
        }
        hash(commit.strip_suffix("+dirty").unwrap_or(commit), 40)?;
        if base.get("sdk_pin").and_then(|v| v.as_str()) != Some(pin.as_str()) {
            println!("The baseline uses another SDK revision. Compare against it locally before release.");
        }
        println!("Validated {n} build definitions and the recorded baseline. Hardware and speed measurements remain separate.");
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn revisions() {
        assert!(hash(&"a".repeat(40), 40).is_ok());
        for s in ["main", "0000", "g123"] {
            assert!(hash(s, 4).is_err());
        }
    }
    #[test]
    fn references() {
        let s = "repository='x/y'\n[[build]]\nname='retail'\n[[install]]\nbuild='retail'\n";
        let check = |v: &str| game(&v.parse().unwrap(), "x/y");
        assert_eq!(check(s).unwrap(), 1);
        assert!(check(&s.replace("build='retail'", "build='old'")).is_err());
        assert!(check(&format!("{s}[[build]]\nname='retail'")).is_err());
        assert!(check(&s.replace("x/y", "other/game")).is_err());
    }
}
