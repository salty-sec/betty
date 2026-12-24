//! Reading, writing and removing a file at exactly the path that was judged.
//!
//! A path is only a way to a file, and the way can change: a command running in the background may turn a folder in
//! the project into a link to the user's home folder while the person is reading the question about a change there.
//! So a change is judged by its real path, every link followed ([`paths::real`](crate::paths::real)), and then made
//! here, where no link is followed at all. On Linux each folder on the way is opened from the one before it with a
//! flag that refuses links (`O_NOFOLLOW`), and the file is made, replaced or removed in the last folder opened, so
//! nothing that happens to the path meanwhile matters. Elsewhere there is no sandbox to get out of, and only a link at
//! the end of the path is looked for.
//!
//! A file is replaced in one step: the new content goes into a new file beside it, which then takes its name. A disk
//! that fills up halfway leaves the old file as it was.

use std::{
    fs::File,
    io::{Error, ErrorKind, Read, Result, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

fn link_in_the_way() -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        "a folder or file on the way to it has become a symbolic link since it was checked",
    )
}

fn not_regular() -> Error {
    Error::new(ErrorKind::InvalidInput, "it isn't a regular file")
}

/// The whole of a file already open, as long as it is no larger than `cap` bytes.
fn read_open(file: &mut File, cap: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("it is larger than {} MB", cap / (1024 * 1024)),
        ));
    }
    Ok(bytes)
}

/// Write over a file that can't be replaced by another (it has a second name, say). If that fails partway, the old
/// content is put back into the room it had.
fn write_over(file: &mut File, bytes: &[u8]) -> Result<()> {
    let put = |file: &mut File, bytes: &[u8]| {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(bytes)?;
        file.set_len(bytes.len() as u64)
    };
    file.seek(SeekFrom::Start(0))?;
    // A file that may be written but not read has no old content to keep.
    let old = read_open(file, u64::MAX - 1).ok();
    let done = put(file, bytes);
    if done.is_err()
        && let Some(old) = old
    {
        let _ = put(file, &old);
    }
    done
}

/// A name for the new file that takes the old one's place, different every time.
fn beside() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(".write-{}-{n}.tmp", std::process::id())
}

#[cfg(target_os = "linux")]
mod system {
    use super::*;
    use nix::{
        errno::Errno,
        fcntl::{AtFlags, OFlag, openat, renameat},
        sys::stat::{FileStat, Mode, SFlag, fchmod, fstatat, mkdirat},
        unistd::{Gid, Uid, UnlinkatFlags, fchown, symlinkat, unlinkat},
    };
    use std::{
        ffi::{OsStr, OsString},
        os::fd::{AsFd, OwnedFd},
        path::Component,
    };

    /// A name in a folder that is held open.
    struct Place {
        folder: OwnedFd,
        name: OsString,
    }

    fn is(stat: &FileStat, kind: SFlag) -> bool {
        SFlag::from_bits_truncate(stat.st_mode & SFlag::S_IFMT.bits()) == kind
    }

    fn look(folder: &OwnedFd, name: &OsStr) -> nix::Result<FileStat> {
        fstatat(folder, name, AtFlags::AT_SYMLINK_NOFOLLOW)
    }

    /// Open the folder that holds `path`, which must be absolute and have no links in it, making the folders that
    /// don't exist yet when `make` is set.
    fn find(path: &Path, make: bool) -> Result<Place> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Error::new(ErrorKind::InvalidInput, "it isn't a file's path"));
        };
        let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let mut folder = nix::fcntl::open("/", flags, Mode::empty())?;
        for part in parent.components() {
            let part = match part {
                Component::RootDir => continue,
                Component::Normal(part) => part,
                _ => return Err(Error::new(ErrorKind::InvalidInput, "its path isn't an absolute one")),
            };
            let mut next = openat(&folder, part, flags, Mode::empty());
            if matches!(next, Err(Errno::ENOENT)) && make {
                match mkdirat(&folder, part, Mode::from_bits_truncate(0o777)) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(e) => return Err(e.into()),
                }
                next = openat(&folder, part, flags, Mode::empty());
            }
            folder = next.map_err(|e| {
                if look(&folder, part).is_ok_and(|s| is(&s, SFlag::S_IFLNK)) {
                    link_in_the_way()
                } else {
                    e.into()
                }
            })?;
        }
        Ok(Place {
            folder,
            name: name.to_os_string(),
        })
    }

    impl Place {
        /// What is at the name now: None when nothing is, and an error for anything but a regular file.
        fn stat(&self) -> Result<Option<FileStat>> {
            match look(&self.folder, &self.name) {
                Err(Errno::ENOENT) => Ok(None),
                Err(e) => Err(e.into()),
                Ok(s) if is(&s, SFlag::S_IFREG) => Ok(Some(s)),
                Ok(s) if is(&s, SFlag::S_IFLNK) => Err(link_in_the_way()),
                Ok(_) => Err(not_regular()),
            }
        }

        fn open(&self, name: &OsStr, flags: OFlag, mode: u32) -> Result<File> {
            // Opening a pipe would wait for its other end; O_NONBLOCK changes nothing for a regular file.
            let flags = flags | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
            let file: File = openat(&self.folder, name, flags, Mode::from_bits_truncate(mode))
                .map_err(|e| if e == Errno::ELOOP { link_in_the_way() } else { e.into() })?
                .into();
            if file.metadata()?.is_file() {
                Ok(file)
            } else {
                Err(not_regular())
            }
        }

        fn unlink(&self, name: &OsStr) -> nix::Result<()> {
            unlinkat(&self.folder, name, UnlinkatFlags::NoRemoveDir)
        }

        fn create(&self) -> Result<File> {
            self.open(&self.name, OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL, 0o666)
        }

        /// Put a new file with this content, and the old one's owner and permissions, in the old one's place.
        /// `Ok(false)` when that can't be done here, with nothing changed.
        fn replace(&self, old: &FileStat, bytes: &[u8]) -> Result<bool> {
            if old.st_nlink != 1 {
                return Ok(false);
            }
            let tmp = OsString::from(beside());
            let Ok(mut file) = self.open(&tmp, OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL, 0o600) else {
                return Ok(false);
            };
            let give_up = |result| {
                let _ = self.unlink(&tmp);
                result
            };
            let same_owner = look(&self.folder, &tmp).is_ok_and(|s| (s.st_uid, s.st_gid) == (old.st_uid, old.st_gid))
                || fchown(
                    file.as_fd(),
                    Some(Uid::from_raw(old.st_uid)),
                    Some(Gid::from_raw(old.st_gid)),
                )
                .is_ok();
            if !same_owner || fchmod(file.as_fd(), Mode::from_bits_truncate(old.st_mode & 0o1777)).is_err() {
                return give_up(Ok(false));
            }
            if let Err(e) = file.write_all(bytes) {
                return give_up(Err(e));
            }
            match renameat(&self.folder, tmp.as_os_str(), &self.folder, self.name.as_os_str()) {
                Ok(()) => Ok(true),
                Err(_) => give_up(Ok(false)),
            }
        }
    }

    pub fn read(path: &Path, cap: u64) -> Result<Vec<u8>> {
        let place = find(path, false)?;
        read_open(&mut place.open(&place.name, OFlag::O_RDONLY, 0)?, cap)
    }

    pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
        let place = find(path, true)?;
        let Some(old) = place.stat()? else {
            let mut file = place.create()?;
            return file.write_all(bytes).inspect_err(|_| {
                let _ = place.unlink(&place.name);
            });
        };
        // Opening it for writing first keeps a file that may not be written from being replaced all the same.
        let mut file = place
            .open(&place.name, OFlag::O_RDWR, 0)
            .or_else(|_| place.open(&place.name, OFlag::O_WRONLY, 0))?;
        if place.replace(&old, bytes)? {
            return Ok(());
        }
        write_over(&mut file, bytes)
    }

    pub fn create(path: &Path) -> Result<File> {
        find(path, true)?.create()
    }

    pub fn remove(path: &Path) -> Result<()> {
        let place = find(path, false)?;
        if place.stat()?.is_some() {
            place.unlink(&place.name)?;
        }
        Ok(())
    }

    pub fn remove_link(path: &Path) -> Result<()> {
        let place = find(path, false)?;
        match look(&place.folder, &place.name) {
            Ok(s) if is(&s, SFlag::S_IFLNK) => Ok(place.unlink(&place.name)?),
            Err(e) if e != Errno::ENOENT => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn link(to: &Path, path: &Path) -> Result<()> {
        let place = find(path, true)?;
        Ok(symlinkat(to, &place.folder, place.name.as_os_str())?)
    }

    pub fn permit(path: &Path, mode: u32) -> Result<()> {
        let place = find(path, false)?;
        let file = place
            .open(&place.name, OFlag::O_WRONLY, 0)
            .or_else(|_| place.open(&place.name, OFlag::O_RDONLY, 0))?;
        Ok(fchmod(file.as_fd(), Mode::from_bits_truncate(mode))?)
    }
}

#[cfg(not(target_os = "linux"))]
mod system {
    use super::*;
    use std::fs::OpenOptions;

    /// The file at `path`, if there is one: an error for anything but a regular file.
    fn stat(path: &Path) -> Result<Option<std::fs::Metadata>> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
            Ok(m) if m.is_file() => Ok(Some(m)),
            Ok(m) if m.file_type().is_symlink() => Err(link_in_the_way()),
            Ok(_) => Err(not_regular()),
        }
    }

    pub fn read(path: &Path, cap: u64) -> Result<Vec<u8>> {
        stat(path)?;
        read_open(&mut File::open(path)?, cap)
    }

    pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
        let Some(old) = stat(path)? else {
            return create(path)?.write_all(bytes).inspect_err(|_| {
                let _ = std::fs::remove_file(path);
            });
        };
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let tmp = path.with_file_name(beside());
        if let Ok(mut new) = OpenOptions::new().write(true).create_new(true).open(&tmp) {
            let filled = new.write_all(bytes);
            let placed = filled.is_ok()
                && std::fs::set_permissions(&tmp, old.permissions()).is_ok()
                && std::fs::rename(&tmp, path).is_ok();
            if placed {
                return Ok(());
            }
            let _ = std::fs::remove_file(&tmp);
            filled?;
        }
        write_over(&mut file, bytes)
    }

    pub fn create(path: &Path) -> Result<File> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        OpenOptions::new().read(true).write(true).create_new(true).open(path)
    }

    pub fn remove(path: &Path) -> Result<()> {
        if stat(path)?.is_some() {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    pub fn remove_link(path: &Path) -> Result<()> {
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_symlink() => std::fs::remove_file(path),
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    #[cfg(unix)]
    pub fn link(to: &Path, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(to, path)
    }

    #[cfg(unix)]
    pub fn permit(path: &Path, mode: u32) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        stat(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
}

/// The content of the regular file at `path`, as long as it is no larger than `cap` bytes.
pub fn read(path: &Path, cap: u64) -> Result<Vec<u8>> {
    system::read(path, cap)
}

/// Make the regular file at `path` hold `bytes`, creating it and its folders if need be. If it fails, a file that was
/// there still holds what it did.
pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    system::write(path, bytes)
}

/// A new, empty file at `path`, open for reading and writing, with its folders made if need be. Anything already
/// there, a link included, is an error.
pub fn create(path: &Path) -> Result<File> {
    system::create(path)
}

/// Remove the regular file at `path`. Nothing there is fine.
pub fn remove(path: &Path) -> Result<()> {
    system::remove(path)
}

/// Remove the symbolic link at `path`, not what it leads to. Anything else there is left alone.
#[cfg(unix)]
pub fn remove_link(path: &Path) -> Result<()> {
    system::remove_link(path)
}

/// Make a symbolic link at `path` that leads to `to`, with its folders made if need be.
#[cfg(unix)]
pub fn link(to: &Path, path: &Path) -> Result<()> {
    system::link(to, path)
}

/// Set the permissions of the regular file at `path`.
#[cfg(unix)]
pub fn permit(path: &Path, mode: u32) -> Result<()> {
    system::permit(path, mode)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
    };

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("betty-place-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(d).unwrap()
    }

    #[test]
    fn nothing_is_done_through_a_link_at_the_end_of_the_path() {
        let d = folder("end");
        symlink(d.join("target.txt"), d.join("link")).unwrap();
        assert!(write(&d.join("link"), b"x").is_err());
        assert!(create(&d.join("link")).is_err());
        assert!(!d.join("target.txt").exists());
        std::fs::write(d.join("target.txt"), "keep").unwrap();
        assert!(write(&d.join("link"), b"x").is_err());
        assert!(remove(&d.join("link")).is_err());
        assert_eq!(std::fs::read(d.join("target.txt")).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_is_done_through_a_link_on_the_way() {
        let d = folder("way");
        std::fs::create_dir(d.join("outside")).unwrap();
        std::fs::write(d.join("outside/old.txt"), "keep").unwrap();
        symlink(d.join("outside"), d.join("sub")).unwrap();
        for path in ["sub/new.txt", "sub/deeper/new.txt", "sub/old.txt"] {
            let e = write(&d.join(path), b"x").unwrap_err();
            assert!(e.to_string().contains("symbolic link"), "{e}");
        }
        assert!(read(&d.join("sub/old.txt"), 100).is_err());
        assert!(remove(&d.join("sub/old.txt")).is_err());
        assert_eq!(std::fs::read_dir(d.join("outside")).unwrap().count(), 1);
        assert_eq!(std::fs::read(d.join("outside/old.txt")).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_file_is_made_with_its_folders_then_replaced_and_keeps_its_permissions() {
        let d = folder("replace");
        let path = d.join("a/b/run.sh");
        write(&path, b"first, longer").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        write(&path, b"second").unwrap();
        assert_eq!(read(&path, 100).unwrap(), b"second");
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o750);
        assert_eq!(
            std::fs::read_dir(d.join("a/b")).unwrap().count(),
            1,
            "nothing is left over"
        );
        assert!(read(&path, 3).unwrap_err().to_string().contains("larger"));
        remove(&path).unwrap();
        remove(&path).unwrap();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_link_is_made_and_removed_without_touching_what_it_leads_to() {
        let d = folder("links");
        std::fs::write(d.join("target.txt"), "keep").unwrap();
        let mode = || std::fs::metadata(d.join("target.txt")).unwrap().mode() & 0o777;
        let before = mode();
        link(Path::new("../target.txt"), &d.join("sub/link")).unwrap();
        assert_eq!(std::fs::read(d.join("sub/link")).unwrap(), b"keep");
        assert!(permit(&d.join("sub/link"), 0o700).is_err());
        assert_eq!(mode(), before);
        remove_link(&d.join("sub/link")).unwrap();
        remove_link(&d.join("sub/link")).unwrap();
        remove_link(&d.join("target.txt")).unwrap();
        assert!(std::fs::symlink_metadata(d.join("sub/link")).is_err());
        assert_eq!(std::fs::read(d.join("target.txt")).unwrap(), b"keep");
        permit(&d.join("target.txt"), 0o700).unwrap();
        assert_eq!(mode(), 0o700);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_file_with_a_second_name_keeps_both() {
        let d = folder("names");
        std::fs::write(d.join("one"), "old and long").unwrap();
        std::fs::hard_link(d.join("one"), d.join("two")).unwrap();
        write(&d.join("one"), b"new").unwrap();
        assert_eq!(std::fs::read(d.join("two")).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn writing_over_puts_the_old_content_back_when_it_fails() {
        // A file opened only for reading stands in for a disk that fails partway.
        let d = folder("over");
        std::fs::write(d.join("a"), "old").unwrap();
        let mut file = File::open(d.join("a")).unwrap();
        assert!(write_over(&mut file, b"new content").is_err());
        assert_eq!(std::fs::read(d.join("a")).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(d);
    }
}
