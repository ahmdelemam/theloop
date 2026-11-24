use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use thiserror::Error;

pub const SKIP_NAMES: &[&str] = &[".git", "target", "node_modules", "dist", ".DS_Store"];
pub const MAX_SNAPSHOT_BYTES: u64 = 100 * 1024 * 1024;
const MAX_ENTRIES: u64 = 50_000;

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("snapshot is over 100MB")]
    TooLarge,
    #[error("snapshot path is not allowed: {0}")]
    UnsafePath(String),
    #[error("file name is not utf-8")]
    Utf8,
    #[error("that file is not in the snapshot")]
    NotInSnapshot,
}

pub fn is_skipped(name: &std::ffi::OsStr) -> bool {
    SKIP_NAMES
        .iter()
        .any(|skip| std::ffi::OsStr::new(skip) == name)
}

pub fn build_snapshot(root: &Path) -> Result<Vec<u8>, SnapshotError> {
    build_snapshot_with_limit(root, MAX_SNAPSHOT_BYTES)
}

pub fn build_snapshot_with_limit(root: &Path, limit: u64) -> Result<Vec<u8>, SnapshotError> {
    let root = root.canonicalize()?;
    if !root.is_dir() {
        return Err(SnapshotError::Io(io::Error::new(
            io::ErrorKind::Other,
            "not a directory",
        )));
    }
    let mut files = Vec::new();
    collect_files(&root, &mut files)?;
    files.sort();

    let mut total = 0u64;
    let mut builder = tar::Builder::new(Vec::new());
    for path in files {
        let meta = fs::metadata(&path)?;
        let len = meta.len();
        if total.saturating_add(len) > limit {
            return Err(SnapshotError::TooLarge);
        }
        let rel = rel_unix(&root, &path)?;
        let mut file = File::open(&path)?;
        let mut header = tar::Header::new_gnu();
        header.set_mode(mode_of(&meta));
        header.set_mtime(mtime_of(&meta));
        header.set_size(len);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder.append_data(&mut header, &rel, &mut file)?;
        total = total.saturating_add(len);
    }
    let data = builder.into_inner()?;
    if data.len() as u64 > limit {
        return Err(SnapshotError::TooLarge);
    }
    Ok(data)
}

/// Extract a snapshot tar into an empty directory. Rejects absolute paths,
/// `..`, links, and skipped names. Does not delete anything outside `dest`.
pub fn extract_snapshot(bytes: &[u8], dest: &Path) -> Result<(), SnapshotError> {
    fs::create_dir_all(dest)?;
    if let Err(err) = extract_into(bytes, dest) {
        let _ = fs::remove_dir_all(dest);
        return Err(err);
    }
    Ok(())
}

fn extract_into(bytes: &[u8], dest: &Path) -> Result<(), SnapshotError> {
    let dest = dest.canonicalize()?;
    let mut archive = tar::Archive::new(io::Cursor::new(bytes));
    let mut written = 0u64;
    let mut count = 0u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        count += 1;
        if count > MAX_ENTRIES {
            return Err(SnapshotError::TooLarge);
        }
        match entry.header().entry_type() {
            tar::EntryType::Regular | tar::EntryType::Continuous => {}
            _ => continue,
        }
        let raw = entry.path()?.into_owned();
        let rel =
            safe_rel(&raw).ok_or_else(|| SnapshotError::UnsafePath(raw.display().to_string()))?;
        if rel.components().any(|c| match c {
            Component::Normal(name) => is_skipped(name),
            _ => false,
        }) {
            continue;
        }
        let size = entry.header().size()?;
        if size > MAX_SNAPSHOT_BYTES || written.saturating_add(size) > MAX_SNAPSHOT_BYTES {
            return Err(SnapshotError::TooLarge);
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        if written.saturating_add(data.len() as u64) > MAX_SNAPSHOT_BYTES {
            return Err(SnapshotError::TooLarge);
        }
        written = written.saturating_add(data.len() as u64);
        let target = dest.join(&rel);
        let parent = target
            .parent()
            .ok_or_else(|| SnapshotError::UnsafePath(raw.display().to_string()))?;
        fs::create_dir_all(parent)?;
        let parent_canon = parent.canonicalize()?;
        if !parent_canon.starts_with(&dest) {
            return Err(SnapshotError::UnsafePath(raw.display().to_string()));
        }
        fs::write(&target, &data)?;
    }
    Ok(())
}

pub fn safe_rel(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), SnapshotError> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if is_skipped(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            collect_files(&path, out)?;
        } else if kind.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

pub fn rel_unix(root: &Path, path: &Path) -> Result<String, SnapshotError> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| SnapshotError::UnsafePath(path.display().to_string()))?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                parts.push(part.to_str().ok_or(SnapshotError::Utf8)?);
            }
            _ => return Err(SnapshotError::UnsafePath(rel.display().to_string())),
        }
    }
    Ok(parts.join("/"))
}

fn mode_of(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o644
    }
}

fn mtime_of(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_paths(bytes: &[u8]) -> Vec<String> {
        let mut archive = tar::Archive::new(io::Cursor::new(bytes));
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn skips_named_directories_and_keeps_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/config"), b"secret").unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::write(root.join("target/debug/app"), b"bin").unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), b"nope").unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join("dist/bundle.js"), b"nope").unwrap();
        fs::write(root.join(".DS_Store"), b"junk").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), b"fn main() {}\n").unwrap();

        let bytes = build_snapshot(root).unwrap();
        let paths = tar_paths(&bytes);
        assert_eq!(paths, vec!["src/main.rs".to_string()]);
        assert!(!bytes.windows(6).any(|w| w == b"secret"));
    }

    #[test]
    fn refuses_a_snapshot_over_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big.txt"), vec![b'a'; 50]).unwrap();
        let err = build_snapshot_with_limit(dir.path(), 20).unwrap_err();
        assert!(matches!(err, SnapshotError::TooLarge));
    }

    #[test]
    fn extract_rejects_parent_and_absolute_paths() {
        let dest = tempfile::tempdir().unwrap();
        let outside = dest.path().join("escaped.txt");
        let bytes = raw_tar("../escaped.txt", b"nope");
        let err = extract_snapshot(&bytes, &dest.path().join("out")).unwrap_err();
        assert!(matches!(err, SnapshotError::UnsafePath(_)));
        assert!(!outside.exists());

        let bytes = raw_tar("/tmp/escaped.txt", b"nope");
        let err = extract_snapshot(&bytes, &dest.path().join("out2")).unwrap_err();
        assert!(matches!(err, SnapshotError::UnsafePath(_)));
    }

    fn raw_tar(name: &str, content: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        assert!(name_bytes.len() < 100);
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        write_octal(&mut header, 100, 0o644, 8);
        write_octal(&mut header, 108, 0, 8);
        write_octal(&mut header, 116, 0, 8);
        write_octal(&mut header, 124, content.len() as u64, 12);
        write_octal(&mut header, 136, 0, 12);
        header[156] = b'0';
        header[257..262].copy_from_slice(b"ustar");
        for byte in header[148..156].iter_mut() {
            *byte = b' ';
        }
        let sum: u32 = header.iter().map(|byte| *byte as u32).sum();
        write_octal(&mut header, 148, sum as u64, 8);
        let mut out = header.to_vec();
        out.extend_from_slice(content);
        let pad = (512 - (content.len() % 512)) % 512;
        out.extend(std::iter::repeat(0).take(pad));
        out.extend(std::iter::repeat(0).take(1024));
        out
    }

    fn write_octal(header: &mut [u8], offset: usize, value: u64, width: usize) {
        let text = format!("{:0width$o}", value, width = width - 1);
        header[offset..offset + width - 1].copy_from_slice(text.as_bytes());
        header[offset + width - 1] = 0;
    }
}
