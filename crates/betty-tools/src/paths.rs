//! Paths as the model writes them, turned into real ones.
//!
//! A model writes paths relative to the working folder, absolute, or starting with `~`. Every file tool goes through
//! [`resolve`], so they all agree on what a path means, and the permission rules go through [`relative_to`], so a
//! rule like `edit(src/**)` matches however the model spelled the path.

use std::{
    ffi::OsString,
    path::{Component, Path, PathBuf},
};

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

/// The path as it really is on disk: every symbolic link along it followed, including a link whose target doesn't
/// exist yet, and the part that doesn't exist added on as written. A path inside the project that is really a link
/// to somewhere else is caught this way.
///
/// A dangling link matters as much as one that resolves: writing to `notes -> ~/.ssh/authorized_keys` creates the
/// target, so the target is what the permission rules must judge. [`std::fs::canonicalize`] can't be used because it
/// fails on any path that doesn't exist; this walks the path one part at a time instead, reading each link with
/// [`std::fs::read_link`], and gives up following after [`MAX_LINKS`] links (a loop), leaving the rest as written.
pub fn real(path: &Path) -> PathBuf {
    let start = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    // The parts still to walk, first part last so `pop` takes it.
    let mut todo: Vec<OsString> = Vec::new();
    let mut out = PathBuf::new();
    push_parts(&mut todo, &mut out, &start);
    let mut links = 0;
    // Once a part doesn't exist, nothing under it can be a link, so the rest is only tidied.
    let mut missing = false;
    while let Some(part) = todo.pop() {
        if part == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&part);
        if missing {
            out = next;
            continue;
        }
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() && links < MAX_LINKS => {
                links += 1;
                match std::fs::read_link(&next) {
                    // A relative target starts from the folder holding the link, which `out` already is.
                    Ok(target) => push_parts(&mut todo, &mut out, &target),
                    Err(_) => out = next,
                }
            }
            Ok(_) => out = next,
            Err(_) => {
                missing = true;
                out = next;
            }
        }
    }
    out
}

/// The most symbolic links [`real`] follows in one path, the same limit Linux uses before it gives up with ELOOP.
const MAX_LINKS: usize = 40;

/// Queue a path's parts to be walked before what is already queued. An absolute path starts again from its root.
fn push_parts(todo: &mut Vec<OsString>, out: &mut PathBuf, path: &Path) {
    let mut parts = Vec::new();
    let mut after_prefix = false;
    for c in path.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => {
                // An absolute target replaces everything walked so far (a drive letter and its root together).
                if !(after_prefix && c == Component::RootDir) {
                    *out = PathBuf::new();
                }
                out.push(c.as_os_str());
                parts.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => parts.push(OsString::from("..")),
            Component::Normal(name) => parts.push(name.to_os_string()),
        }
        after_prefix = matches!(c, Component::Prefix(_));
    }
    todo.extend(parts.into_iter().rev());
}

/// The path is inside `root` (both followed through symbolic links).
pub fn inside(root: &Path, path: &Path) -> bool {
    real(path).starts_with(real(root))
}

/// The path written relative to `root` when it is inside it (`src/main.rs`), or in full when it isn't. Either way it
/// is the real path, links followed, so a permission rule judges where a change would really land: a rule allowing
/// `/tmp/scratch/*` doesn't match `/tmp/scratch/link` when the link points at `~/.bashrc`.
pub fn relative_to(root: &Path, path: &Path) -> String {
    let real_root = real(root);
    let real_path = real(path);
    match real_path.strip_prefix(&real_root) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
        Ok(rel) => rel.display().to_string(),
        Err(_) => real_path.display().to_string(),
    }
}

/// The user's configuration folder: `$XDG_CONFIG_HOME` when it is set to an absolute path, as the XDG rules say
/// (a relative one is ignored, because it would mean a different folder in every working folder, possibly one a
/// project ships), otherwise `~/.config`.
pub fn config_dir() -> Option<PathBuf> {
    config_dir_from(std::env::var_os("XDG_CONFIG_HOME"), home())
}

fn config_dir_from(xdg: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    xdg.map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| h.join(".config")))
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

    #[cfg(unix)]
    #[test]
    fn dangling_links_are_followed_to_where_a_write_would_land() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("betty-paths-dangling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("p/sub")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        // A link to a file that doesn't exist yet, outside the project.
        symlink(dir.join("outside/settings.toml"), dir.join("p/foo")).unwrap();
        assert_eq!(real(&dir.join("p/foo")), dir.join("outside/settings.toml"));
        assert!(!inside(&dir.join("p"), &dir.join("p/foo")));
        assert_eq!(
            relative_to(&dir.join("p"), &dir.join("p/foo")),
            dir.join("outside/settings.toml").display().to_string()
        );
        // A relative target starts from the link's own folder, and chains are followed.
        symlink("../.git/hooks/pre-commit", dir.join("p/sub/hook")).unwrap();
        symlink("sub/hook", dir.join("p/chain")).unwrap();
        assert_eq!(
            relative_to(&dir.join("p"), &dir.join("p/chain")),
            ".git/hooks/pre-commit"
        );
        // A link inside to inside stays inside.
        symlink("sub/new.txt", dir.join("p/alias")).unwrap();
        assert_eq!(relative_to(&dir.join("p"), &dir.join("p/alias")), "sub/new.txt");
        // A loop doesn't hang, and a path through a missing folder is added on as written.
        symlink("loop", dir.join("p/loop")).unwrap();
        assert!(real(&dir.join("p/loop")).starts_with(&dir));
        assert_eq!(real(&dir.join("p/no/such/../file")), dir.join("p/no/file"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_relative_config_home_is_ignored() {
        let home = Some(PathBuf::from("/home/me"));
        assert_eq!(
            config_dir_from(Some("/x/config".into()), home.clone()),
            Some(PathBuf::from("/x/config"))
        );
        assert_eq!(
            config_dir_from(Some("config".into()), home.clone()),
            Some(PathBuf::from("/home/me/.config"))
        );
        assert_eq!(config_dir_from(None, home), Some(PathBuf::from("/home/me/.config")));
        assert_eq!(config_dir_from(Some("rel".into()), None), None);
    }
}
