//! Optional DSD (`.dsf` / `.dff`) to 88.2 kHz / 24-bit stereo FLAC folder
//! converter, matching BluOS Controller's built-in DSD conversion watcher.
//!
//! Uses the system `ffmpeg` binary if available on `PATH` and writes through a
//! temporary `.flac.part` file before atomically renaming into place so a
//! BluOS player indexing the share never reads a half-written FLAC.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Return the sibling `.flac` path for a `.dsf` or `.dff` file, or `None` if
/// `path` is not a DSD file or is hidden (leading dot).
pub(crate) fn flac_target(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    if name.starts_with('.') {
        return None;
    }
    let ext = path.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("dsf") && !ext.eq_ignore_ascii_case("dff") {
        return None;
    }
    Some(path.with_extension("flac"))
}

/// Recursively collect `.dsf` / `.dff` files under `root` that do not yet have
/// a converted sibling `.flac` file. Ignores hidden files and directories and
/// skips symlinks to avoid cycles.
pub(crate) fn pending_dsd_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 16 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && !name.starts_with('.')
                {
                    walk(&path, depth + 1, out);
                }
            } else if meta.is_file()
                && let Some(target) = flac_target(&path)
                && !target.exists()
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, 0, &mut out);
    }
    out.sort();
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConvertOutcome {
    Converted {
        converted: usize,
        failed: Vec<(PathBuf, Option<SystemTime>, String)>,
    },
    NoFfmpeg,
}

/// Convert all pending DSD files under `root` to 88.2 kHz / 24-bit stereo FLAC
/// using `ffmpeg`, skipping files already recorded in `skip` at the same
/// modification time so a broken file is not retried endlessly. Continuing past
/// an individual failure ensures healthy files in the same folder still convert.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn convert_pending(
    root: &Path,
    skip: &HashSet<(PathBuf, Option<SystemTime>)>,
) -> ConvertOutcome {
    let pending = pending_dsd_files(root);
    if pending.is_empty() {
        return ConvertOutcome::Converted {
            converted: 0,
            failed: Vec::new(),
        };
    }
    let mut converted = 0usize;
    let mut failed = Vec::new();
    for src in pending {
        let mtime = std::fs::metadata(&src).and_then(|m| m.modified()).ok();
        if skip.contains(&(src.clone(), mtime)) {
            continue;
        }
        let Some(dest) = flac_target(&src) else {
            continue;
        };
        let mut tmp_name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dsd.flac")
            .to_owned();
        tmp_name.push_str(".part");
        let tmp = dest.with_file_name(tmp_name);

        let status = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-i"])
            .arg(&src)
            .args([
                "-ar",
                "88200",
                "-sample_fmt",
                "s32",
                "-bits_per_raw_sample",
                "24",
                "-ac",
                "2",
                "-f",
                "flac",
            ])
            .arg(&tmp)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        match status {
            Ok(s) if s.success() => {
                if let Err(e) = std::fs::rename(&tmp, &dest) {
                    let _ = std::fs::remove_file(&tmp);
                    failed.push((
                        src,
                        mtime,
                        format!("could not finalize {}: {e}", dest.display()),
                    ));
                } else {
                    converted += 1;
                }
            }
            Ok(s) => {
                let _ = std::fs::remove_file(&tmp);
                failed.push((
                    src.clone(),
                    mtime,
                    format!("ffmpeg exited with {s} on {}", src.display()),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return ConvertOutcome::NoFfmpeg;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                failed.push((src, mtime, format!("ffmpeg failed: {e}")));
            }
        }
    }
    ConvertOutcome::Converted { converted, failed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_dsf_and_dff_to_flac_and_ignores_hidden_or_other_files() {
        assert_eq!(
            flac_target(Path::new("/music/01.dsf")),
            Some(PathBuf::from("/music/01.flac"))
        );
        assert_eq!(
            flac_target(Path::new("/music/02.DFF")),
            Some(PathBuf::from("/music/02.flac"))
        );
        assert_eq!(flac_target(Path::new("/music/.hidden.dsf")), None);
        assert_eq!(flac_target(Path::new("/music/track.mp3")), None);
    }

    #[test]
    fn scans_pending_dsd_and_skips_already_converted() {
        let dir = std::env::temp_dir().join(format!("azzurro-dsd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.dsf"), b"dsd").unwrap();
        std::fs::write(dir.join("b.dsf"), b"dsd").unwrap();
        std::fs::write(dir.join("b.flac"), b"flac").unwrap();
        std::fs::write(dir.join(".skip.dsf"), b"dsd").unwrap();
        std::fs::write(dir.join("sub").join("c.dff"), b"dsd").unwrap();

        let pending = pending_dsd_files(&dir);
        assert_eq!(
            pending,
            vec![dir.join("a.dsf"), dir.join("sub").join("c.dff")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
