//! Paths as the model writes them, turned into real ones.
//!
//! A model writes paths relative to the working folder, absolute, or starting with `~`. Every file tool goes through
//! [`resolve`], so they all agree on what a path means, and the permission rules go through [`relative_to`], so a
//! rule like `edit(src/**)` matches however the model spelled the path.

use std::path::{Component, Path, PathBuf};

/// The user's home folder, if known.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Expand a leading `~` to the home folder.
pub fn expand_home(path: &str) -> PathBuf {
    if path == "~" {
        return home().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(h) = home()
    {
        return h.join(rest);
    }
    PathBuf::from(path)
}

/// The path the model meant: `~` expanded, relative paths taken from `cwd`, and `.` and `..` worked out without
/// touching the disk (the file may not exist yet).
pub fn resolve(cwd: &Path, path: &str) -> PathBuf {
    let p = expand_home(path.trim());
    let joined = if p.is_absolute() { p } else { cwd.join(p) };
    normalize(&joined)
}

/// Work out `.` and `..` in a path without touching the disk.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The path as it really is on disk: symbolic links followed for the part that exists, the rest added on. A path
/// inside the project that is really a link to somewhere else is caught this way.
pub fn real(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
    let mut out = std::fs::canonicalize(&existing).unwrap_or(existing);
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    out
}

/// The path is inside `root` (both followed through symbolic links).
pub fn inside(root: &Path, path: &Path) -> bool {
    real(path).starts_with(real(root))
}

/// The path written relative to `root` when it is inside it (`src/main.rs`), or in full when it isn't.
pub fn relative_to(root: &Path, path: &Path) -> String {
    let real_root = real(root);
    let real_path = real(path);
    match real_path.strip_prefix(&real_root) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
        Ok(rel) => rel.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_start_at_the_working_folder() {
        assert_eq!(resolve(Path::new("/work"), "src/a.rs"), PathBuf::from("/work/src/a.rs"));
        assert_eq!(
            resolve(Path::new("/work"), "./src/../b.rs"),
            PathBuf::from("/work/b.rs")
        );
        assert_eq!(resolve(Path::new("/work"), "/etc/hosts"), PathBuf::from("/etc/hosts"));
        assert_eq!(resolve(Path::new("/work"), "../other/x"), PathBuf::from("/other/x"));
    }

    #[test]
    fn a_path_climbing_out_is_not_inside() {
        let dir = std::env::temp_dir().join(format!("betty-paths-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("p")).unwrap();
        assert!(inside(&dir.join("p"), &resolve(&dir.join("p"), "new/file.txt")));
        assert!(!inside(&dir.join("p"), &resolve(&dir.join("p"), "../outside.txt")));
        assert_eq!(relative_to(&dir.join("p"), &dir.join("p/new/file.txt")), "new/file.txt");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_project_is_not_inside() {
        let dir = std::env::temp_dir().join(format!("betty-paths-link-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("p")).unwrap();
        std::fs::create_dir_all(dir.join("secret")).unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), dir.join("p/link")).unwrap();
        assert!(!inside(&dir.join("p"), &dir.join("p/link/key.txt")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
