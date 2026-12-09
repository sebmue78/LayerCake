//! Unpacking the macOS engine: two `.tar.gz` archives, a relocatable Python and ComfyUI's source
//! release, into one engine folder.
//!
//! Both archives are checked against their pinned sha256 before they get here, but they are still
//! read as hostile, like the Windows build's 7z ([`crate::unpack`]): every entry's path is looked
//! at before it is written, nothing lands outside the target folder, a link may only point at
//! something inside it, and together the entries may not be larger or more numerous than an
//! engine has any reason to be.
//!
//! Everything is written to a staging folder beside the target, which takes the target's name
//! only when both archives are out: an unpack that is interrupted leaves no half an engine behind.

use std::cell::Cell;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use crate::unpack::{Limits, Unpacked, staging_of};
use crate::{Error, Result};

/// One archive, and the folder inside the engine it goes to.
pub struct Part<'a> {
    pub archive: &'a Path,
    /// Relative to the engine folder: `python`, `ComfyUI`.
    pub into: &'a str,
}

fn refuse(name: &str, why: &str) -> Error {
    Error::Archive(format!("The engine archive was not unpacked: its entry `{}` {why}.", crate::fetch::clip(name, 120)))
}

fn io(path: &Path, what: &str, e: &std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => {
            Error::Disk(format!("The drive is full: could not {what} `{}`. Free some space, or choose another engine folder, then continue.", path.display()))
        }
        _ => Error::Disk(format!("Could not {what} `{}`: {e}.", path.display())),
    }
}

/// Where a tar entry named `name` goes, relative to its part's folder, with the archive's single
/// top folder (`python/`, `ComfyUI-0.46.0/`) left out. `None`: the top folder itself.
pub fn entry_path(name: &str) -> Result<Option<PathBuf>> {
    if name.is_empty() || name.len() > 1024 {
        return Err(refuse(name, "has no usable name"));
    }
    if name.chars().any(char::is_control) {
        return Err(refuse(name, "has control characters in its name"));
    }
    if name.starts_with('/') {
        return Err(refuse(name, "has an absolute path"));
    }
    let trimmed = name.trim_start_matches("./").trim_end_matches('/');
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(refuse(name, "climbs out of the folder")),
            _ => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(refuse(name, "has no usable name"));
    }
    // The top folder every entry of these archives is in.
    Ok((parts.len() > 1).then(|| parts.iter().skip(1).collect()))
}

/// Does a link at `at` (relative to the part's folder) pointing at `target` stay inside it?
pub fn link_stays_inside(at: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth: Vec<&std::ffi::OsStr> = at.parent().map(|p| p.components().filter_map(|c| if let Component::Normal(n) = c { Some(n) } else { None }).collect()).unwrap_or_default();
    for c in target.components() {
        match c {
            Component::Normal(n) => depth.push(n),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// Counts the compressed bytes read, for progress: a `.tar.gz` doesn't say what it unpacks to
/// without reading it whole.
struct Counting<R> {
    inner: R,
    read: Rc<Cell<u64>>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.set(self.read.get().saturating_add(n as u64));
        Ok(n)
    }
}

/// What unpacking has used so far of the [`Limits`].
#[derive(Default)]
struct Budget {
    files: usize,
    bytes: u64,
    /// Compressed bytes of the parts before this one, for progress.
    read_before: u64,
}

/// Unpack one part into `staging/<part.into>`.
fn unpack_part(
    part: &Part<'_>,
    staging: &Path,
    limits: &Limits,
    budget: &mut Budget,
    total: u64,
    cancelled: &dyn Fn() -> bool,
    progress: &dyn Fn(u64, u64),
) -> Result<()> {
    let damaged = |e: &std::io::Error| {
        Error::Archive(format!(
            "The engine archive `{}` could not be read ({e}). It will be downloaded again.",
            part.archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        ))
    };
    let root = staging.join(part.into);
    std::fs::create_dir_all(&root).map_err(|e| io(&root, "create", &e))?;
    let file = File::open(part.archive).map_err(|e| io(part.archive, "open", &e))?;
    let read = Rc::new(Cell::new(0u64));
    let counting = Counting { inner: BufReader::with_capacity(1 << 20, file), read: read.clone() };
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(counting));
    let entries = archive.entries().map_err(|e| damaged(&e))?;
    // Links are made last: a file is never written through one, and a link's target exists by then.
    let mut links: Vec<(PathBuf, PathBuf, String)> = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    for entry in entries {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        let mut entry = entry.map_err(|e| damaged(&e))?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let kind = entry.header().entry_type();
        // PAX and GNU headers that only describe the next entry are read by the tar crate.
        if matches!(kind, tar::EntryType::XGlobalHeader | tar::EntryType::XHeader | tar::EntryType::GNULongName | tar::EntryType::GNULongLink) {
            continue;
        }
        let Some(relative) = entry_path(&name)? else { continue };
        budget.files += 1;
        if budget.files > limits.max_files {
            return Err(Error::Archive("The engine archive was not unpacked: it holds more files than an engine has.".into()));
        }
        let target = root.join(&relative);
        match kind {
            tar::EntryType::Directory => std::fs::create_dir_all(&target).map_err(|e| io(&target, "create", &e))?,
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let size = entry.header().size().map_err(|e| damaged(&e))?;
                budget.bytes = budget.bytes.checked_add(size).filter(|b| *b <= limits.max_bytes).ok_or_else(|| {
                    Error::Archive(format!("The engine archive was not unpacked: it would take more than {} on disk.", crate::human_bytes(limits.max_bytes)))
                })?;
                if let Some(dir) = target.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| io(dir, "create", &e))?;
                }
                // A second entry of the same name replaces the first; never writes through a link.
                if std::fs::symlink_metadata(&target).is_ok_and(|m| !m.is_file()) {
                    return Err(refuse(&name, "is written over something that is not a file"));
                }
                let mut out = File::create(&target).map_err(|e| io(&target, "write", &e))?;
                let mut left = size;
                loop {
                    let n = entry.read(&mut buf).map_err(|e| damaged(&e))?;
                    let Some(chunk) = buf.get(..n).filter(|c| !c.is_empty()) else { break };
                    left = left.checked_sub(n as u64).ok_or_else(|| refuse(&name, "is larger than it says"))?;
                    std::io::Write::write_all(&mut out, chunk).map_err(|e| io(&target, "write", &e))?;
                }
                drop(out);
                set_mode(&target, entry.header().mode().unwrap_or(0o644))?;
                progress(budget.read_before.saturating_add(read.get()).min(total), total);
            }
            tar::EntryType::Symlink | tar::EntryType::Link => {
                let link = entry.link_name().map_err(|e| damaged(&e))?.ok_or_else(|| refuse(&name, "is a link to nothing"))?.into_owned();
                let hard = kind == tar::EntryType::Link;
                links.push((relative, link, if hard { "hard".into() } else { name.clone() }));
            }
            _ => return Err(refuse(&name, "is not a file, a folder or a link")),
        }
    }
    for (relative, link, how) in links {
        let target = root.join(&relative);
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(|e| io(dir, "create", &e))?;
        }
        if how == "hard" {
            // A hard link names another entry of the same archive, from its top: a copy will do.
            let from = entry_path(&link.to_string_lossy())?.ok_or_else(|| refuse(&link.to_string_lossy(), "is a link to the top folder"))?;
            let source = root.join(&from);
            if !std::fs::symlink_metadata(&source).is_ok_and(|m| m.is_file()) {
                return Err(refuse(&link.to_string_lossy(), "is a link to a file the archive does not have"));
            }
            std::fs::copy(&source, &target).map_err(|e| io(&target, "write", &e))?;
            continue;
        }
        if !link_stays_inside(&relative, &link) {
            return Err(refuse(&how, "is a link that points outside the engine"));
        }
        make_symlink(&link, &target)?;
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // Owner can always read and write; the archive decides who may run it. No set-id bits.
    let mode = (mode & 0o755) | 0o600;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|e| io(path, "set the permissions of", &e))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn make_symlink(link: &Path, at: &Path) -> Result<()> {
    if std::fs::symlink_metadata(at).is_ok() {
        std::fs::remove_file(at).map_err(|e| io(at, "replace", &e))?;
    }
    std::os::unix::fs::symlink(link, at).map_err(|e| io(at, "link", &e))
}

#[cfg(not(unix))]
fn make_symlink(_: &Path, at: &Path) -> Result<()> {
    Err(refuse(&at.to_string_lossy(), "is a link, which this system's engine does not use"))
}

/// Unpack `parts` into `dest`, which must not exist yet (an empty folder is fine). `finish` is
/// handed the staging folder before it takes `dest`'s name. `progress` is told the compressed
/// bytes read so far and their total.
pub fn unpack(
    parts: &[Part<'_>],
    dest: &Path,
    limits: &Limits,
    cancelled: &dyn Fn() -> bool,
    progress: &dyn Fn(u64, u64),
    finish: &dyn Fn(&Path) -> Result<()>,
) -> Result<Unpacked> {
    let sizes: Vec<u64> = parts.iter().map(|p| std::fs::metadata(p.archive).map_or(0, |m| m.len())).collect();
    let total = sizes.iter().fold(0u64, |a, b| a.saturating_add(*b));
    if let Ok(mut inside) = std::fs::read_dir(dest) {
        if inside.next().is_some() {
            return Err(Error::Disk(format!(
                "The folder `{}` already exists and is not empty, and this setup did not put it there. Remove it, or choose another engine folder.",
                dest.display()
            )));
        }
        std::fs::remove_dir(dest).map_err(|e| io(dest, "replace", &e))?;
    }
    let staging = staging_of(dest);
    if staging.exists() {
        // An earlier unpack that was interrupted: its name says it is ours to clear.
        std::fs::remove_dir_all(&staging).map_err(|e| io(&staging, "clear", &e))?;
    }
    std::fs::create_dir_all(&staging).map_err(|e| io(&staging, "create", &e))?;
    let mut budget = Budget::default();
    let mut result = Ok(());
    for (part, size) in parts.iter().zip(&sizes) {
        if let Err(e) = unpack_part(part, &staging, limits, &mut budget, total, cancelled, progress) {
            result = Err(e);
            break;
        }
        budget.read_before = budget.read_before.saturating_add(*size);
        progress(budget.read_before.min(total), total);
    }
    let result = result.and_then(|()| finish(&staging)).and_then(|()| std::fs::rename(&staging, dest).map_err(|e| io(dest, "finish", &e)));
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    Ok(Unpacked { files: budget.files, bytes: budget.bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_paths_leave_out_the_top_folder_and_refuse_climbing() {
        assert_eq!(entry_path("python/bin/python3").unwrap(), Some(PathBuf::from("bin/python3")));
        assert_eq!(entry_path("./ComfyUI-0.46.0/main.py").unwrap(), Some(PathBuf::from("main.py")));
        assert_eq!(entry_path("python/").unwrap(), None);
        for bad in ["/etc/passwd", "python/../../x", "", "python/\u{7}bell"] {
            assert!(entry_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn links_must_stay_inside() {
        assert!(link_stays_inside(Path::new("bin/python3"), Path::new("python3.12")));
        assert!(link_stays_inside(Path::new("lib/a/b"), Path::new("../../bin/x")));
        assert!(!link_stays_inside(Path::new("bin/python3"), Path::new("../../outside")));
        assert!(!link_stays_inside(Path::new("bin/python3"), Path::new("/usr/bin/python3")));
    }

    /// A .tar.gz with `entries` (name, kind, link or contents).
    fn archive(dir: &Path, name: &str, entries: &[(&str, tar::EntryType, &str)]) -> PathBuf {
        let path = dir.join(name);
        let gz = flate2::write::GzEncoder::new(File::create(&path).unwrap(), flate2::Compression::fast());
        let mut b = tar::Builder::new(gz);
        for (entry, kind, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(*kind);
            h.set_mode(0o755);
            match kind {
                tar::EntryType::Symlink | tar::EntryType::Link => {
                    h.set_size(0);
                    b.append_link(&mut h, entry, data).unwrap();
                }
                _ => {
                    h.set_size(data.len() as u64);
                    b.append_data(&mut h, entry, data.as_bytes()).unwrap();
                }
            }
        }
        b.into_inner().unwrap().finish().unwrap();
        path
    }

    #[test]
    fn unpacks_both_parts_into_one_engine() {
        let dir = tempfile::tempdir().unwrap();
        let py = archive(
            dir.path(),
            "py.tar.gz",
            &[("python/bin/python3.12", tar::EntryType::Regular, "#!"), ("python/bin/python3", tar::EntryType::Symlink, "python3.12")],
        );
        let src = archive(dir.path(), "src.tar.gz", &[("ComfyUI-0.46.0/main.py", tar::EntryType::Regular, "print()")]);
        let dest = dir.path().join("engine");
        let parts = [Part { archive: &py, into: "python" }, Part { archive: &src, into: "ComfyUI" }];
        let done = unpack(&parts, &dest, &Limits::default(), &|| false, &|_, _| {}, &|s| std::fs::write(s.join("marker"), "x").map_err(|e| io(s, "w", &e))).unwrap();
        assert!(done.files >= 3);
        assert!(dest.join("ComfyUI/main.py").is_file() && dest.join("marker").is_file());
        #[cfg(unix)]
        assert!(dest.join("python/bin/python3").is_file(), "the link resolves inside");
        assert!(!staging_of(&dest).exists());
    }

    #[test]
    fn a_link_out_of_the_engine_refuses_the_archive_whole() {
        let dir = tempfile::tempdir().unwrap();
        let py = archive(dir.path(), "py.tar.gz", &[("python/bin/x", tar::EntryType::Symlink, "../../../../etc/passwd")]);
        let dest = dir.path().join("engine");
        let err = unpack(&[Part { archive: &py, into: "python" }], &dest, &Limits::default(), &|| false, &|_, _| {}, &|_| Ok(())).unwrap_err();
        assert!(matches!(err, Error::Archive(_)));
        assert!(!dest.exists() && !staging_of(&dest).exists());
    }
}
