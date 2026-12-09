//! The macOS engine's Python packages: PyTorch and the rest of ComfyUI's `requirements.txt`,
//! installed by the engine's own Python from PyPI.
//!
//! ComfyUI publishes no ready-made build for macOS, so the engine is put together on the Mac:
//! a relocatable Python and ComfyUI's source release (both pinned by sha256, see
//! [`crate::manifest::Asset`]), then this. pip runs `--isolated` with PyPI as its only index, so
//! neither a user's pip settings nor their environment can send it anywhere else, and the
//! packages go into the engine's own Python, never the system's or the user's.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::{Error, Result};

/// The only index pip is pointed at.
pub const INDEX: &str = "https://pypi.org/simple";
/// How many of pip's last lines a failure shows.
const TAIL: usize = 12;

/// pip's arguments for installing `requirements` (after the Python's own `-s -m pip`).
pub fn pip_args(requirements: &Path) -> Vec<String> {
    [
        "install",
        "--isolated",
        "--disable-pip-version-check",
        "--no-input",
        "--no-warn-script-location",
        "--progress-bar",
        "off",
        "--index-url",
        INDEX,
        "-r",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .chain(std::iter::once(requirements.to_string_lossy().into_owned()))
    .collect()
}

/// What a line of pip's output says the install is doing, in a few words for the step's row.
pub fn describe(line: &str) -> Option<String> {
    let line = line.trim();
    let pick = |prefix: &str, words: &str| {
        line.strip_prefix(prefix).map(|rest| {
            let what = rest.split_whitespace().next().unwrap_or("").trim_end_matches(',');
            format!("{words} {}", crate::fetch::clip(what, 60))
        })
    };
    pick("Collecting ", "Looking up")
        .or_else(|| pick("Downloading ", "Downloading"))
        .or_else(|| line.starts_with("Installing collected packages").then(|| "Installing the packages".to_string()))
        .or_else(|| line.starts_with("Successfully installed").then(|| "Packages installed".to_string()))
}

/// Install ComfyUI's packages into the engine at `engine_root` with its Python `python`, from
/// `requirements` (ComfyUI's own list). `note` is told what pip is doing; `cancelled` stops it.
pub fn install(python: &Path, engine_root: &Path, requirements: &Path, cancelled: &dyn Fn() -> bool, note: &dyn Fn(&str)) -> Result<()> {
    if !python.is_file() || !requirements.is_file() {
        return Err(Error::Archive("The engine is not whole (its Python or ComfyUI's list of packages is missing). It will be unpacked again.".into()));
    }
    let mut cmd = Command::new(python);
    // `-s`: the user's own site-packages stay out of the engine.
    cmd.args(["-s", "-m", "pip"]).args(pip_args(requirements)).current_dir(engine_root).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.env("PYTHONNOUSERSITE", "1").env_remove("PYTHONPATH").env_remove("PYTHONHOME");
    let mut child = cmd.spawn().map_err(|e| Error::Engine(format!("Could not start the engine's Python to install its packages: {e}")))?;
    let lines: Arc<Mutex<VecDeque<String>>> = Arc::default();
    let latest: Arc<Mutex<Option<String>>> = Arc::default();
    let readers: Vec<_> = [child.stdout.take().map(|o| Box::new(o) as Box<dyn Read + Send>), child.stderr.take().map(|e| Box::new(e) as Box<dyn Read + Send>)]
        .into_iter()
        .flatten()
        .map(|stream| {
            let (lines, latest) = (lines.clone(), latest.clone());
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(std::result::Result::ok) {
                    if let Some(words) = describe(&line) {
                        *latest.lock().unwrap_or_else(PoisonError::into_inner) = Some(words);
                    }
                    let mut tail = lines.lock().unwrap_or_else(PoisonError::into_inner);
                    tail.push_back(crate::fetch::clip(&line, 300));
                    while tail.len() > TAIL {
                        tail.pop_front();
                    }
                }
            })
        })
        .collect();
    let status = loop {
        if let Some(words) = latest.lock().unwrap_or_else(PoisonError::into_inner).take() {
            note(&words);
        }
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            for r in readers {
                let _ = r.join();
            }
            return Err(Error::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(Error::Engine(format!("Lost track of the package install: {e}"))),
        }
    };
    for r in readers {
        let _ = r.join();
    }
    if status.success() {
        return Ok(());
    }
    let tail: Vec<String> = lines.lock().unwrap_or_else(PoisonError::into_inner).iter().cloned().collect();
    let text = tail.join("\n");
    let lower = text.to_ascii_lowercase();
    let hint = if lower.contains("no space left") {
        " The drive is full: free some space, or choose another engine folder, then continue."
    } else if lower.contains("connection") || lower.contains("timed out") || lower.contains("network") || lower.contains("ssl") {
        " The packages come from pypi.org: check the connection, a proxy or a firewall, then continue."
    } else {
        ""
    };
    Err(Error::Network(format!("Installing the engine's Python packages failed ({status}).{hint} pip said:\n{text}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pip_is_held_to_pypi_and_its_own_settings() {
        let args = pip_args(Path::new("/e/ComfyUI/requirements.txt"));
        assert!(args.contains(&"--isolated".to_string()));
        let index = args.iter().position(|a| a == "--index-url").and_then(|i| args.get(i + 1));
        assert_eq!(index.map(String::as_str), Some(INDEX));
        assert!(!args.iter().any(|a| a.contains("extra-index") || a.contains("trusted-host")));
    }

    #[test]
    fn pip_lines_read_as_words() {
        assert_eq!(describe("Collecting torch (from -r requirements.txt (line 4))").as_deref(), Some("Looking up torch"));
        assert!(describe("Downloading torch-2.9.0-cp312-none-macosx_11_0_arm64.whl (74.5 MB)").is_some_and(|d| d.starts_with("Downloading torch")));
        assert!(describe("  Using cached x").is_none());
    }
}
