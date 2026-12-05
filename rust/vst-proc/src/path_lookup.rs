//! A tiny `which`-equivalent over `PATH` (std only).

use std::path::PathBuf;

/// Resolve `name` against `PATH`: the first directory holding a regular,
/// executable file of that name. `None` when `PATH` is unset or nothing matches.
pub fn which(name: &str) -> Option<PathBuf> {
    which_in(name, std::env::var_os("PATH").as_deref())
}

/// Resolve `name` against an explicit `path` value (e.g. a child env's `PATH`).
pub fn which_in(name: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    if name.trim().is_empty() {
        return None;
    }
    #[cfg(windows)]
    {
        if name.contains('\\') || name.contains('/') {
            let p = PathBuf::from(name);
            return p.is_file().then_some(p);
        }
        let path = path?;
        let exts = windows_pathext();
        let has_ext = std::path::Path::new(name).extension().is_some();
        for dir in std::env::split_paths(path) {
            if has_ext {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            } else {
                for ext in &exts {
                    let cand = dir.join(format!("{name}{ext}"));
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
                let exact = dir.join(name);
                if exact.is_file() {
                    return Some(exact);
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        let path = path?;
        for dir in std::env::split_paths(path) {
            let cand = dir.join(name);
            if cand.is_file() && is_executable(&cand) {
                return Some(cand);
            }
        }
        None
    }
}

#[cfg(windows)]
fn windows_pathext() -> Vec<String> {
    let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string());
    let mut exts: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.starts_with('.') {
                s.to_string()
            } else {
                format!(".{s}")
            }
        })
        .collect();
    if exts.is_empty() {
        exts = vec![
            ".EXE".to_string(),
            ".CMD".to_string(),
            ".BAT".to_string(),
            ".COM".to_string(),
        ];
    }
    exts
}

#[cfg(unix)]
fn is_executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_binary_every_os_has() {
        #[cfg(unix)]
        assert!(which("sh").is_some());
        #[cfg(windows)]
        assert!(which("cmd").is_some());
    }

    #[test]
    fn missing_binary_is_none() {
        assert_eq!(which("definitely-not-a-real-binary-xyz"), None);
    }
}
