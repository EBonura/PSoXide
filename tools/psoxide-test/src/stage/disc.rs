//! Disc inputs shared by journey, stack and performance receipts.
use super::Ctx;
use crate::util::{self, Key};
use std::path::Path;

/// Match the gate's first existing build path. Never fall back to an installed disc.
pub(super) fn selected(ctx: &Ctx<'_>, names: &[String]) -> Result<std::path::PathBuf, String> {
    let path = names
        .iter()
        .map(|name| ctx.repo.join(name))
        .find(|p| p.exists())
        .ok_or_else(|| format!("no built disc among {names:?}"))?;
    if !path.is_file()
        || !ctx
            .game
            .builds
            .iter()
            .any(|b| path.parent() == Some(b.out_dir(&ctx.repo).as_path()))
    {
        return Err(format!(
            "{} is outside the declared build outputs or is not a file",
            path.display()
        ));
    }
    Ok(path)
}

/// Reuse hashes already paid for when the build stage recorded its outputs.
pub(super) fn digest(ctx: &Ctx<'_>, path: &Path) -> Result<String, String> {
    disc_digest(path, |file| built_digest(ctx, file))
}

/// Fingerprint every FILE in the sheet, even when its name differs from the CUE.
/// An absent fallback disc or SBI must also invalidate the key when it appears.
fn disc_digest(path: &Path, built: impl Fn(&Path) -> Option<String>) -> Result<String, String> {
    let mut key = Key::new("disc-inputs-v2");
    let mut add = |label: &str, file: &Path| -> Result<(), String> {
        if !file
            .try_exists()
            .map_err(|e| format!("{}: {e}", file.display()))?
        {
            key.part(label, "missing");
        } else if let Some(digest) = built(file) {
            key.part(label, &digest);
        } else {
            key.part(label, &util::sha256_file(file)?);
        }
        Ok(())
    };
    add("image", path)?;
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cue"))
        && path.is_file()
    {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut seen = std::collections::BTreeSet::new();
        for line in text.lines().map(str::trim) {
            if !line
                .get(..4)
                .is_some_and(|s| s.eq_ignore_ascii_case("FILE"))
            {
                continue;
            }
            let rest = line[4..].trim_start();
            let name = if let Some(rest) = rest.strip_prefix('"') {
                rest.split_once('"').map(|(name, _)| name)
            } else {
                rest.split_whitespace().next()
            }
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{}: malformed FILE line", path.display()))?;
            let track = path.with_file_name(name);
            if seen.insert(track.clone()) {
                add("track", &track)?;
            }
        }
        if seen.is_empty() {
            return Err(format!("{}: no FILE lines", path.display()));
        }
        add("sbi", &path.with_extension("sbi"))?;
    }
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ccd"))
        && path.is_file()
    {
        let image = path.with_extension("img");
        if image
            .try_exists()
            .map_err(|e| format!("{}: {e}", image.display()))?
        {
            add("img", &image)?;
        } else {
            add("ecm", &path.with_extension("img.ecm"))?;
        }
    }
    Ok(key.finish())
}

/// The digest the build stage recorded for `file`, when a build of this run wrote it.
fn built_digest(ctx: &Ctx<'_>, file: &Path) -> Option<String> {
    let dir = file.parent()?;
    let name = file.file_name()?.to_string_lossy().into_owned();
    ctx.game
        .builds
        .iter()
        .find(|b| b.out_dir(&ctx.repo) == dir)
        .and_then(|b| ctx.artifacts.get(&b.name))
        .and_then(|files| files.get(&name))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disc_tracks_and_optional_subchannel_data_are_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cue = root.join("Game.CUE");
        let data = root.join("data one.bin");
        let audio = root.join("music.bin");
        let sbi = root.join("Game.sbi");
        let digest = || disc_digest(&cue, |_| None).unwrap();
        let missing = digest();
        std::fs::write(&cue,"FILE \"data one.bin\" BINARY\n TRACK 01 MODE2/2352\n INDEX 01 00:00:00\n file\tmusic.bin BINARY\n TRACK 02 AUDIO\n INDEX 01 00:00:00\n").unwrap();
        std::fs::write(&data, "one").unwrap();
        std::fs::write(&audio, "two").unwrap();
        let first = digest();
        assert_ne!(missing, first);
        std::fs::write(&audio, "new").unwrap();
        let second = digest();
        assert_ne!(first, second);
        std::fs::write(&data, "new").unwrap();
        let third = digest();
        assert_ne!(second, third);
        std::fs::write(&sbi, "a").unwrap();
        let patched = digest();
        assert_ne!(third, patched);
        std::fs::write(&sbi, "b").unwrap();
        assert_ne!(patched, digest());
        std::fs::remove_file(sbi).unwrap();
        assert_eq!(third, digest());
        assert_eq!(
            third,
            disc_digest(&cue, |p| Some(util::sha256_file(p).unwrap())).unwrap()
        );
    }

    #[test]
    fn clone_cd_prefers_raw_image_to_ecm() {
        let dir = tempfile::tempdir().unwrap();
        let ccd = dir.path().join("game.ccd");
        let digest = || disc_digest(&ccd, |_| None).unwrap();
        std::fs::write(&ccd, "sheet").unwrap();
        let missing = digest();
        std::fs::write(ccd.with_extension("img.ecm"), "compressed").unwrap();
        let compressed = digest();
        assert_ne!(missing, compressed);
        std::fs::write(ccd.with_extension("img"), "raw").unwrap();
        let raw = digest();
        assert_ne!(raw, compressed);
        std::fs::write(ccd.with_extension("img.ecm"), "changed").unwrap();
        assert_eq!(raw, digest());
    }

    #[test]
    fn raw_images_and_malformed_sheets() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("game.iso");
        let cue = iso.with_extension("cue");
        std::fs::write(&iso, "one").unwrap();
        let old = disc_digest(&iso, |_| None).unwrap();
        std::fs::write(&iso, "two").unwrap();
        assert_ne!(old, disc_digest(&iso, |_| None).unwrap());
        for text in ["REM empty", "FILE \"broken.bin BINARY"] {
            std::fs::write(&cue, text).unwrap();
            assert!(disc_digest(&cue, |_| None).is_err());
        }
    }
}
