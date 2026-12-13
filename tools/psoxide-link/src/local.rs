//! Reuse a local SDK only when both trees match the last completed copy.
//! Comparing the two alone misses a simultaneous edit in both trees, which
//! can leave Cargo outputs newer than a backdated input.
use std::path::Path;
use std::{fs, io};

use super::{sha256, skip, MARKER};

// Keep the receipt out of game provenance and source tree hashes.
const RECEIPT: &str = "target/.psoxide-local-v1";

#[derive(Clone, Copy)]
enum Tree {
    Source,
    Copy,
}

fn digest(root: &Path, tree: Tree) -> io::Result<[u8; 32]> {
    fn walk(root: &Path, dir: &Path, tree: Tree, records: &mut Vec<u8>) -> io::Result<()> {
        let mut entries = fs::read_dir(root.join(dir))?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable_by_key(|entry| entry.file_name());
        for entry in entries {
            let child = dir.join(entry.file_name());
            let ty = entry.file_type()?;
            match tree {
                // Follow copy_tree's selection, including its omission of symlinks.
                Tree::Source if skip(&child) || !(ty.is_file() || ty.is_dir()) => continue,
                Tree::Copy if child == Path::new(MARKER) && ty.is_file() => continue,
                Tree::Copy if ty.is_dir() && entry.file_name() == "target" => continue,
                Tree::Copy if !ty.is_file() && !ty.is_dir() => {
                    return Err(io::Error::other("unexpected entry in hydrated SDK"));
                }
                _ => {}
            }
            let name = child.as_os_str().as_encoded_bytes();
            records.extend_from_slice(&(name.len() as u64).to_le_bytes());
            records.extend_from_slice(name);
            records.push(ty.is_dir() as u8);
            if ty.is_dir() {
                walk(root, &child, tree, records)?;
            } else {
                let permissions = entry.metadata()?.permissions();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    records.extend_from_slice(&permissions.mode().to_le_bytes());
                }
                #[cfg(not(unix))]
                records.push(permissions.readonly() as u8);
                records.extend_from_slice(&sha256::sha256(&fs::read(entry.path())?));
            }
        }
        Ok(())
    }
    let mut records = Vec::new();
    walk(root, Path::new(""), tree, &mut records)?;
    Ok(sha256::sha256(&records))
}

pub(super) fn matches(source: &Path, destination: &Path) -> bool {
    let Ok(saved) = fs::read(destination.join(RECEIPT)) else {
        return false;
    };
    saved.len() == 32
        && digest(source, Tree::Source).is_ok_and(|hash| hash == saved.as_slice())
        && digest(destination, Tree::Copy).is_ok_and(|hash| hash == saved.as_slice())
}

pub(super) fn record(destination: &Path) -> io::Result<()> {
    let hash = digest(destination, Tree::Copy)?;
    fs::create_dir_all(destination.join("target"))?;
    fs::write(destination.join(RECEIPT), hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hydrate, SENTINEL};

    #[test]
    fn working_tree_reuse_requires_a_complete_byte_match() {
        let root = std::env::temp_dir().join(format!(
            "psoxide-link-local-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src = root.join("source");
        let dst = root.join("hydrated");
        fs::create_dir_all(src.join("sdk")).unwrap();
        fs::write(src.join(SENTINEL), "link").unwrap();
        fs::write(src.join("sdk/a"), "one").unwrap();
        let refresh = || hydrate(&src, &dst, None, true).unwrap();
        refresh();
        let output = dst.join("target/artifact");
        let nested = dst.join("sdk/target");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("binary"), "built").unwrap();
        fs::write(&output, "built").unwrap();
        refresh();
        assert!(nested.join("binary").is_file() && output.is_file());

        let reset = || {
            fs::write(&output, "built").unwrap();
            refresh();
            assert!(!output.exists());
            assert!(matches(&src, &dst));
        };
        fs::write(src.join("sdk/a"), "two").unwrap();
        reset();
        fs::write(dst.join("sdk/a"), "bad").unwrap();
        reset();
        // Even matching simultaneous edits must invalidate the old build.
        for dir in [&src, &dst] {
            fs::write(dir.join("sdk/a"), "new").unwrap();
        }
        reset();
        fs::remove_file(src.join("sdk/a")).unwrap();
        reset();
        fs::create_dir(src.join("sdk/empty")).unwrap();
        reset();
        fs::write(dst.join("extra"), "stale").unwrap();
        reset();
        fs::remove_file(dst.join(MARKER)).unwrap();
        reset();
        fs::write(dst.join(RECEIPT), "partial").unwrap();
        reset();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            fs::set_permissions(src.join(SENTINEL), fs::Permissions::from_mode(0o755)).unwrap();
            reset();
            fs::remove_file(dst.join(SENTINEL)).unwrap();
            symlink(src.join(SENTINEL), dst.join(SENTINEL)).unwrap();
            reset();
        }
        fs::remove_dir_all(root).unwrap();
    }
}
