//! Running a checker program: found on `PATH`, given a time limit, its output kept within bounds, and everything it
//! started stopped when it runs too long or the check is abandoned.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// The most of each output stream that is kept. Checkers print a few lines; anything past this is noise.
const MAX_OUTPUT: usize = 256 * 1024;

/// What a checker printed, and how it ended.
#[derive(Debug, Default)]
pub(crate) struct Ran {
    /// The exit code, or None when it was stopped by a signal.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Ran {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Why a checker gave no answer.
#[derive(Debug)]
pub(crate) enum RunError {
    /// The program isn't installed (not on `PATH`).
    Missing,
    /// It was still running after the time limit and was stopped.
    TimedOut,
    /// It couldn't be started or waited for.
    Failed(String),
}

/// One checker run: the program, its arguments, where it runs and what it is fed.
pub(crate) struct Job<'a> {
    pub program: &'a Path,
    pub args: Vec<&'a OsStr>,
    pub cwd: &'a Path,
    /// Text written to its standard input. None closes standard input straight away.
    pub stdin: Option<&'a [u8]>,
    /// Environment variables removed for this run.
    pub env_remove: &'a [&'a str],
    pub timeout: Duration,
}

/// Find a program the way a shell would: a name with a slash is taken as it is, anything else is looked for in each
/// folder of `PATH`, and only a regular file that may be executed counts.
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Run a checker and collect what it printed. Feeding standard input, reading both outputs and waiting all happen
/// together under the one time limit, so a checker that prints a lot before it reads can't leave us waiting on it.
pub(crate) async fn run(job: Job<'_>) -> Result<Ran, RunError> {
    let mut cmd = tokio::process::Command::new(job.program);
    cmd.args(&job.args)
        .current_dir(job.cwd)
        .stdin(if job.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for var in job.env_remove {
        cmd.env_remove(var);
    }
    // A group of its own, so that stopping it stops anything it started too (javac's and node's helpers, say).
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(RunError::Missing),
        Err(e) => return Err(RunError::Failed(e.to_string())),
    };
    let mut group = Group(child.id());
    let stdout = tokio::spawn(capture(child.stdout.take()));
    let stderr = tokio::spawn(capture(child.stderr.take()));
    let stdin = child.stdin.take();
    let input = job.stdin.map(<[u8]>::to_vec);
    let work = async {
        let feed = async move {
            if let (Some(mut pipe), Some(input)) = (stdin, input) {
                // A checker that exits without reading everything closes the pipe; its answer still counts.
                let _ = pipe.write_all(&input).await;
                let _ = pipe.shutdown().await;
            }
        };
        tokio::join!(feed, child.wait()).1
    };
    let status = tokio::time::timeout(job.timeout, work).await;
    if matches!(status, Ok(Ok(_))) {
        // It has finished and been reaped, so its id may already belong to another process: leave the group be.
        group.disarm();
    } else {
        group.stop();
    }
    let mut outputs = Vec::new();
    for task in [stdout, stderr] {
        let abort = task.abort_handle();
        match tokio::time::timeout(Duration::from_secs(1), task).await {
            Ok(Ok(bytes)) => outputs.push(String::from_utf8_lossy(&bytes).into_owned()),
            _ => {
                abort.abort();
                outputs.push(String::new());
            }
        }
    }
    let stderr = outputs.pop().unwrap_or_default();
    let stdout = outputs.pop().unwrap_or_default();
    match status {
        Err(_) => Err(RunError::TimedOut),
        Ok(Err(e)) => Err(RunError::Failed(e.to_string())),
        Ok(Ok(st)) => Ok(Ran {
            code: st.code(),
            stdout,
            stderr,
        }),
    }
}

async fn capture(from: Option<impl AsyncRead + Unpin>) -> Vec<u8> {
    let mut kept = Vec::new();
    let Some(mut from) = from else {
        return kept;
    };
    let mut buf = [0u8; 8_192];
    loop {
        match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = MAX_OUTPUT.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
    kept
}

/// A checker's process group, killed after the time limit or when dropped (the turn was cancelled mid-check).
///
/// The group's id is the checker's process id, and it is only signalled while the checker hasn't been reaped: until
/// then the id can't have been given to anyone else. Once it has been reaped the guard is disarmed.
struct Group(Option<u32>);

impl Group {
    fn disarm(&mut self) {
        self.0 = None;
    }

    fn stop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.0.take() {
            use nix::{sys::signal, unistd::Pid};
            let _ = signal::killpg(Pid::from_raw(pgid as i32), signal::Signal::SIGKILL);
        }
        #[cfg(not(unix))]
        {
            self.0 = None;
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A private folder for a checker's leftovers (javac's output folder), removed when dropped. Made with permissions
/// for the owner only, under a fresh name, so no one else on the machine can put anything in it first.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> std::io::Result<TempDir> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        for _ in 0..16 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let name = format!(
                "syntax-check-{}-{}-{nanos}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            );
            let path = base.join(name);
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(TempDir(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::other(
            "couldn't find a free name for a temporary folder",
        ))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_finds_sh_and_not_nonsense() {
        assert!(which("sh").is_some());
        assert!(which("surely-no-such-program-here").is_none());
    }

    #[tokio::test]
    async fn a_slow_checker_is_stopped() {
        let sh = which("sh").unwrap();
        let started = std::time::Instant::now();
        let r = run(Job {
            program: &sh,
            args: vec![OsStr::new("-c"), OsStr::new("sleep 30 & sleep 30")],
            cwd: Path::new("/"),
            stdin: None,
            env_remove: &[],
            timeout: Duration::from_millis(300),
        })
        .await;
        assert!(matches!(r, Err(RunError::TimedOut)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn input_is_fed_and_output_collected() {
        let sh = which("sh").unwrap();
        let r = run(Job {
            program: &sh,
            args: vec![OsStr::new("-c"), OsStr::new("cat; echo oops >&2; exit 3")],
            cwd: Path::new("/"),
            stdin: Some(b"hello"),
            env_remove: &[],
            timeout: Duration::from_secs(10),
        })
        .await
        .unwrap();
        assert_eq!(r.code, Some(3));
        assert_eq!(r.stdout, "hello");
        assert_eq!(r.stderr.trim(), "oops");
    }

    #[test]
    fn temp_dir_is_private_and_removed() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_path_buf();
        assert!(path.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o700);
        }
        drop(dir);
        assert!(!path.exists());
    }
}
